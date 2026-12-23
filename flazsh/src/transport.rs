//! Transport: Unix stream socket server.
//!
//! - Socket at `$FLAZSH_SOCKET`, else `$TMPDIR/flazsh-$UID.sock` (0600).
//! - Listen backlog ≥ 1024 (defense in depth for 300+ panes connecting at once).
//! - One persistent connection per shell; the reactor (current_thread) owns the
//!   accept loop and each connection's framing + dispatch.
//!
//! The reactor must never do filesystem traversal, SQLite commits, or libgit2
//! calls (spec). Those move to dedicated lanes in later steps; the reactor only
//! does framing, admission, and cached responses.

use crate::framing::{encode, Parser};
use crate::protocol;
use crate::state::DaemonState;
use anyhow::{Context, Result};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

/// Singleton lock: one daemon per user per temp directory. It sits beside the socket and
/// follows `$TMPDIR` (or `$FLAZSH_LOCK` overrides it), so a job with a private TMPDIR — as
/// CI runners give each job — gets its own lock instead of colliding with a daemon started
/// under a fixed path. The kernel owns the lock (`flock`), so it is released when the holder
/// dies by any means; the pid record is only for the contender's diagnostics and liveness check.
struct MachineLock {
    _file: std::fs::File,
}
impl MachineLock {
    /// `$FLAZSH_LOCK` (override), else `$TMPDIR/flazsh-$UID.lock`: follows the socket's TMPDIR
    /// (the socket itself may be moved by `$FLAZSH_SOCKET`; the lock follows `$FLAZSH_LOCK`).
    fn path() -> PathBuf {
        std::env::var_os("FLAZSH_LOCK")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                // SAFETY: `getuid` has no preconditions and cannot fail.
                std::env::temp_dir().join(format!("flazsh-{}.lock", unsafe { libc::getuid() }))
            })
    }

    fn acquire(socket: &Path) -> Result<Self> {
        use std::io::{Read, Seek, Write};
        let path = Self::path();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
            .with_context(|| format!("open machine lock {}", path.display()))?;
        let metadata = file.metadata()?;
        // SAFETY: `getuid` has no preconditions and cannot fail.
        if !metadata.is_file() || metadata.uid() != unsafe { libc::getuid() } {
            anyhow::bail!("machine lock is not an owned regular file");
        }
        // SAFETY: `file` is an open `File`, so its raw fd is valid for the duration of the call; `flock` touches no memory.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let mut record = String::new();
            let _ = file.read_to_string(&mut record);
            let pid = record.lines().next().and_then(|l| l.parse::<i32>().ok());
            // SAFETY: `kill` with signal 0 takes plain integers and only probes for existence; no memory preconditions.
            let alive = pid.is_some_and(|p| unsafe { libc::kill(p, 0) } == 0);
            anyhow::bail!(
                "another flazsh daemon owns the machine lock (pid {}, {}): {}",
                pid.map_or("unknown".into(), |p| p.to_string()),
                if alive {
                    "alive"
                } else {
                    "dead; lock inherited by a leaked fd"
                },
                record.lines().nth(1).unwrap_or("socket unknown"),
            );
        }
        file.set_len(0)?;
        file.rewind()?;
        write!(file, "{}\n{}\n", std::process::id(), socket.display())?;
        // Advisory contents: the flock is the lock, so a failed sync loses nothing.
        let _ = file.sync_data();
        Ok(Self { _file: file })
    }
}

fn current_uid() -> u32 {
    // SAFETY: `getuid` has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// Identity of a socket file. The change time, to the nanosecond, tells a reused inode from the
/// file this daemon bound: Linux can reuse one within the same second.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct SocketFile {
    dev: u64,
    ino: u64,
    ctime: (i64, i64),
}
impl SocketFile {
    /// The identity of a file whose metadata is already in hand.
    fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
    /// The file at `path`, or nothing when it cannot be read.
    fn at(path: &Path) -> Option<Self> {
        Some(Self::of(&std::fs::symlink_metadata(path).ok()?))
    }
    /// The same inode, which is all the guard needs before removing a file it bound.
    fn same_inode(&self, other: &Self) -> bool {
        self.dev == other.dev && self.ino == other.ino
    }
}

struct SocketGuard {
    _machine: MachineLock,
    _lock: std::fs::File,
    path: PathBuf,
    identity: Option<SocketFile>,
}
impl SocketGuard {
    /// Records the file this daemon bound, so a later start can tell its own leftover from
    /// another's. The flock is the lock: a failed write loses nothing.
    fn remember(&self, file: SocketFile) {
        use std::io::{Seek, Write};
        let Ok(mut lock) = self._lock.try_clone() else {
            return;
        };
        if lock.set_len(0).is_err() || lock.rewind().is_err() {
            return;
        }
        let (secs, nanos) = file.ctime;
        let _ = writeln!(lock, "{} {} {secs} {nanos}", file.dev, file.ino);
        let _ = lock.flush();
    }
    /// What a previous daemon recorded for this path, if anything.
    fn remembered(&self) -> Option<SocketFile> {
        use std::io::{Read, Seek, SeekFrom};
        let mut lock = self._lock.try_clone().ok()?;
        // The clone shares this descriptor's offset, which a write left at the end.
        lock.seek(SeekFrom::Start(0)).ok()?;
        let mut text = String::new();
        lock.read_to_string(&mut text).ok()?;
        let mut fields = text.split_whitespace();
        Some(SocketFile {
            dev: fields.next()?.parse().ok()?,
            ino: fields.next()?.parse().ok()?,
            ctime: (fields.next()?.parse().ok()?, fields.next()?.parse().ok()?),
        })
    }

    /// `activated`: launchd owns the socket file, so it must not be removed.
    fn acquire(path: PathBuf, activated: bool) -> Result<Self> {
        let machine = MachineLock::acquire(&path)?;
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path.with_extension("sock.lock"))
            .context("open daemon singleton lock")?;
        let metadata = lock.metadata()?;
        // SAFETY: `getuid` has no preconditions and cannot fail.
        if !metadata.is_file() || metadata.uid() != unsafe { libc::getuid() } {
            anyhow::bail!(
                "daemon lock {} is not a regular file owned by uid {} (owner uid {}): on a shared \
                 /tmp, set TMPDIR to a private 0700 directory for the daemon and the shells",
                path.with_extension("sock.lock").display(),
                current_uid(),
                metadata.uid()
            );
        }
        // SAFETY: `lock` is an open `File`, so its raw fd is valid for the duration of the call; `flock` touches no memory.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            anyhow::bail!("another daemon owns the socket lock");
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&path)
            .map_err(|_| ())
            .and_then(|m| if activated { Err(()) } else { Ok(m) })
        {
            // SAFETY: `getuid` has no preconditions and cannot fail.
            if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::getuid() } {
                anyhow::bail!(
                    "socket path {} is not a socket owned by uid {} (owner uid {}): on a shared \
                     /tmp, set TMPDIR to a private 0700 directory for the daemon and the shells",
                    path.display(),
                    current_uid(),
                    metadata.uid()
                );
            }
            std::fs::remove_file(&path).context("remove stale owned socket")?;
        }
        Ok(Self {
            _machine: machine,
            _lock: lock,
            path,
            identity: None,
        })
    }
}
impl Drop for SocketGuard {
    fn drop(&mut self) {
        if let (Some(identity), Some(current)) = (self.identity, SocketFile::at(&self.path)) {
            if identity.same_inode(&current) {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// The listener launchd created from the plist's `Sockets` entry, if this process was
/// launched by it. launchd keeps the socket bound across daemon restarts, so connects made
/// while the daemon is down queue in the kernel instead of failing with ENOENT/ECONNREFUSED.
#[cfg(target_os = "macos")]
fn activated_listener() -> Option<UnixListener> {
    extern "C" {
        fn launch_activate_socket(
            name: *const libc::c_char,
            fds: *mut *mut libc::c_int,
            count: *mut libc::size_t,
        ) -> libc::c_int;
    }
    let mut fds: *mut libc::c_int = std::ptr::null_mut();
    let mut count: libc::size_t = 0;
    // SAFETY: on success launchd hands back a malloc'd array of `count` fds that we own.
    unsafe {
        if launch_activate_socket(c"Listeners".as_ptr(), &mut fds, &mut count) != 0 || fds.is_null()
        {
            return None; // not under launchd (ESRCH) or no such socket: bind ourselves
        }
        let first = (count > 0).then(|| *fds);
        for i in 1..count {
            libc::close(*fds.add(i));
        }
        libc::free(fds.cast());
        first.map(|fd| UnixListener::from_raw_fd(fd))
    }
}

/// The listener systemd passed (`LISTEN_PID`/`LISTEN_FDS`, first descriptor 3), if any.
/// Like launchd, systemd keeps the socket bound across daemon restarts. Without it the
/// daemon binds its own socket.
#[cfg(not(target_os = "macos"))]
fn activated_listener() -> Option<UnixListener> {
    const FIRST_FD: libc::c_int = 3;
    let env = |name| std::env::var(name).ok()?.parse::<u32>().ok();
    if env("LISTEN_PID")? != std::process::id() {
        return None;
    }
    let count = env("LISTEN_FDS")?;
    // SAFETY: systemd hands this process descriptors FIRST_FD.. which it now owns;
    // only the first is used, the rest are closed.
    unsafe {
        for extra in 1..count as libc::c_int {
            libc::close(FIRST_FD + extra);
        }
        (count > 0).then(|| UnixListener::from_raw_fd(FIRST_FD))
    }
}

/// Reassembly bound for the streaming parser (bytes). Normal frames are ≤ 8 KiB;
/// larger history records are chunked, so this is the max a single reassembled
/// frame may be.
pub const MAX_FRAME: usize = 8192 + 128;

/// A connection that has not completed HELLO this long after accepting is dropped, so a same-uid
/// client cannot pin connection permits by connecting and staying silent. After HELLO a shell may
/// idle for hours, so no read timeout applies then.
pub const HELLO_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a shell's first prompt in a directory with no git state waits for it. Never
/// above 40 ms: a new shell's connect and HELLO also fit in the module's 50 ms.
const FIRST_GIT_WAIT: std::time::Duration = std::time::Duration::from_millis(30);
const _: () = assert!(FIRST_GIT_WAIT.as_millis() <= 40);
/// Listen backlog. Spec: ≥ 1024.
pub const LISTEN_BACKLOG: u32 = 1024;

/// The soft descriptor limit to set, or `None` when the current one already
/// suffices. Capped at macOS `OPEN_MAX` and never above the hard limit.
fn fd_soft_limit_target(current: libc::rlim_t, hard: libc::rlim_t) -> Option<libc::rlim_t> {
    const WANTED: libc::rlim_t = 10_240;
    let target = hard.min(WANTED);
    (current < target).then_some(target)
}

/// launchd starts agents with a soft `RLIMIT_NOFILE` of 256, below one fd per
/// pane for a 300-pane session. Raise it to the per-process cap (best effort).
pub fn raise_fd_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit only writes the struct it is given.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    if let Some(target) = fd_soft_limit_target(limit.rlim_cur, limit.rlim_max) {
        limit.rlim_cur = target;
        // SAFETY: raising the soft limit within the hard limit is always permitted.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
    }
}

/// The daemon socket path: `$FLAZSH_SOCKET` when set and non-empty, else
/// `$TMPDIR/flazsh-$UID.sock`. This is the one override the daemon, `flazsh-ctl` and the
/// module all follow, so a trial daemon (or a test) given `FLAZSH_SOCKET` listens there and
/// never touches the default path.
pub fn socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("FLAZSH_SOCKET").filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir().join(format!("flazsh-{uid}.sock"))
}

/// A running server.
pub struct Server {
    state: DaemonState,
}

fn prepare_listener(listener: UnixListener) -> Result<tokio::net::UnixListener> {
    // launchd descriptors and manually supplied sockets may lack CLOEXEC.
    // Export workers must not keep the daemon's listening endpoint alive.
    let fd = listener.as_raw_fd();
    // SAFETY: `fd` is borrowed from a live listener, so it is a valid open descriptor; `fcntl` F_GETFD touches no memory.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    // SAFETY: `fd` is the same live descriptor; `fcntl` F_SETFD takes plain integers and touches no memory.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error()).context("set listener close-on-exec");
    }
    listener
        .set_nonblocking(true)
        .context("set socket non-blocking")?;
    tokio::net::UnixListener::from_std(listener).context("wrap listener")
}

impl Server {
    pub fn new(state: DaemonState) -> Self {
        Server { state }
    }

    /// Bind the socket with an explicit listen backlog and return the tokio
    /// listener, whether the service manager activated it, and the guard.
    /// Removes a stale socket first.
    ///
    /// Uses the standard library for the address and descriptor, then `listen`
    /// directly to set `LISTEN_BACKLOG` without adding a socket2 dependency.
    fn bind() -> Result<(tokio::net::UnixListener, SocketGuard, bool)> {
        let path = socket_path();
        if let Some(std_listener) = activated_listener() {
            let guard = SocketGuard::acquire(path, true)?;
            tracing::info!("flazsh socket activated by the service manager");
            return Ok((prepare_listener(std_listener)?, guard, true));
        }
        let mut guard = SocketGuard::acquire(path.clone(), false)?;

        // std handles platform sockaddr lengths and creates a CLOEXEC descriptor.
        let std_listener =
            UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
        // SAFETY: `std_listener` owns a bound socket, so its fd is valid; `listen` touches no memory.
        if unsafe { libc::listen(std_listener.as_raw_fd(), LISTEN_BACKLOG as i32) } < 0 {
            return Err(std::io::Error::last_os_error()).context("set socket listen backlog");
        }
        // 0600 plus peer credentials: only the owner may connect.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .context("chmod socket 0600")?;
        // Read after the bind and the chmod: the chmod moves the change time, so the record
        // has to describe the file as a later start will see it.
        let identity = SocketFile::at(&path).context("read the bound socket")?;
        guard.identity = Some(identity);
        guard.remember(identity);
        Ok((prepare_listener(std_listener)?, guard, false))
    }

    /// Run the accept loop until it errors. Spawns a task per connection.
    pub async fn run(&self) -> Result<()> {
        let (mut listener, mut guard, activated) = Self::bind()?;
        let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(1024));
        // The path this listener is bound to: under activation the manager's, which may differ
        // from socket_path() when TMPDIR differs. Restoring elsewhere would strand its connects.
        let path = listener
            .local_addr()
            .ok()
            .and_then(|addr| addr.as_pathname().map(Path::to_path_buf))
            .unwrap_or_else(socket_path);
        tracing::info!(
            socket = %path.display(),
            backlog = LISTEN_BACKLOG,
            "flazsh listening"
        );
        // Put a deleted socket file back, at startup and every 30 s.
        let mut socket_check = tokio::time::interval(std::time::Duration::from_secs(30));
        socket_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut loss_reported = false;
        if activated {
            Self::clear_stale_socket(&mut listener, &mut guard, &path);
        }
        Self::restore_socket(&mut listener, &mut guard, &path, &mut loss_reported);
        loop {
            tokio::select! {
                _ = socket_check.tick() => {
                    Self::restore_socket(&mut listener, &mut guard, &path, &mut loss_reported);
                }
                result = Self::accept_with_permit(&listener, &permits) => {
                    let (stream, permit) = match result {
                        Ok(pair) => pair,
                        Err(_) => continue,
                    };
                    if !stream
                        .peer_cred()
                        // SAFETY: `getuid` has no preconditions and cannot fail.
                        .is_ok_and(|cred| cred.uid() == unsafe { libc::getuid() })
                    {
                        continue;
                    }
                    let state = self.state.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(e) = handle_connection(stream, state).await {
                            // A connection error is not fatal to the daemon.
                            tracing::debug!(error = %e, "connection ended");
                        }
                    });
                }
            }
        }
    }

    /// Accept one connection with a permit. Returns (stream, permit) or Err(()) on accept failure.
    async fn accept_with_permit(
        listener: &tokio::net::UnixListener,
        permits: &std::sync::Arc<tokio::sync::Semaphore>,
    ) -> Result<(tokio::net::UnixStream, tokio::sync::OwnedSemaphorePermit)> {
        let Ok(permit) = permits.clone().acquire_owned().await else {
            return Err(anyhow::anyhow!("permit acquisition failed"));
        };
        match listener.accept().await {
            Ok((stream, _)) => Ok((stream, permit)),
            Err(error) => {
                tracing::warn!(%error, "accept failed");
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
                ) {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(anyhow::anyhow!("accept failed"))
            }
        }
    }

    /// At startup, replaces a socket file a killed daemon of ours left behind after rebinding:
    /// the manager restarts us on its own descriptor and every connect would be refused.
    ///
    /// Decided from the record each bind writes, not from a connect: on macOS a live listener
    /// with a full queue also refuses. A file we did not record is left alone.
    fn clear_stale_socket(
        listener: &mut tokio::net::UnixListener,
        guard: &mut SocketGuard,
        path: &Path,
    ) {
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return; // no file: restore_socket puts one back
        };
        if !metadata.file_type().is_socket() || metadata.uid() != current_uid() {
            return; // not a socket, or not ours to remove
        }
        let Some(recorded) = guard.remembered() else {
            return; // nothing we bound is on record: the path is not ours to judge
        };
        if SocketFile::of(&metadata) != recorded {
            return; // not the file we recorded: the manager's, or another daemon's
        }
        if let Err(e) = std::fs::remove_file(path) {
            tracing::error!(%e, socket = %path.display(), "failed to remove the stale socket");
            return;
        }
        match Self::rebind(path) {
            Ok((fresh, identity)) => {
                *listener = fresh;
                guard.identity = Some(identity);
                guard.remember(identity);
                tracing::info!(socket = %path.display(), "replaced a stale socket file");
            }
            Err(e) => {
                tracing::error!(%e, "failed to rebind socket");
            }
        }
    }

    /// Puts a socket file back at `path` when it is gone, logging once per loss. Also when
    /// socket-activated: once deleted, only a new bind restores it. Nothing is unlinked, so a
    /// path another process claimed is left alone.
    fn restore_socket(
        listener: &mut tokio::net::UnixListener,
        guard: &mut SocketGuard,
        path: &Path,
        loss_reported: &mut bool,
    ) {
        if path.exists() {
            *loss_reported = false;
            return;
        }
        if !*loss_reported {
            tracing::warn!(
                socket = %path.display(),
                "socket file is gone; daemon still listening"
            );
            *loss_reported = true;
        }
        match Self::rebind(path) {
            Ok((fresh, identity)) => {
                *listener = fresh;
                guard.identity = Some(identity);
                guard.remember(identity);
                tracing::info!(socket = %path.display(), "rebound socket");
            }
            Err(e) => {
                tracing::error!(%e, "failed to rebind socket");
            }
        }
    }

    /// Rebind the socket after the file was deleted. Returns a new listener.
    /// The caller keeps the existing locks (MachineLock and lock file) and updates the identity.
    fn rebind(path: &Path) -> Result<(tokio::net::UnixListener, SocketFile)> {
        // Bind a new socket. If someone else's socket appeared, this fails (EADDRINUSE).
        let std_listener =
            UnixListener::bind(path).with_context(|| format!("rebind {}", path.display()))?;
        // SAFETY: `std_listener` owns a bound socket, so its fd is valid; `listen` touches no memory.
        if unsafe { libc::listen(std_listener.as_raw_fd(), LISTEN_BACKLOG as i32) } < 0 {
            let _ = std::fs::remove_file(path);
            return Err(std::io::Error::last_os_error()).context("set socket listen backlog");
        }
        // 0600 plus peer credentials: only the owner may connect.
        if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            let _ = std::fs::remove_file(path);
            return Err(e).context("chmod socket 0600");
        }
        let listener = match prepare_listener(std_listener) {
            Ok(l) => l,
            Err(e) => {
                let _ = std::fs::remove_file(path);
                return Err(e);
            }
        };
        // Read after the bind and the chmod, as in `bind`.
        let identity = SocketFile::at(path).context("read the rebound socket")?;
        Ok((listener, identity))
    }
}

/// Handle one shell connection: HELLO handshake, then framed request/response.
pub(crate) async fn handle_connection(stream: UnixStream, state: DaemonState) -> Result<()> {
    let mut stream = stream;
    let mut parser = Parser::new(MAX_FRAME);
    struct Registration<'a> {
        state: &'a DaemonState,
        id: Option<u64>,
    }
    impl Drop for Registration<'_> {
        fn drop(&mut self) {
            if let Some(id) = self.id {
                self.state.prompt.disconnect(id);
                self.state.hints.disconnect(id);
                self.state.drop_session(id);
            }
        }
    }
    let mut registration = Registration {
        state: &state,
        id: None,
    };
    let mut prompt_updates = state.prompt.subscribe();
    let mut environment_updates = state.environment.subscribe();
    let mut last_prompt: Option<crate::framing::Frame> = None;
    // When a held first reply for `last_prompt` stops waiting for git.
    let mut reply_due: Option<tokio::time::Instant> = None;
    // The failure hint on show: its prompt request (to re-render the row), what the
    // prompt carried, and the fix the EDIT ghost completes (with its prompt generation).
    let mut hint_prompt: Option<crate::framing::Frame> = None;
    let mut hint_shown: Option<flazsh_hints::lane::Shown> = None;
    let mut ghost: Option<(u64, Vec<u8>, usize)> = None;
    let mut history_chunks = crate::history::Chunks::default();
    let mut optional_edit: Option<crate::history::OptionalResponse> = None;
    let mut optional_context: Option<crate::history::OptionalResponse> = None;
    let mut optional_prompt = 0u64;
    let mut cancelled_prompt = None::<u64>;
    let mut edit_high = None::<(u64, u64, u64)>;
    let mut edit_floor = (0u64, 0u64);
    let mut context_high = None::<(u64, u64)>;

    let hello_deadline = tokio::time::sleep(HELLO_DEADLINE);
    tokio::pin!(hello_deadline);
    loop {
        tokio::select! {
            biased;
            ready = stream.readable() => { ready.context("read")?; }
            () = &mut hello_deadline, if registration.id.is_none() => {
                tracing::debug!("no HELLO before the deadline; dropping connection");
                break;
            }
            response = async { optional_edit.as_mut().expect("guarded EDIT response").await }, if optional_edit.is_some() => {
                optional_edit = None;
                stream.write_all(&response).await.context("optional EDIT response")?;
                continue;
            }
            response = async { optional_context.as_mut().expect("guarded CONTEXT response").await }, if optional_context.is_some() => {
                optional_context = None;
                stream.write_all(&response).await.context("optional CONTEXT response")?;
                continue;
            }
            changed = environment_updates.recv(), if registration.id.is_some() => {
                let sid = registration.id.expect("guarded environment subscription");
                let relevant = match changed {
                    Ok(changed) => changed == sid,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => false,
                };
                if relevant {
                    if let Some(response) = state.environment.ready(sid, &state) {
                        stream.write_all(&response).await.context("environment ready update")?;
                    }
                }
                continue;
            }
            changed = prompt_updates.recv(), if last_prompt.is_some() => {
                let frame = last_prompt.as_ref().expect("guarded prompt subscription");
                let relevant = match changed {
                    Ok(directory) => frame.fields.get(4).is_some_and(|path| path.as_slice() == directory.as_os_str().as_bytes()),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                if relevant {
                    let sid = registration.id.expect("prompt session");
                    if let Some(update) = state.prompt.update_for(sid, frame, hint_shown.as_ref()) {
                        stream.write_all(&update).await.context("prompt update")?;
                        last_prompt = None;
                    }
                }
                continue;
            }
            () = async { tokio::time::sleep_until(reply_due.expect("guarded held reply")).await }, if reply_due.is_some() => {
                reply_due = None;
                if let (Some(frame), Some(sid)) = (last_prompt.as_ref(), registration.id) {
                    if let Some(reply) = state.prompt.overdue(sid, frame, hint_shown.as_ref()) {
                        stream.write_all(&reply).await.context("overdue prompt reply")?;
                        last_prompt = None;
                    }
                }
                continue;
            }
        }
        let mut frames = Vec::new();
        match drain_socket(&stream, &mut parser, &mut frames) {
            Ok(Drain::Open) => {}
            Ok(Drain::Spurious) => continue,
            Ok(Drain::Closed) => break, // client closed
            Err(DrainError::Io(error)) => return Err(error).context("read"),
            Err(DrainError::Framing(error)) => {
                tracing::debug!(error = %error, "framing error; dropping connection");
                break;
            }
        }
        let superseded = superseded_prompts(&frames);
        let optional_superseded = superseded_optional(&frames);
        for (index, frame) in frames.into_iter().enumerate() {
            let resp = match registration.id {
                None => {
                    if frame.op == protocol::op::HELLO {
                        let (sid, r) = protocol::handle_hello(frame.reqid, &frame, &state);
                        registration.id = sid;
                        r
                    } else {
                        error_frame(frame.reqid, "must send HELLO first")
                    }
                }
                Some(sid) => {
                    if !protocol::valid_prefix(&frame)
                        || !state.matches_token(sid, frame.field_str(0).unwrap_or(""))
                    {
                        return Err(anyhow::anyhow!("invalid session prefix"));
                    }
                    let prompt_generation = frame
                        .field_str(3)
                        .and_then(|value| value.parse::<u64>().ok())
                        .expect("validated prefix");
                    let editor_generation = frame
                        .field_str(2)
                        .and_then(|value| value.parse::<u64>().ok())
                        .expect("validated prefix");
                    if matches!(
                        frame.op.as_str(),
                        "PROMPT_CONTEXT" | "CONTEXT" | "EDIT" | "EDIT_CANCEL"
                    ) && prompt_generation > optional_prompt
                    {
                        optional_prompt = prompt_generation;
                        optional_edit = None;
                        optional_context = None;
                    }
                    if frame.op == "EDIT_CANCEL" {
                        if frame.fields.len() == 4
                            && (prompt_generation, editor_generation) >= edit_floor
                            && prompt_generation >= optional_prompt
                        {
                            optional_prompt = prompt_generation;
                            edit_floor = (prompt_generation, editor_generation);
                            optional_edit = None;
                        }
                        continue;
                    }
                    if matches!(frame.op.as_str(), "EDIT" | "CONTEXT") {
                        if optional_superseded[index]
                            || prompt_generation < optional_prompt
                            || cancelled_prompt.is_some_and(|old| prompt_generation <= old)
                        {
                            continue;
                        }
                        if frame.op == "EDIT" {
                            let key = (prompt_generation, editor_generation, frame.reqid);
                            if (prompt_generation, editor_generation) < edit_floor
                                || edit_high.is_some_and(|old| key <= old)
                            {
                                continue;
                            }
                            edit_high = Some(key);
                            optional_edit = None;
                            state.prompt.touch(sid);
                            if let Some((generation, fix, count)) = &ghost {
                                let typed = frame.fields.get(4).map_or(&[][..], Vec::as_slice);
                                // With the fix in the buffer and more candidates to cycle, no ghost:
                                // an ordinary suggestion would take the next Ctrl+Space as an accept.
                                let cycling = typed == fix.as_slice() && *count > 1;
                                let rest = if cycling {
                                    Some(&[][..])
                                } else {
                                    crate::hints::ghost_suffix(fix, typed)
                                };
                                if let Some(rest) =
                                    rest.filter(|_| *generation == prompt_generation)
                                {
                                    stream
                                        .write_all(&crate::hints::ghost_result(&frame, rest))
                                        .await
                                        .context("hint ghost")?;
                                    continue;
                                }
                            }
                            match crate::history::optional(frame, sid, &state) {
                                Ok(response) => {
                                    optional_edit = Some(response);
                                    continue;
                                }
                                Err(response) => {
                                    stream
                                        .write_all(&response)
                                        .await
                                        .context("EDIT admission error")?;
                                    continue;
                                }
                            }
                        } else {
                            let key = (prompt_generation, frame.reqid);
                            if context_high.is_some_and(|old| key <= old) {
                                continue;
                            }
                            context_high = Some(key);
                            optional_edit = None;
                            optional_context = None;
                            match crate::history::optional(frame, sid, &state) {
                                Ok(response) => {
                                    optional_context = Some(response);
                                    continue;
                                }
                                Err(response) => {
                                    stream
                                        .write_all(&response)
                                        .await
                                        .context("CONTEXT admission error")?;
                                    continue;
                                }
                            }
                        }
                    }
                    if frame.op == "PROMPT_CANCEL" {
                        if frame.fields.len() == 4 {
                            let generation = frame
                                .field_str(3)
                                .and_then(|value| value.parse::<u64>().ok())
                                .expect("validated prefix");
                            state.prompt.cancel(sid, generation);
                            (hint_prompt, hint_shown, ghost) = (None, None, None);
                            if generation >= optional_prompt {
                                optional_edit = None;
                                optional_context = None;
                                optional_prompt = generation;
                                cancelled_prompt = Some(generation);
                                edit_floor = (generation, u64::MAX);
                            }
                            if last_prompt.as_ref().is_some_and(|prompt| {
                                prompt
                                    .field_str(3)
                                    .and_then(|value| value.parse::<u64>().ok())
                                    .is_some_and(|active| active <= generation)
                            }) {
                                last_prompt = None;
                            }
                        }
                        continue;
                    }
                    if frame.op == protocol::op::PROMPT_CONTEXT {
                        if superseded[index] {
                            continue;
                        }
                        // Remember the prompt's exit status and jobs for STATUS.
                        if let (Some(exit), Some(jobs)) = (
                            frame
                                .field_str(6)
                                .and_then(|value| value.parse::<i32>().ok()),
                            frame
                                .field_str(8)
                                .and_then(|value| value.parse::<u64>().ok()),
                        ) {
                            state.record_prompt_context(sid, exit, jobs);
                        }
                        let hint = if state.hints.enabled() {
                            state.hints.prompt(sid, &frame).await
                        } else {
                            None
                        };
                        if let Some(response) = state.prompt.request(sid, &frame, hint.as_ref()) {
                            ghost = hint
                                .as_ref()
                                .filter(|hint| !hint.fix.is_empty())
                                .map(|hint| (prompt_generation, hint.fix.clone(), hint.count));
                            hint_prompt = hint.is_some().then(|| frame.clone());
                            hint_shown = hint;
                            reply_due = response
                                .is_empty()
                                .then(|| tokio::time::Instant::now() + FIRST_GIT_WAIT);
                            if state.prompt.waiting(sid) {
                                last_prompt = Some(frame);
                            } else {
                                last_prompt = None;
                            }
                            response
                        } else {
                            continue;
                        }
                    } else if frame.op == "HINT_NEXT" {
                        let id = frame
                            .field_str(4)
                            .and_then(|id| id.parse().ok())
                            .unwrap_or(0);
                        let columns = hint_prompt
                            .as_ref()
                            .and_then(|prompt| prompt.field_str(5)?.parse().ok())
                            .unwrap_or(80);
                        let next = match &hint_prompt {
                            Some(_) if state.hints.enabled() => {
                                state.hints.next(sid, id, columns).await
                            }
                            _ => None,
                        };
                        let prompt = next.as_ref().and_then(|next| {
                            let left = state.prompt.left(hint_prompt.as_ref()?)?;
                            Some(format!("{}\n{left}", next.row))
                        });
                        match (next, prompt) {
                            (Some(next), Some(prompt)) => {
                                if let Some((_, fix, count)) = ghost.as_mut() {
                                    fix.clone_from(&next.fix);
                                    *count = next.count;
                                }
                                hint_shown = Some(flazsh_hints::lane::Shown {
                                    id: next.id,
                                    fix: next.fix.clone(),
                                    index: next.index.max(1),
                                    count: next.count,
                                    row: next.row.clone(),
                                });
                                crate::hints::hint_result(&frame, Some((&next, &prompt)))
                            }
                            _ => crate::hints::hint_result(&frame, None),
                        }
                    } else {
                        if frame.op == protocol::op::CHPWD {
                            last_prompt = None;
                            state.prompt.clear_interest(sid);
                            optional_edit = None;
                            optional_context = None;
                        }
                        if crate::environment::handles(&frame.op) {
                            crate::environment::dispatch(&frame, sid, &state)
                        } else if frame.op == "HISTORY_CHUNK" {
                            match history_chunks.accept(&frame) {
                                Ok(crate::history::ChunkReply::Pending(response)) => response,
                                Ok(crate::history::ChunkReply::Complete(complete)) => {
                                    state.hints.observe(sid, &complete);
                                    crate::history::dispatch(&complete, sid, &state).await
                                }
                                Err(message) => crate::history::chunk_error(&frame, message),
                            }
                        } else if crate::history::handles(&frame.op) {
                            state.hints.observe(sid, &frame);
                            crate::history::dispatch(&frame, sid, &state).await
                        } else {
                            protocol::dispatch(frame.reqid, &frame, sid, &state)
                        }
                    }
                }
            };
            if !resp.is_empty() {
                // Bound queued output to one response even for coalesced input.
                stream.write_all(&resp).await.context("write")?;
            }
        }
    }

    Ok(())
}

enum Drain {
    /// Frames (possibly none, if only a partial tail arrived) were consumed.
    Open,
    /// Readiness was spurious; nothing was read.
    Spurious,
    Closed,
}
enum DrainError {
    Io(std::io::Error),
    Framing(crate::framing::FramingError),
}

/// Read what the socket already holds (a bounded batch, so broadcasts and
/// superseded-prompt handling are not starved) into `frames`. The scratch
/// buffer is shared by every connection on this thread, so an idle pane costs
/// no read buffer. It is never held across an await.
fn drain_socket(
    stream: &UnixStream,
    parser: &mut Parser,
    frames: &mut Vec<crate::framing::Frame>,
) -> Result<Drain, DrainError> {
    thread_local! {
        static SCRATCH: std::cell::RefCell<Box<[u8; 8192]>> =
            std::cell::RefCell::new(Box::new([0; 8192]));
    }
    SCRATCH.with(|scratch| {
        let buf = &mut scratch.borrow_mut()[..];
        for round in 0..4 {
            match stream.try_read(buf) {
                Ok(0) if round == 0 => return Ok(Drain::Closed),
                Ok(0) => break,
                Ok(n) => parser
                    .feed(&buf[..n], |frame| frames.push(frame))
                    .map_err(DrainError::Framing)?,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    return Ok(if round == 0 {
                        Drain::Spurious
                    } else {
                        Drain::Open
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(DrainError::Io(error)),
            }
        }
        Ok(Drain::Open)
    })
}

fn superseded_optional(frames: &[crate::framing::Frame]) -> Vec<bool> {
    let mut skipped = vec![false; frames.len()];
    let mut edit = None::<(u64, u64, u64)>;
    let mut context = None::<(u64, u64)>;
    let mut cancelled = None::<(u64, u64)>;
    let mut prompt = None::<u64>;
    let mut changed_directory = false;
    for (index, frame) in frames.iter().enumerate().rev() {
        let Some(pg) = frame
            .field_str(3)
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        let Some(eg) = frame
            .field_str(2)
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        if frame.op == "CHPWD" {
            changed_directory = true;
        }
        if frame.op == "PROMPT_CANCEL" {
            prompt = Some(prompt.map_or(pg, |old| old.max(pg)));
        }
        if frame.op == "PROMPT_CONTEXT" {
            prompt = Some(prompt.map_or(pg.saturating_sub(1), |old| old.max(pg.saturating_sub(1))));
        }
        if frame.op == "EDIT_CANCEL" {
            cancelled = Some(cancelled.map_or((pg, eg), |old| old.max((pg, eg))));
        }
        if frame.op == "EDIT" {
            let key = (pg, eg, frame.reqid);
            skipped[index] = changed_directory
                || prompt.is_some_and(|old| pg <= old)
                || cancelled.is_some_and(|old| (pg, eg) <= old)
                || edit.is_some_and(|old| key <= old);
            edit = Some(edit.map_or(key, |old| old.max(key)));
        }
        if frame.op == "CONTEXT" {
            let key = (pg, frame.reqid);
            skipped[index] = changed_directory
                || prompt.is_some_and(|old| pg <= old)
                || context.is_some_and(|old| key <= old);
            context = Some(context.map_or(key, |old| old.max(key)));
        }
    }
    skipped
}

fn superseded_prompts(frames: &[crate::framing::Frame]) -> Vec<bool> {
    let mut skipped = vec![false; frames.len()];
    let mut latest = None::<u64>;
    let mut cancelled = None::<u64>;
    let mut changed_directory = false;
    for (index, frame) in frames.iter().enumerate().rev() {
        if frame.op == protocol::op::CHPWD {
            changed_directory = true;
        }
        if frame.op == "PROMPT_CANCEL" && frame.fields.len() == 4 {
            if let Some(generation) = frame
                .field_str(3)
                .and_then(|value| value.parse::<u64>().ok())
            {
                cancelled = Some(cancelled.map_or(generation, |old| old.max(generation)));
            }
        }
        if frame.op == protocol::op::PROMPT_CONTEXT {
            if let Some(generation) = frame
                .field_str(3)
                .and_then(|value| value.parse::<u64>().ok())
            {
                skipped[index] = changed_directory
                    || latest.is_some_and(|old| generation <= old)
                    || cancelled.is_some_and(|old| generation <= old);
                latest = Some(latest.map_or(generation, |old| old.max(generation)));
            }
        }
    }
    skipped
}

/// Build an ERROR response frame.
fn error_frame(reqid: u64, msg: &str) -> Vec<u8> {
    let mut out = Vec::new();
    encode(&mut out, reqid, protocol::resp::ERROR, &[msg.as_ref()]);
    out
}

#[cfg(test)]
mod prompt_tests {
    use super::*;
    use crate::framing::Frame;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;

    #[tokio::test(flavor = "current_thread")]
    async fn inherited_listener_is_nonblocking_and_closed_on_exec() {
        let path = std::env::temp_dir().join(format!("fz-fd-{}", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        // Model a socket handed to us without descriptor flags by launchd.
        assert_eq!(
            // SAFETY: `listener` owns a valid fd; `fcntl` F_SETFD takes plain integers and touches no memory.
            unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_SETFD, 0) },
            0
        );
        let listener = prepare_listener(listener).unwrap();
        let fd = listener.as_raw_fd();
        assert_ne!(
            // SAFETY: `fd` is owned by the live `listener`; `fcntl` F_GETFD touches no memory.
            unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        assert_ne!(
            // SAFETY: `fd` is owned by the live `listener`; `fcntl` F_GETFL touches no memory.
            unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_NONBLOCK,
            0
        );
        let client = UnixStream::connect(&path).await.unwrap();
        let (peer, _) = listener.accept().await.unwrap();
        drop((client, peer, listener));
        std::fs::remove_file(path).unwrap();
    }
    fn fixture_directory() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("prompt-socket-cancellation-{}", std::process::id()))
    }
    fn frame(op: &str, generation: u64, sync: bool) -> Frame {
        let mut fields = vec![
            b"fixture-token".to_vec(),
            b"0".to_vec(),
            b"0".to_vec(),
            generation.to_string().into_bytes(),
        ];
        if op == "PROMPT_CONTEXT" {
            fields.extend([
                fixture_directory().as_os_str().as_bytes().to_vec(),
                b"100".to_vec(),
                b"0".to_vec(),
                b"0".to_vec(),
                b"0".to_vec(),
                b"0".to_vec(),
                Vec::new(),
                if sync { b"sync".to_vec() } else { Vec::new() },
            ]);
        }
        Frame {
            reqid: generation,
            op: op.into(),
            fields,
        }
    }
    fn append(bytes: &mut Vec<u8>, frame: &Frame) {
        encode(
            bytes,
            frame.reqid,
            &frame.op,
            &frame.fields.iter().map(Vec::as_slice).collect::<Vec<_>>(),
        );
    }
    /// How long the hint tests' daemons wait for the hint engine, its start-up included.
    const HINT_DEADLINE: Duration = Duration::from_secs(10);
    /// The next frame. The bound only catches a hang, so it outlasts `HINT_DEADLINE`.
    async fn receive(client: &mut UnixStream, parser: &mut Parser) -> Frame {
        tokio::time::timeout(HINT_DEADLINE + Duration::from_secs(5), async {
            let mut frames = Vec::new();
            let mut bytes = [0; 8192];
            while frames.is_empty() {
                let n = client.read(&mut bytes).await.unwrap();
                assert!(n > 0);
                parser
                    .feed(&bytes[..n], |frame| frames.push(frame))
                    .unwrap();
            }
            assert_eq!(frames.len(), 1);
            frames.pop().unwrap()
        })
        .await
        .unwrap()
    }
    /// A daemon with hints on, a PATH that holds only `git`, and a connected client.
    async fn hinted(
        history: Option<(PathBuf, bool)>,
    ) -> (
        UnixStream,
        Parser,
        DaemonState,
        tokio::task::JoinHandle<anyhow::Result<()>>,
        PathBuf,
    ) {
        // One per daemon: each test removes its own while others still run.
        static DAEMONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let daemon = DAEMONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("hints-wire-{}-{daemon}", std::process::id()));
        let bin = directory.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("git"), b"#!/bin/sh\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let state = DaemonState::new(79);
        state.prompt.start().unwrap();
        state
            .hints
            .start(crate::hints::Settings {
                mode: flazsh_hints::config::Mode::Show,
                history,
                log: None,
                path: bin.into(),
                deadline: HINT_DEADLINE,
            })
            .unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        let connected = state.clone();
        let connection = tokio::spawn(async move { handle_connection(server, connected).await });
        let mut bytes = Vec::new();
        encode(
            &mut bytes,
            1,
            "HELLO",
            &[
                b"fixture-token",
                b"0",
                b"0",
                b"0",
                b"1",
                b"prompt",
                b"1",
                b"/fixture",
            ],
        );
        client.write_all(&bytes).await.unwrap();
        let mut parser = Parser::new(MAX_FRAME);
        assert_eq!(receive(&mut client, &mut parser).await.op, "HELLO_ACK");
        (client, parser, state, connection, directory)
    }

    #[tokio::test(start_paused = true)]
    async fn silent_connection_is_dropped_at_the_hello_deadline() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let connection = tokio::spawn(handle_connection(server, DaemonState::new(79)));
        tokio::time::sleep(HELLO_DEADLINE - std::time::Duration::from_secs(1)).await;
        assert!(!connection.is_finished(), "dropped before the deadline");
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        connection.await.unwrap().unwrap();
        let mut byte = [0u8; 1];
        assert_eq!(client.read(&mut byte).await.unwrap(), 0, "peer sees EOF");
    }

    /// BEGIN then END for one run; with no history service each is answered with an ERROR.
    async fn run(
        client: &mut UnixStream,
        parser: &mut Parser,
        sequence: u64,
        command: &[u8],
        status: &str,
    ) {
        let (begin, end) = (sequence.to_string(), (sequence + 1).to_string());
        let frames: [(&str, Vec<&[u8]>); 2] = [
            (
                "BEGIN",
                vec![
                    b"fixture-token",
                    begin.as_bytes(),
                    b"0",
                    b"1",
                    command,
                    b"host",
                    b"/fixture",
                    b"1000",
                ],
            ),
            (
                "END",
                vec![
                    b"fixture-token",
                    end.as_bytes(),
                    b"0",
                    b"1",
                    begin.as_bytes(),
                    status.as_bytes(),
                    b"1100",
                ],
            ),
        ];
        for (op, fields) in frames {
            let mut bytes = Vec::new();
            encode(&mut bytes, sequence, op, &fields);
            client.write_all(&bytes).await.unwrap();
            assert_eq!(receive(client, parser).await.op, "ERROR");
        }
    }

    fn prompt_context(generation: u64, status: &str) -> Frame {
        let mut prompt = frame("PROMPT_CONTEXT", generation, true);
        prompt.fields[6] = status.as_bytes().to_vec();
        prompt
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hints_ride_the_prompt_cycle_with_hint_next_and_complete_in_edit() {
        let (mut client, mut parser, state, connection, directory) = hinted(None).await;
        run(&mut client, &mut parser, 1, b"gti status", "127").await;
        let mut bytes = Vec::new();
        append(&mut bytes, &prompt_context(1, "127"));
        client.write_all(&bytes).await.unwrap();
        let prompt = receive(&mut client, &mut parser).await;
        assert_eq!(prompt.op, "PROMPT_RESULT");
        // F10-F13: id, the fix, 1-based index, count; the row leads the prompt text.
        assert_eq!(prompt.fields.len(), 14);
        let id = prompt.field_str(10).unwrap().to_owned();
        assert_ne!(id, "0");
        assert_eq!(&prompt.fields[11], b"git status");
        assert_eq!(
            (prompt.field_str(12), prompt.field_str(13)),
            (Some("1"), Some("1"))
        );
        let text = prompt.field_str(5).unwrap();
        assert!(text.starts_with("%B%F{blue}help:%f%b"), "{text}");
        assert!(text.contains("git status") && text.contains('\n'), "{text}");

        // EDIT: a prefix of the fix completes with the rest of it.
        let edit = |prefix: &[u8], reqid| {
            let mut out = Vec::new();
            let cursor = prefix.len().to_string().into_bytes();
            encode(
                &mut out,
                reqid,
                "EDIT",
                &[b"fixture-token", b"0", b"1", b"1", prefix, &cursor],
            );
            out
        };
        client.write_all(&edit(b"git s", 20)).await.unwrap();
        let ghost = receive(&mut client, &mut parser).await;
        assert_eq!(ghost.op, "EDIT_RESULT");
        assert_eq!(&ghost.fields[5], b"tatus");
        assert_eq!(ghost.field_str(8), Some("0"), "candidate id 0");
        assert_ne!(
            ghost.field_str(10),
            Some("0"),
            "context generation must not be 0"
        );

        // One candidate: with the whole fix typed there is nothing to cycle, so the edit takes
        // the ordinary path (here, no history service: an ERROR, not a ghost).
        client.write_all(&edit(b"git status", 21)).await.unwrap();
        assert_eq!(receive(&mut client, &mut parser).await.op, "ERROR");

        // HINT_NEXT with the only candidate wraps to the user's own text (F5 0); the
        // prompt comes back re-rendered, with the row.
        let next = |id: &str, reqid| {
            let mut out = Vec::new();
            encode(
                &mut out,
                reqid,
                "HINT_NEXT",
                &[b"fixture-token", b"0", b"0", b"1", id.as_bytes()],
            );
            out
        };
        client.write_all(&next(&id, 30)).await.unwrap();
        let result = receive(&mut client, &mut parser).await;
        assert_eq!(result.op, "HINT_RESULT");
        assert_eq!(result.fields.len(), 9);
        assert_eq!(&result.fields[..4], &prompt.fields[..4]);
        assert_eq!(
            (
                result.field_str(4),
                result.field_str(5),
                result.field_str(6)
            ),
            (Some(id.as_str()), Some("0"), Some("1"))
        );
        assert_eq!(&result.fields[7], b"git status");
        assert!(result
            .field_str(8)
            .unwrap()
            .starts_with("%B%F{blue}help:%f%b"));

        // A stale id answers F4 0 with nothing else.
        client.write_all(&next("999", 31)).await.unwrap();
        let stale = receive(&mut client, &mut parser).await;
        assert_eq!(stale.field_str(4), Some("0"));
        assert!(stale.fields[7].is_empty() && stale.fields[8].is_empty());

        // The next prompt, with no new failure, carries no hint: ten fields.
        bytes.clear();
        append(&mut bytes, &prompt_context(2, "127"));
        client.write_all(&bytes).await.unwrap();
        let quiet = receive(&mut client, &mut parser).await;
        assert_eq!(quiet.fields.len(), 10);
        assert!(!quiet.field_str(5).unwrap().contains("help:"));
        drop(client);
        connection.await.unwrap().unwrap();
        assert_eq!(state.session_count(), 0);
        let _ = std::fs::remove_dir_all(directory);
    }

    /// A history with two corrections of `git stauts`, so the hint has two candidates.
    fn history_with_two_fixes(directory: &std::path::Path) -> PathBuf {
        let path = directory.join("history.sqlite");
        let history = flazsh_history::History::open(&path).unwrap();
        let conn = history.connection();
        conn.execute("INSERT INTO places(host, dir) VALUES('h', '/fixture')", [])
            .unwrap();
        let mut at = 0;
        for (command, status) in [
            ("git stauts", 1),
            ("git status", 0),
            ("git stauts", 1),
            ("git status", 0),
            ("git stauts", 1),
            ("git stats", 0),
        ] {
            conn.execute(
                &format!("INSERT OR IGNORE INTO commands(argv) VALUES('{command}')"),
                [],
            )
            .unwrap();
            conn.execute(
                &format!(
                    "INSERT INTO history(session, command_id, place_id, exit_status, start_time, duration)
                     VALUES(1, (SELECT id FROM commands WHERE argv='{command}'), 1, {status}, {at}, 0)"
                ),
                [],
            )
            .unwrap();
            let id = conn.last_insert_rowid();
            conn.execute(
                &format!(
                    "INSERT INTO flazsh_timing(history_id, started_ms, finished_ms) VALUES({id}, {}, {})",
                    at * 1000,
                    at * 1000 + 500
                ),
                [],
            )
            .unwrap();
            at += 5;
        }
        path
    }

    #[tokio::test(flavor = "current_thread")]
    async fn no_ghost_when_the_fix_is_in_the_buffer_and_more_candidates_wait() {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("hints-wire-cycle-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let history = history_with_two_fixes(&directory);
        let (mut client, mut parser, _state, connection, bin_directory) =
            hinted(Some((history, false))).await;
        // Events queue behind the start-up scan; retry until the first hint arrives.
        let mut prompt = None;
        for attempt in 0..100u64 {
            run(
                &mut client,
                &mut parser,
                1 + attempt * 2,
                b"git stauts",
                "1",
            )
            .await;
            let mut bytes = Vec::new();
            append(&mut bytes, &prompt_context(1 + attempt, "1"));
            client.write_all(&bytes).await.unwrap();
            let reply = receive(&mut client, &mut parser).await;
            if reply.fields.len() == 14 {
                prompt = Some(reply);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let prompt = prompt.expect("a hint once the scan is done");
        let generation = prompt.field_str(4).unwrap().to_owned();
        assert_eq!(
            (prompt.field_str(12), prompt.field_str(13)),
            (Some("1"), Some("2"))
        );
        let fix = prompt.fields[11].clone();
        assert_eq!(fix, b"git status");
        let edit = |prefix: &[u8], reqid| {
            let mut out = Vec::new();
            let cursor = prefix.len().to_string().into_bytes();
            encode(
                &mut out,
                reqid,
                "EDIT",
                &[
                    b"fixture-token",
                    b"0",
                    b"1",
                    generation.as_bytes(),
                    prefix,
                    &cursor,
                ],
            );
            out
        };
        // A prefix still completes; the whole fix does not, so the next Ctrl+Space cycles.
        client.write_all(&edit(b"git sta", 500)).await.unwrap();
        let partial = receive(&mut client, &mut parser).await;
        assert_eq!(&partial.fields[5], b"tus");
        client.write_all(&edit(&fix, 501)).await.unwrap();
        let whole = receive(&mut client, &mut parser).await;
        assert_eq!(whole.op, "EDIT_RESULT");
        assert!(
            whole.fields[5].is_empty(),
            "an empty ghost clears the client's"
        );
        assert_ne!(whole.field_str(10), Some("0"));

        // After HINT_NEXT the new fix gets the same treatment.
        let mut bytes = Vec::new();
        encode(
            &mut bytes,
            600,
            "HINT_NEXT",
            &[
                b"fixture-token",
                b"0",
                b"0",
                generation.as_bytes(),
                prompt.field_str(10).unwrap().as_bytes(),
            ],
        );
        client.write_all(&bytes).await.unwrap();
        let next = receive(&mut client, &mut parser).await;
        assert_eq!(
            (next.field_str(5), next.field_str(6)),
            (Some("2"), Some("2"))
        );
        assert_eq!(&next.fields[7], b"git stats");
        client.write_all(&edit(b"git stats", 502)).await.unwrap();
        assert!(receive(&mut client, &mut parser).await.fields[5].is_empty());
        drop(client);
        connection.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(bin_directory);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn with_hints_off_prompts_keep_ten_fields_and_hint_next_is_stale() {
        let state = DaemonState::new(80);
        state.prompt.start().unwrap();
        assert!(!state.hints.enabled());
        let (mut client, server) = UnixStream::pair().unwrap();
        let connected = state.clone();
        let connection = tokio::spawn(async move { handle_connection(server, connected).await });
        let mut bytes = Vec::new();
        encode(
            &mut bytes,
            1,
            "HELLO",
            &[
                b"fixture-token",
                b"0",
                b"0",
                b"0",
                b"1",
                b"prompt",
                b"1",
                b"/fixture",
            ],
        );
        client.write_all(&bytes).await.unwrap();
        let mut parser = Parser::new(MAX_FRAME);
        assert_eq!(receive(&mut client, &mut parser).await.op, "HELLO_ACK");
        bytes.clear();
        append(&mut bytes, &prompt_context(1, "127"));
        client.write_all(&bytes).await.unwrap();
        assert_eq!(receive(&mut client, &mut parser).await.fields.len(), 10);
        bytes.clear();
        encode(
            &mut bytes,
            5,
            "HINT_NEXT",
            &[b"fixture-token", b"0", b"0", b"1", b"1"],
        );
        client.write_all(&bytes).await.unwrap();
        let stale = receive(&mut client, &mut parser).await;
        assert_eq!(
            (stale.op.as_str(), stale.field_str(4)),
            ("HINT_RESULT", Some("0"))
        );
        drop(client);
        connection.await.unwrap().unwrap();
    }

    /// A hostile frame costs its sender the connection and nothing else: a huge advertised
    /// length, an unterminated header and binary noise each close that connection (no
    /// buffering of the claimed size), while another connection is still served.
    #[tokio::test(flavor = "current_thread")]
    async fn hostile_frames_close_only_their_own_connection() {
        let state = DaemonState::new(81);
        let (mut good, server) = UnixStream::pair().unwrap();
        let live = state.clone();
        let serving = tokio::spawn(async move { handle_connection(server, live).await });
        let hostile: [&[u8]; 4] = [
            b"18446744073709551615\t1\tPING\n",
            b"99999999\t1\tPING\n",
            &[b'7'; 4096],
            b"\xff\x00\x01garbage without structure\n",
        ];
        for bytes in hostile {
            let (mut bad, server) = UnixStream::pair().unwrap();
            let connected = state.clone();
            let connection =
                tokio::spawn(async move { handle_connection(server, connected).await });
            let _ = bad.write_all(bytes).await;
            tokio::time::timeout(Duration::from_secs(3), connection)
                .await
                .expect("a hostile frame must end its connection")
                .unwrap()
                .ok();
            let mut byte = [0u8; 1];
            assert_eq!(
                bad.read(&mut byte).await.unwrap_or(0),
                0,
                "closed, no reply"
            );
        }
        let mut out = Vec::new();
        encode(&mut out, 9, "PING", &[]);
        good.write_all(&out).await.unwrap();
        let mut parser = Parser::new(MAX_FRAME);
        assert_eq!(receive(&mut good, &mut parser).await.reqid, 9);
        drop(good);
        serving.await.unwrap().unwrap();
    }

    #[test]
    fn batch_supersession_and_generation_cancel_are_ordered() {
        let frames = [
            frame("PROMPT_CONTEXT", 1, true),
            frame("PROMPT_CANCEL", 1, true),
            frame("PROMPT_CONTEXT", 2, true),
            frame("PROMPT_CONTEXT", 3, true),
        ];
        assert_eq!(superseded_prompts(&frames), [true, false, true, false]);
        assert_eq!(
            superseded_prompts(&[
                frame("PROMPT_CANCEL", 2, true),
                frame("PROMPT_CONTEXT", 3, true)
            ]),
            [false, false]
        );
    }
    #[tokio::test(flavor = "current_thread")]
    async fn rapid_sync_prompts_cancel_without_ack_or_push_and_disconnect_leaves_idle_workers() {
        let directory = fixture_directory();
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(".git"), "gitdir: absent-private-fixture").unwrap();
        let state = DaemonState::new(77);
        state.prompt.start().unwrap();
        let updates = tokio::spawn(state.prompt.clone().run_updates());
        let (mut client, server) = UnixStream::pair().unwrap();
        let connected = state.clone();
        let connection = tokio::spawn(async move { handle_connection(server, connected).await });
        let mut bytes = Vec::new();
        encode(
            &mut bytes,
            1,
            "HELLO",
            &[
                b"fixture-token",
                b"0",
                b"0",
                b"0",
                b"1",
                b"prompt",
                b"1",
                b"/fixture",
            ],
        );
        client.write_all(&bytes).await.unwrap();
        let mut parser = Parser::new(MAX_FRAME);
        assert_eq!(receive(&mut client, &mut parser).await.op, "HELLO_ACK");
        bytes.clear();
        for generation in 1..=30 {
            append(&mut bytes, &frame("PROMPT_CONTEXT", generation, true));
            if generation < 30 {
                append(&mut bytes, &frame("PROMPT_CANCEL", generation, true));
            }
        }
        client.write_all(&bytes).await.unwrap();
        let response = receive(&mut client, &mut parser).await;
        assert_eq!(response.op, "PROMPT_RESULT");
        assert_eq!(response.field_str(3), Some("30"));
        bytes.clear();
        append(&mut bytes, &frame("PROMPT_CANCEL", 29, true));
        append(&mut bytes, &frame("PROMPT_CANCEL", 30, true));
        encode(
            &mut bytes,
            50,
            "PING",
            &[b"fixture-token", b"0", b"0", b"30", b"cancel-fence"],
        );
        client.write_all(&bytes).await.unwrap();
        assert_eq!(receive(&mut client, &mut parser).await.op, "PONG");
        let mut byte = [0];
        assert!(
            tokio::time::timeout(Duration::from_millis(150), client.read(&mut byte))
                .await
                .is_err()
        );
        drop(client);
        connection.await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let work = state.prompt.work_stats();
                if work.queued == 0 && work.running == 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(state.session_count(), 0);
        updates.abort();
        let _ = std::fs::remove_dir_all(directory);
    }
    #[tokio::test(flavor = "current_thread")]
    async fn a_held_first_reply_goes_out_when_git_never_reports() {
        let state = DaemonState::new(78);
        state.prompt.start().unwrap();
        // No `run_updates`: no git result is ever applied, so only the bound can answer.
        let (mut client, server) = UnixStream::pair().unwrap();
        let connected = state.clone();
        let connection = tokio::spawn(async move { handle_connection(server, connected).await });
        let mut bytes = Vec::new();
        let hello: [&[u8]; 8] = [
            b"fixture-token",
            b"0",
            b"0",
            b"0",
            b"1",
            b"prompt",
            b"1",
            b"/fixture",
        ];
        encode(&mut bytes, 1, "HELLO", &hello);
        client.write_all(&bytes).await.unwrap();
        let mut parser = Parser::new(MAX_FRAME);
        assert_eq!(receive(&mut client, &mut parser).await.op, "HELLO_ACK");
        bytes.clear();
        append(&mut bytes, &frame("PROMPT_CONTEXT", 1, true));
        client.write_all(&bytes).await.unwrap();
        let response = receive(&mut client, &mut parser).await;
        assert_eq!(response.op, "PROMPT_RESULT");
        assert_eq!(response.field_str(3), Some("1"));
        drop(client);
        connection.await.unwrap().unwrap();
    }
    #[tokio::test(flavor = "current_thread")]
    async fn newest_edit_and_cursor_generation_reply_without_cancel_ack_or_lost_durable_write() {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("edit-socket-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let database = directory.join("history.sqlite");
        let (service, ready) =
            flazsh_service::Service::start(database, flazsh_service::Mode::ReadWrite).unwrap();
        ready.await.unwrap().unwrap();
        let state = DaemonState::new(78);
        state.set_history(service.clone(), true);
        let (mut client, server) = UnixStream::pair().unwrap();
        let connected = state.clone();
        let connection = tokio::spawn(async move { handle_connection(server, connected).await });
        let mut bytes = Vec::new();
        encode(
            &mut bytes,
            1,
            "HELLO",
            &[
                b"fixture-token",
                b"0",
                b"0",
                b"0",
                b"1",
                b"history",
                b"1",
                b"/fixture",
            ],
        );
        client.write_all(&bytes).await.unwrap();
        let mut parser = Parser::new(MAX_FRAME);
        assert_eq!(receive(&mut client, &mut parser).await.op, "HELLO_ACK");
        bytes.clear();
        encode(
            &mut bytes,
            2,
            "CONTEXT",
            &[b"fixture-token", b"0", b"0", b"1", b"/fixture"],
        );
        client.write_all(&bytes).await.unwrap();
        assert_eq!(receive(&mut client, &mut parser).await.op, "CONTEXT_READY");
        bytes.clear();
        for generation in 1..=30 {
            let editor = generation.to_string();
            encode(
                &mut bytes,
                generation + 10,
                "EDIT",
                &[
                    b"fixture-token",
                    b"0",
                    editor.as_bytes(),
                    b"1",
                    b"typing",
                    if generation % 2 == 0 { b"6" } else { b"2" },
                ],
            );
            if generation < 30 {
                encode(
                    &mut bytes,
                    0,
                    "EDIT_CANCEL",
                    &[b"fixture-token", b"0", editor.as_bytes(), b"1"],
                );
            }
        }
        client.write_all(&bytes).await.unwrap();
        let response = receive(&mut client, &mut parser).await;
        assert_eq!(response.op, "EDIT_RESULT");
        assert_eq!(response.field_str(2), Some("30"));
        assert_eq!(service.optional_stats().queries_started, 1);
        bytes.clear();
        encode(
            &mut bytes,
            41,
            "EDIT",
            &[b"fixture-token", b"0", b"31", b"1", b"obsolete", b"8"],
        );
        encode(
            &mut bytes,
            0,
            "EDIT_CANCEL",
            &[b"fixture-token", b"0", b"31", b"1"],
        );
        encode(
            &mut bytes,
            50,
            "BEGIN",
            &[
                b"fixture-token",
                b"1",
                b"31",
                b"1",
                b"durable command",
                b"fixture",
                b"/fixture",
                b"1000",
            ],
        );
        client.write_all(&bytes).await.unwrap();
        assert_eq!(receive(&mut client, &mut parser).await.op, "DURABLE");
        assert_eq!(service.optional_stats().queries_started, 1);
        let mut byte = [0];
        assert!(
            tokio::time::timeout(Duration::from_millis(100), client.read(&mut byte))
                .await
                .is_err()
        );
        drop(client);
        connection.await.unwrap().unwrap();
        assert_eq!(state.session_count(), 0);
    }
    #[test]
    fn optional_batch_cancels_stale_prompt_context_but_preserves_same_line_context_across_cursor_changes(
    ) {
        let mut context = frame("CONTEXT", 1, false);
        let mut edit = frame("EDIT", 1, false);
        edit.fields[2] = b"5".to_vec();
        let mut cancel = frame("EDIT_CANCEL", 1, false);
        cancel.fields[2] = b"5".to_vec();
        assert_eq!(
            superseded_optional(&[context.clone(), edit.clone(), cancel]),
            [false, true, false]
        );
        let prompt_cancel = frame("PROMPT_CANCEL", 1, true);
        context.reqid = 20;
        context.fields[3] = b"2".to_vec();
        edit.reqid = 21;
        edit.fields[3] = b"2".to_vec();
        let frames = [
            frame("CONTEXT", 1, false),
            frame("EDIT", 1, false),
            prompt_cancel,
            frame("PROMPT_CONTEXT", 2, true),
            context,
            edit,
        ];
        assert_eq!(
            superseded_optional(&frames),
            [true, true, false, false, false, false]
        );
    }
}

#[cfg(test)]
mod fd_limit_tests {
    use super::fd_soft_limit_target;

    #[test]
    fn low_soft_limit_is_raised_to_the_cap_or_the_hard_limit() {
        assert_eq!(fd_soft_limit_target(256, libc::RLIM_INFINITY), Some(10_240));
        assert_eq!(fd_soft_limit_target(256, 1_000), Some(1_000));
        assert_eq!(fd_soft_limit_target(256, 10_240), Some(10_240));
    }

    #[test]
    fn a_limit_already_at_or_above_the_target_is_left_alone() {
        assert_eq!(fd_soft_limit_target(10_240, libc::RLIM_INFINITY), None);
        assert_eq!(fd_soft_limit_target(20_000, libc::RLIM_INFINITY), None);
        assert_eq!(fd_soft_limit_target(1_000, 1_000), None);
    }
}

#[cfg(test)]
mod socket_file_tests {
    use super::SocketFile;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_change_within_the_same_second_is_another_socket_file() {
        let path = std::env::temp_dir().join(format!("flazsh-ctime-{}", std::process::id()));
        std::fs::write(&path, "").unwrap();
        let before = SocketFile::at(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let after = SocketFile::at(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(before.same_inode(&after));
        assert_ne!(before, after);
    }
}
