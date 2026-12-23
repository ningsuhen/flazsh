//! One daemon per machine: a second daemon with another TMPDIR (so another socket path)
//! must refuse to start while the first holds the machine lock, and may start once it is gone.
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn daemon(tmp: &Path, lock: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_flazsh"))
        .env("TMPDIR", tmp)
        .env("FLAZSH_LOCK", lock)
        .env_remove("FLAZSH_HISTORY_DB")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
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
fn second_daemon_with_another_tmpdir_is_refused_with_holder_pid() {
    let root = std::env::temp_dir().join(format!("flazsh-singleton-{}", std::process::id()));
    let (a, b) = (root.join("a"), root.join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let lock = root.join("daemon.lock");

    let mut first = daemon(&a, &lock);
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    wait_for(&a.join(format!("flazsh-{uid}.sock")));

    let second = daemon(&b, &lock).wait_with_output().unwrap();
    assert!(!second.status.success());
    let err = String::from_utf8_lossy(&second.stderr);
    assert!(err.contains(&format!("pid {}", first.id())), "{err}");
    assert!(err.contains("alive"), "{err}");

    first.kill().unwrap();
    first.wait().unwrap();
    let mut third = daemon(&b, &lock);
    wait_for(&b.join(format!("flazsh-{uid}.sock")));
    third.kill().unwrap();
    third.wait().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}
