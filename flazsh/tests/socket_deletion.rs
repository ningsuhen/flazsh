//! A daemon whose socket file is removed detects it and rebinds.
//!
//! When the socket file is deleted (by cleanup, user error, or a race), the daemon
//! keeps listening but new shells cannot reach it. The daemon checks periodically
//! (every 30 seconds), logs a warning, and rebinds when it owns the socket (not
//! under socket activation).
mod support;

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Kills the daemon when dropped, even if a check panics, so no test daemon lingers.
struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait until the socket file reappears (the daemon rebinds).
fn wait_for_socket_reappear(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// When the socket file is deleted, the daemon detects it and rebinds.
///
/// The daemon checks every 30 seconds. If the socket file is gone and the daemon
/// owns the socket (not under socket activation), it rebinds and logs the event.
#[test]
#[ignore = "takes 35 seconds; run with --ignored"]
fn daemon_rebinds_after_socket_deletion() {
    let tmp = std::env::temp_dir().join(format!("flazsh-w114-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let socket = tmp.join("test.sock");
    let lock = tmp.join("test.lock");

    // Spawn the daemon with a private socket and lock.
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

    // Wait for the socket file to appear first.
    wait_for_file(&socket);
    assert!(
        socket.exists(),
        "socket file should exist after daemon starts"
    );

    // Then wait for something to be listening.
    // If this fails, try to read the daemon's stderr to see what went wrong.
    let deadline = Instant::now() + Duration::from_secs(30);
    while UnixStream::connect(&socket).is_err() {
        if Instant::now() >= deadline {
            // Try to read any stderr output from the daemon.
            if let Some(mut stderr) = daemon.0.stderr.take() {
                let mut buffer = String::new();
                let _ = stderr.read_to_string(&mut buffer);
                eprintln!("Daemon stderr:\n{buffer}");
            }
            panic!("{} never started listening", socket.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // Delete the socket file (simulating cleanup or user error).
    std::fs::remove_file(&socket).unwrap();
    assert!(!socket.exists(), "socket file should be deleted");

    // The daemon should detect this within 30 seconds and rebind.
    // Wait up to 35 seconds for the socket to reappear.
    let reappeared = wait_for_socket_reappear(&socket, Duration::from_secs(35));
    assert!(
        reappeared,
        "daemon should rebind within 35 seconds after socket deletion"
    );

    // The daemon should still be listening at the new socket.
    support::wait_for_listener(&socket, Duration::from_secs(10));

    drop(daemon);
    let _ = std::fs::remove_dir_all(&tmp);
}
