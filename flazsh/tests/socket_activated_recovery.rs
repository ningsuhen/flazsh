//! A socket-activated daemon whose socket file is removed recovers by itself.
//!
//! Under socket activation the service manager hands the daemon a listening descriptor and
//! owns the path, so the daemon cannot simply replace the socket. Once the file is deleted,
//! though, nothing owns it: only a new bind puts it back, and until then new shells get
//! ENOENT while the daemon keeps serving on a descriptor no path names. The daemon therefore
//! rebinds whenever the path is missing, activated or not, and checks once at startup as
//! well as on its 30 s tick.
//!
//! These tests start the daemon the way a service manager would: an inherited descriptor at
//! fd 3 with LISTEN_PID and LISTEN_FDS set. That hand-off only exists on Linux; on macOS
//! activation comes from launchd, so the activation test below is Linux-only.
use std::io::Read;
#[cfg(target_os = "linux")]
use std::io::{BufRead, BufReader};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Kills the daemon when dropped, even if a check panics, so no test daemon lingers.
struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_until(timeout: Duration, predicate: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !predicate() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// A daemon started as a service manager would start it, plus its log, so a test can wait
/// for it to be listening rather than guessing.
#[cfg(target_os = "linux")]
struct Activated {
    /// Held so the daemon lives until the test drops it; never read.
    _daemon: Daemon,
    log: Arc<Mutex<String>>,
}

/// Start the daemon with `fd` inherited at descriptor 3, LISTEN_PID and LISTEN_FDS set. The
/// shell keeps its pid across `exec`, so LISTEN_PID matches the daemon's, which is what the
/// activation check compares.
#[cfg(target_os = "linux")]
fn spawn_activated(fd: i32, socket: &Path, lock: &Path, tmp: &Path) -> Activated {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("exec env LISTEN_PID=$$ LISTEN_FDS=1 \"$0\"")
        .arg(env!("CARGO_BIN_EXE_flazsh"))
        .env("FLAZSH_SOCKET", socket)
        .env("FLAZSH_LOCK", lock)
        .env("TMPDIR", tmp)
        .env_remove("FLAZSH_HISTORY_DB")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // SAFETY: pre_exec runs the closure in the forked child before exec, where only
    // async-signal-safe calls are allowed; dup2 is one, and it clears FD_CLOEXEC on
    // descriptor 3 so the descriptor survives the exec.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut daemon = Daemon(command.spawn().expect("spawn daemon"));

    // Read line by line: the log has to be usable while the daemon is still running.
    let log = Arc::new(Mutex::new(String::new()));
    if let Some(pipe) = daemon.0.stderr.take() {
        let sink = Arc::clone(&log);
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                let mut log = sink.lock().unwrap();
                log.push_str(&line);
                log.push('\n');
            }
        });
    }
    Activated {
        _daemon: daemon,
        log,
    }
}

/// Bind a socket at `path` and leave the descriptor inheritable, so the child can take it.
#[cfg(target_os = "linux")]
fn inheritable_listener(path: &Path) -> UnixListener {
    let listener = UnixListener::bind(path).unwrap();
    let fd = listener.as_raw_fd();
    // SAFETY: fcntl F_GETFD on a live descriptor takes plain integers.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    assert!(flags >= 0, "read the descriptor flags");
    // dup2 leaves the flags alone when old and new are the same descriptor, so clear it here.
    // SAFETY: fcntl F_SETFD on the same live descriptor takes plain integers.
    let cleared = unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) };
    assert!(cleared >= 0, "clear close-on-exec");
    listener
}

/// Connect to `path` without waiting. A listener whose queue is full answers EAGAIN at once,
/// where a blocking connect would sleep for room that never comes. Returns the descriptor,
/// which the caller keeps open: closing it would free the queue slot it took.
#[cfg(target_os = "linux")]
fn connect_nowait(path: &Path) -> std::io::Result<i32> {
    // SAFETY: `socket` takes plain integers and returns a descriptor or -1.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Closes `fd` and hands back the error, so a failed step leaves no descriptor behind.
    let abandon = |error: std::io::Error| -> std::io::Result<i32> {
        // SAFETY: `fd` is a descriptor this function opened and has not closed.
        unsafe { libc::close(fd) };
        Err(error)
    };
    // SAFETY: `fcntl` F_GETFL on a live descriptor takes plain integers.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return abandon(std::io::Error::last_os_error());
    }
    // SAFETY: `fcntl` F_SETFL on the same live descriptor takes plain integers.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return abandon(std::io::Error::last_os_error());
    }
    // SAFETY: `sockaddr_un` holds a family and a path array, plain integers and bytes with no
    // uninitialised padding, so zeroed is a valid value; both fields are set below before the
    // address reaches `connect`.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() {
        return abandon(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "socket path does not fit",
        ));
    }
    // SAFETY: the copy is bounded by the check above, and the NUL fits in the same array.
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            address.sun_path.as_mut_ptr().cast::<u8>(),
            bytes.len(),
        );
        address.sun_path[bytes.len()] = 0;
    }
    // SAFETY: `connect` on the descriptor above, with a `sockaddr_un` of the size given.
    let result = unsafe {
        libc::connect(
            fd,
            std::ptr::addr_of!(address).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if result < 0 {
        return abandon(std::io::Error::last_os_error());
    }
    Ok(fd)
}

/// A socket-activated daemon recovers when its socket file is deleted, when it is restarted
/// with the file still missing, and when it is restarted over a file an earlier daemon left
/// behind with nobody listening on it.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "three daemons and two 30 s ticks; run with --ignored"]
fn socket_activated_daemon_recovers_from_a_deleted_socket_file() {
    let tmp = std::env::temp_dir().join(format!("flazsh-activated-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let socket = tmp.join("test.sock");
    let lock = tmp.join("test.lock");

    // The manager hands over a live socket, then the file goes away.
    let listener = inheritable_listener(&socket);
    let fd = listener.as_raw_fd();
    let activated = spawn_activated(fd, &socket, &lock, &tmp);
    // Drop our own listener: the daemon holds the only descriptor now, so a connect can
    // only succeed through it.
    drop(listener);
    assert!(
        wait_until(Duration::from_secs(30), || {
            activated.log.lock().unwrap().contains("flazsh listening")
        }),
        "the activated daemon never started listening:\n{}",
        activated.log.lock().unwrap()
    );

    std::fs::remove_file(&socket).unwrap();
    assert!(
        wait_until(Duration::from_secs(60), || {
            UnixStream::connect(&socket).is_ok()
        }),
        "the daemon should put the socket file back within 60 s:\n{}",
        activated.log.lock().unwrap()
    );
    drop(activated);

    // Restarted with the file still missing: the startup check has to cover it, not the tick.
    std::fs::remove_file(&socket).unwrap();
    let listener = inheritable_listener(&socket);
    let fd = listener.as_raw_fd();
    std::fs::remove_file(&socket).unwrap();
    let activated = spawn_activated(fd, &socket, &lock, &tmp);
    drop(listener);
    assert!(
        wait_until(Duration::from_secs(60), || {
            UnixStream::connect(&socket).is_ok()
        }),
        "a daemon started without its socket file should recover within 60 s:\n{}",
        activated.log.lock().unwrap()
    );
    drop(activated);

    // A daemon that rebound and was then killed leaves its socket file behind with nobody
    // listening on it. The manager restarts the daemon on its own descriptor, so the file
    // is stale and a connect to it is refused: the new daemon has to notice and replace it.
    // This phase keeps the manager's listener alive, because the descriptor handed to the
    // next daemon is the manager's, not the file's.
    let _ = std::fs::remove_file(&socket);
    let listener = inheritable_listener(&socket);
    let fd = listener.as_raw_fd();
    let first = spawn_activated(fd, &socket, &lock, &tmp);
    assert!(
        wait_until(Duration::from_secs(30), || {
            first.log.lock().unwrap().contains("flazsh listening")
        }),
        "the activated daemon never started listening:\n{}",
        first.log.lock().unwrap()
    );

    // The file goes away, the daemon puts it back, and then it is killed: the file stays.
    std::fs::remove_file(&socket).unwrap();
    // Wait for the log line, not the file: the file exists from `bind`, and the daemon records
    // it only afterwards. Killed in between, it leaves a file the next daemon rightly ignores.
    assert!(
        wait_until(Duration::from_secs(60), || {
            first.log.lock().unwrap().contains("rebound socket")
        }),
        "the daemon should put the socket file back:\n{}",
        first.log.lock().unwrap()
    );
    drop(first);
    assert!(socket.exists(), "the killed daemon left its socket file");

    // Restarted on the manager's descriptor, with the stale file still in place.
    let second = spawn_activated(fd, &socket, &lock, &tmp);
    assert!(
        wait_until(Duration::from_secs(60), || {
            UnixStream::connect(&socket).is_ok()
        }),
        "a daemon started over a stale socket file should replace it within 60 s:\n{}",
        second.log.lock().unwrap()
    );
    drop(second);
    drop(listener);

    // A live manager listener with a full queue. On macOS a connect to it is refused, and the
    // probe read that as stale and deleted the file, stranding the panes queued behind the
    // manager. Linux answers EAGAIN instead, so this phase cannot reproduce the refusal; it
    // pins the invariant the record gives instead: a daemon leaves a socket file it did not
    // bind alone, whatever the queue is doing.
    let _ = std::fs::remove_file(&socket);
    let listener = inheritable_listener(&socket);
    let fd = listener.as_raw_fd();
    let manager = std::fs::symlink_metadata(&socket).unwrap();
    // Fill the queue: connect without accepting, so the listener has no room left. A blocking
    // connect would sleep here instead of reporting the queue full, so each attempt is
    // non-blocking. The descriptor limit can come before the queue does; either way the phase
    // still pins what it is for.
    let mut queued = Vec::new();
    for _ in 0..512 {
        match connect_nowait(&socket) {
            Ok(fd) => {
                // SAFETY: `fcntl` F_SETFD on a live descriptor takes plain integers. The queued
                // connections belong to this test, so the daemon must not inherit them.
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
                queued.push(fd);
            }
            // Full, or the descriptors ran out: either way there is nothing more to queue.
            Err(_) => break,
        }
    }
    let fourth = spawn_activated(fd, &socket, &lock, &tmp);
    assert!(
        wait_until(Duration::from_secs(30), || {
            fourth.log.lock().unwrap().contains("flazsh listening")
        }),
        "the activated daemon never started listening:\n{}",
        fourth.log.lock().unwrap()
    );
    let current = std::fs::symlink_metadata(&socket).unwrap();
    assert_eq!(
        (current.dev(), current.ino()),
        (manager.dev(), manager.ino()),
        "the daemon replaced the manager's socket file:\n{}",
        fourth.log.lock().unwrap()
    );
    drop(fourth);
    drop(listener);
    for queued_fd in queued {
        // SAFETY: each descriptor is one `connect_nowait` opened and this loop closes once.
        unsafe { libc::close(queued_fd) };
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

/// The daemon reports a lost socket file once, not on every 30 s tick, and still rebinds
/// the one it owns. Two ticks must pass for the count to mean anything.
#[test]
#[ignore = "takes 75 seconds; run with --ignored"]
fn daemon_reports_a_lost_socket_once() {
    let tmp = std::env::temp_dir().join(format!("flazsh-socket-recovery-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let socket = tmp.join("test.sock");
    let lock = tmp.join("test.lock");

    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("FLAZSH_SOCKET", &socket)
            .env("FLAZSH_LOCK", &lock)
            .env_remove("FLAZSH_HISTORY_DB")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn daemon"),
    );
    // `read_to_string` returns only at EOF, so the log can be counted just once the daemon
    // is gone and the reader has joined.
    let stderr = Arc::new(Mutex::new(String::new()));
    let reader = daemon.0.stderr.take().map(|mut pipe| {
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            *sink.lock().unwrap() = text;
        })
    });

    let started = wait_until(Duration::from_secs(30), || {
        UnixStream::connect(&socket).is_ok()
    });
    if !started {
        drop(daemon);
        if let Some(reader) = reader {
            let _ = reader.join();
        }
        let logged = stderr.lock().unwrap().clone();
        panic!("daemon never listened; stderr:\n{logged}");
    }

    std::fs::remove_file(&socket).unwrap();
    assert!(
        wait_until(Duration::from_secs(35), || socket.exists()),
        "the daemon should rebind the socket it owns"
    );
    // Two more ticks: a per-tick warning would show up here.
    std::thread::sleep(Duration::from_secs(65));

    drop(daemon);
    if let Some(reader) = reader {
        let _ = reader.join();
    }
    let logged = stderr.lock().unwrap().clone();
    let reports = logged.matches("socket file is gone").count();
    assert_eq!(
        reports, 1,
        "the loss must be logged once, not every 30 s; got {reports}:\n{logged}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
