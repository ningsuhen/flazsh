//! Transport: Unix stream socket server.
//!
//! - Socket at `$TMPDIR/flazsh-$UID.sock` (0600).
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

/// Machine-wide singleton: one daemon per user, whatever `$TMPDIR` or socket path it was
/// started with. The kernel owns the lock (`flock`), so it is released when the holder dies
/// by any means; the pid record is only for the contender's diagnostics and liveness check.
struct MachineLock {
    _file: std::fs::File,
}
impl MachineLock {
    /// `$FLAZSH_LOCK` (tests), else `/var/tmp/flazsh-$UID.lock`: fixed, not per-session.
    fn path() -> PathBuf {
        std::env::var_os("FLAZSH_LOCK")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(format!("/var/tmp/flazsh-{}.lock", unsafe {
                    libc::getuid()
                }))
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
        if !metadata.is_file() || metadata.uid() != unsafe { libc::getuid() } {
            anyhow::bail!("machine lock is not an owned regular file");
        }
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let mut record = String::new();
            let _ = file.read_to_string(&mut record);
            let pid = record.lines().next().and_then(|l| l.parse::<i32>().ok());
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
        file.sync_data().ok();
        Ok(Self { _file: file })
    }
}

struct SocketGuard {
    _machine: MachineLock,
    _lock: std::fs::File,
    path: PathBuf,
    identity: Option<(u64, u64)>,
}
impl SocketGuard {
    /// `activated`: launchd owns the socket file, so it must not be probed or removed.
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
        if !metadata.is_file() || metadata.uid() != unsafe { libc::getuid() } {
            anyhow::bail!("daemon lock is not an owned regular file");
        }
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            anyhow::bail!("another daemon owns the socket lock");
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&path)
            .map_err(|_| ())
            .and_then(|m| if activated { Err(()) } else { Ok(m) })
        {
            if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::getuid() } {
                anyhow::bail!("socket path is not an owned socket");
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
        if let (Some(identity), Ok(metadata)) =
            (self.identity, std::fs::symlink_metadata(&self.path))
        {
            if identity == (metadata.dev(), metadata.ino()) {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// The listener launchd created from the plist's `Sockets` entry, if this process was
/// launched by it. launchd keeps the socket bound across daemon restarts, so connects made
/// while the daemon is down queue in the kernel instead of failing with ENOENT/ECONNREFUSED.
fn launchd_listener() -> Option<UnixListener> {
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

/// Reassembly bound for the streaming parser (bytes). Normal frames are ≤ 8 KiB;
/// larger history records are chunked, so this is the max a single reassembled
/// frame may be.
pub const MAX_FRAME: usize = 8192 + 128;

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

/// The daemon socket path: `$TMPDIR/flazsh-$UID.sock`.
pub fn socket_path() -> PathBuf {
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
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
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
    /// listener. Removes a stale socket first.
    ///
    /// Uses the standard library for the address and descriptor, then `listen`
    /// directly to set `LISTEN_BACKLOG` without adding a socket2 dependency.
    fn bind() -> Result<(tokio::net::UnixListener, SocketGuard)> {
        let path = socket_path();
        if let Some(std_listener) = launchd_listener() {
            let guard = SocketGuard::acquire(path, true)?;
            tracing::info!("flazsh socket activated by launchd");
            return Ok((prepare_listener(std_listener)?, guard));
        }
        let mut guard = SocketGuard::acquire(path.clone(), false)?;

        // std handles platform sockaddr lengths and creates a CLOEXEC descriptor.
        let std_listener =
            UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
        let metadata = std::fs::symlink_metadata(&path)?;
        guard.identity = Some((metadata.dev(), metadata.ino()));
        if unsafe { libc::listen(std_listener.as_raw_fd(), LISTEN_BACKLOG as i32) } < 0 {
            return Err(std::io::Error::last_os_error()).context("set socket listen backlog");
        }
        // 0600 plus peer credentials: only the owner may connect.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .context("chmod socket 0600")?;
        Ok((prepare_listener(std_listener)?, guard))
    }

    /// Run the accept loop until it errors. Spawns a task per connection.
    pub async fn run(&self) -> Result<()> {
        let (listener, _guard) = Self::bind()?;
        let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(1024));
        let path = socket_path();
        tracing::info!(
            socket = %path.display(),
            backlog = LISTEN_BACKLOG,
            "flazsh listening"
        );
        loop {
            // accept errors are per-connection or transient (EMFILE under fd
            // pressure, ECONNABORTED when a peer vanishes in the backlog);
            // none may take down the daemon serving every shell.
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => {
                    tracing::warn!(%error, "accept failed");
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
                    ) {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    continue;
                }
            };
            if !stream
                .peer_cred()
                .is_ok_and(|cred| cred.uid() == unsafe { libc::getuid() })
            {
                continue;
            }
            let Ok(permit) = permits.clone().try_acquire_owned() else {
                continue;
            };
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
    let mut history_chunks = crate::history::Chunks::default();
    let mut optional_edit: Option<crate::history::OptionalResponse> = None;
    let mut optional_context: Option<crate::history::OptionalResponse> = None;
    let mut optional_prompt = 0u64;
    let mut cancelled_prompt = None::<u64>;
    let mut edit_high = None::<(u64, u64, u64)>;
    let mut edit_floor = (0u64, 0u64);
    let mut context_high = None::<(u64, u64)>;

    loop {
        tokio::select! {
            biased;
            ready = stream.readable() => { ready.context("read")?; }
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
                    if let Some(update) = state.prompt.update_for(sid, frame) {
                        stream.write_all(&update).await.context("prompt update")?;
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
                        if let Some(response) = state.prompt.request(sid, &frame) {
                            if state.prompt.waiting(sid) {
                                last_prompt = Some(frame);
                            } else {
                                last_prompt = None;
                            }
                            response
                        } else {
                            continue;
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
                                    crate::history::dispatch(&complete, sid, &state).await
                                }
                                Err(message) => crate::history::chunk_error(&frame, message),
                            }
                        } else if crate::history::handles(&frame.op) {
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
            unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_SETFD, 0) },
            0
        );
        let listener = prepare_listener(listener).unwrap();
        let fd = listener.as_raw_fd();
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        assert_ne!(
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
    async fn receive(client: &mut UnixStream, parser: &mut Parser) -> Frame {
        tokio::time::timeout(Duration::from_secs(3), async {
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
