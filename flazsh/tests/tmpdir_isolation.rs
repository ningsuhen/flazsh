//! Where the daemon socket and machine lock land. Both follow `$TMPDIR`, so a job with a
//! private TMPDIR — as CI runners give each job — gets its own lock and socket instead of
//! colliding with a daemon started under a fixed path. `$FLAZSH_SOCKET` overrides the socket
//! and `$FLAZSH_LOCK` the lock, so a trial daemon given both listens at the override and never
//! touches the default path.
mod support;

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

fn wait_for(path: &Path) {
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

#[test]
fn lock_and_socket_follow_a_private_tmpdir() {
    let tmp = std::env::temp_dir().join(format!("flazsh-tmpdir-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };

    let daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &tmp)
            .env_remove("FLAZSH_LOCK") // exercise the default lock path, not the override
            .env_remove("FLAZSH_HISTORY_DB")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn daemon"),
    );

    let lock = tmp.join(format!("flazsh-{uid}.lock"));
    let socket = tmp.join(format!("flazsh-{uid}.sock"));
    wait_for(&lock);
    wait_for(&socket);

    // Both sit in the private TMPDIR beside each other, not on a fixed machine path.
    assert!(lock.is_file(), "machine lock missing in TMPDIR");
    assert!(socket.exists(), "socket missing in TMPDIR");

    drop(daemon);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Override rule: a daemon given only `FLAZSH_SOCKET` and `FLAZSH_LOCK` listens at the override and
/// never touches the default socket path (or the default lock) in its `$TMPDIR`.
#[test]
fn socket_override_listens_there_and_never_touches_default() {
    // The default socket and lock would land in this private TMPDIR; the override keeps it empty.
    let home = std::env::temp_dir().join(format!("flazsh-ovh-{}", std::process::id()));
    let override_dir = std::env::temp_dir().join(format!("flazsh-ovs-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&override_dir).unwrap();
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let socket = override_dir.join("custom.sock");
    let lock = override_dir.join("custom.lock");

    let daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &home)
            .env("FLAZSH_SOCKET", &socket)
            .env("FLAZSH_LOCK", &lock)
            .env_remove("FLAZSH_HISTORY_DB")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn daemon"),
    );

    support::wait_for_listener(&socket, Duration::from_secs(10));
    assert!(socket.exists(), "override socket missing");
    assert!(
        !home.join(format!("flazsh-{uid}.sock")).exists(),
        "daemon touched the default socket path"
    );
    assert!(
        !home.join(format!("flazsh-{uid}.lock")).exists(),
        "daemon touched the default lock path"
    );

    drop(daemon);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&override_dir);
}
