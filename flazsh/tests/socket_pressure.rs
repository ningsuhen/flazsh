//! The real daemon binary under socket pressure, on a private TMPDIR (never the live socket):
//! a flood of silent connections that fills the accept path, and a client that sends requests
//! but never reads, which blocks the daemon's writes to it. In both cases a well-behaved client
//! must still be served and the daemon must stay up.
mod support;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use flazsh::framing::{encode, Parser};
use flazsh::transport::{HELLO_DEADLINE, LISTEN_BACKLOG, MAX_FRAME};

const TOKEN: &[u8] = b"pressure-token";
/// Resident growth allowed during the no-read flood (the flood itself is about 80 MB of PONGs).
const RSS_GROWTH_CAP_KIB: u64 = 32 * 1024;

struct Daemon {
    child: Child,
    dir: PathBuf,
    socket: PathBuf,
}

impl Daemon {
    fn start(name: &str) -> Self {
        // Short path: sun_path is limited to 104 bytes.
        let dir = std::env::temp_dir().join(format!("fz-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let socket = dir.join(format!("flazsh-{uid}.sock"));
        let child = Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &dir)
            .env("FLAZSH_LOCK", dir.join("daemon.lock"))
            .env_remove("FLAZSH_HISTORY_DB")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self { child, dir, socket };
        support::wait_for_listener(&daemon.socket, Duration::from_secs(10));
        daemon
    }

    /// Resident set size in KiB, from `ps` (the same on macOS and Linux).
    fn rss_kib(&self) -> u64 {
        let out = Command::new("ps")
            .args(["-o", "rss=", "-p", &self.child.id().to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Raise the soft descriptor limit to `want` if the hard limit allows it.
fn raise_fd_limit(want: libc::rlim_t) -> bool {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid out-pointer for the duration of the call.
    unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    if limit.rlim_cur >= want {
        return true;
    }
    if limit.rlim_max < want {
        return false;
    }
    limit.rlim_cur = want;
    // SAFETY: `limit` is a valid in-pointer for the duration of the call.
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 }
}

fn hello() -> Vec<u8> {
    let mut out = Vec::new();
    encode(
        &mut out,
        1,
        "HELLO",
        &[TOKEN, b"0", b"0", b"0", b"1", b"prompt", b"1", b"/fixture"],
    );
    out
}

fn ping(reqid: u64, nonce: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    encode(&mut out, reqid, "PING", &[TOKEN, b"0", b"0", b"0", nonce]);
    out
}

/// Read until one frame arrives and return its op, or the error that ended the wait.
fn try_read_op(stream: &mut UnixStream, within: Duration) -> Result<String, String> {
    stream.set_read_timeout(Some(within)).unwrap();
    let mut parser = Parser::new(MAX_FRAME);
    let mut ops = Vec::new();
    let mut bytes = [0; 8192];
    while ops.is_empty() {
        match stream.read(&mut bytes) {
            Ok(0) => return Err("daemon closed the connection".into()),
            Ok(n) => parser
                .feed(&bytes[..n], |frame| ops.push(frame.op))
                .unwrap(),
            Err(error) => return Err(format!("no reply within {within:?}: {error}")),
        }
    }
    Ok(ops.swap_remove(0))
}

fn read_op(stream: &mut UnixStream, within: Duration) -> String {
    try_read_op(stream, within).unwrap_or_else(|error| panic!("{error}"))
}

/// A new client says HELLO and PING and gets HELLO_ACK and PONG.
fn try_serve(socket: &Path, within: Duration) -> Result<(), String> {
    let mut client = UnixStream::connect(socket).map_err(|error| error.to_string())?;
    client
        .write_all(&hello())
        .map_err(|error| error.to_string())?;
    assert_eq!(try_read_op(&mut client, within)?, "HELLO_ACK");
    client
        .write_all(&ping(2, b"probe"))
        .map_err(|error| error.to_string())?;
    assert_eq!(try_read_op(&mut client, within)?, "PONG");
    Ok(())
}

fn assert_served(socket: &Path, within: Duration) {
    try_serve(socket, within).unwrap_or_else(|error| panic!("{error}"));
}

/// Connect, waiting out a full accept queue. macOS caps the AF_UNIX backlog at
/// `kern.ipc.somaxconn` (128) whatever `listen` was asked for, so a connect loop that
/// outruns the daemon's accept loop meets ECONNREFUSED even on a healthy daemon; the
/// queue drains as it accepts. The deadline turns a genuinely wedged daemon into a
/// failure instead of a hang.
fn connect_queued(socket: &Path, deadline: Instant) -> UnixStream {
    let mut backoff = Duration::from_millis(1);
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => return stream,
            Err(error) if error.raw_os_error() == Some(libc::ECONNREFUSED) => {
                assert!(
                    Instant::now() < deadline,
                    "daemon stopped accepting within the deadline: {error}"
                );
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(50));
            }
            Err(error) => panic!("connect failed: {error}"),
        }
    }
}

#[test]
fn flood_of_silent_connections_does_not_wedge_the_daemon() {
    // More connections than the daemon holds permits for: the surplus waits in the listen backlog.
    let flood = LISTEN_BACKLOG as usize + 100;
    if !raise_fd_limit(flood as libc::rlim_t + 256) {
        // A skip that prints is invisible in CI, so it fails there; locally it still skips.
        assert!(
            std::env::var_os("CI").is_none(),
            "hard descriptor limit is below {}: the flood test cannot run",
            flood + 256
        );
        eprintln!("skipped: hard descriptor limit is below {}", flood + 256);
        return;
    }
    let mut daemon = Daemon::start("flood");
    let deadline = Instant::now() + Duration::from_secs(30);
    let silent: Vec<UnixStream> = (0..flood)
        .map(|_| connect_queued(&daemon.socket, deadline))
        .collect();
    assert!(daemon.alive());
    // The silent ones hold every permit, so a newcomer queues in the backlog: it is not refused,
    // and it is served once the HELLO deadline drops the silent ones. No restart, no reconnect.
    try_serve(&daemon.socket, HELLO_DEADLINE * 3)
        .unwrap_or_else(|error| panic!("queued newcomer was not served: {error}"));
    assert!(daemon.alive());
    drop(silent);
    assert_served(&daemon.socket, Duration::from_secs(5));
}

#[test]
fn client_that_never_reads_blocks_only_its_own_connection() {
    let mut daemon = Daemon::start("noread");
    let mut stuck = UnixStream::connect(&daemon.socket).unwrap();
    stuck.write_all(&hello()).unwrap();
    assert_eq!(read_op(&mut stuck, Duration::from_secs(5)), "HELLO_ACK");

    // Pour PINGs in and never read the PONGs, until the daemon's write to this client blocks and
    // it stops reading, so our own writes block too (the writer thread is left stuck on purpose).
    let rss_before = daemon.rss_kib();
    let nonce = vec![b'x'; 4000];
    let writer = stuck.try_clone().unwrap();
    let sent = Arc::new(AtomicU64::new(0));
    let progress = Arc::clone(&sent);
    let flood = std::thread::spawn(move || {
        let mut writer = writer;
        for reqid in 2..20_000u64 {
            if writer.write_all(&ping(reqid, &nonce)).is_err() {
                break;
            }
            progress.store(reqid, Ordering::Relaxed);
        }
    });
    // Backed up = our writes stopped advancing while the writer is still blocked. Poll with a
    // deadline instead of sleeping a fixed time, so a slow machine only waits longer.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = 0;
    let mut still = 0;
    while still < 10 {
        assert!(Instant::now() < deadline, "the daemon was never backed up");
        assert!(
            !flood.is_finished(),
            "all pings were accepted: never backed up"
        );
        std::thread::sleep(Duration::from_millis(100));
        let now = sent.load(Ordering::Relaxed);
        still = if now > 0 && now == last { still + 1 } else { 0 };
        last = now;
    }
    // Backed-up writes must not turn into daemon memory: its queue to a client that never
    // reads is bounded, so the resident set stays near where it started.
    let grown = daemon.rss_kib().saturating_sub(rss_before);
    assert!(
        grown < RSS_GROWTH_CAP_KIB,
        "daemon grew {grown} KiB while one client never read (cap {RSS_GROWTH_CAP_KIB})"
    );

    assert_served(&daemon.socket, Duration::from_secs(5));
    assert!(daemon.alive());

    // Closing the stuck client frees its task; the daemon keeps serving.
    stuck.shutdown(std::net::Shutdown::Both).unwrap();
    flood.join().unwrap();
    assert_served(&daemon.socket, Duration::from_secs(5));
    assert!(daemon.alive());
}

/// Every process whose ancestry reaches `root`, from one `ps` snapshot (same on macOS and Linux).
fn descendants(root: u32) -> Vec<u32> {
    let out = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid="])
        .output()
        .unwrap();
    let table: Vec<(u32, u32)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
        })
        .collect();
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        found.extend(table.iter().filter(|(_, p)| *p == parent).map(|(c, _)| *c));
        next += 1;
    }
    found.remove(0);
    found
}

#[test]
fn daemon_stays_one_process_however_many_shells_connect() {
    // Process budget: N shells plus one daemon. The daemon spawns no resident helper of its own, idle or
    // serving, so the fleet's process count is the shells' own plus exactly one.
    let daemon = Daemon::start("resident");
    let root = daemon.child.id();
    assert!(descendants(root).is_empty(), "idle daemon has children");
    let shells: Vec<UnixStream> = (0..64)
        .map(|n| {
            let mut shell = UnixStream::connect(&daemon.socket).unwrap();
            shell.write_all(&hello()).unwrap();
            assert_eq!(read_op(&mut shell, Duration::from_secs(5)), "HELLO_ACK");
            shell
                .write_all(&ping(2, format!("shell-{n}").as_bytes()))
                .unwrap();
            assert_eq!(read_op(&mut shell, Duration::from_secs(5)), "PONG");
            shell
        })
        .collect();
    assert!(
        descendants(root).is_empty(),
        "serving {} shells grew the daemon's process tree: {:?}",
        shells.len(),
        descendants(root)
    );
    drop(shells);
    assert!(
        descendants(root).is_empty(),
        "children left after the shells closed"
    );
}
