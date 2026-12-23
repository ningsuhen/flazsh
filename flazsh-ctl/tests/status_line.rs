//! `flazsh-ctl status-line` must read the daemon's cached state over the socket
//! and fork no helpers. The measurement: while the command is alive (the mock
//! daemon delays its STATUS reply so the process lingers), its process tree has
//! no children — a status bar using it adds no resident `git`/shell processes.

use flazsh::framing::{encode, Parser};
use std::{
    io::{Read, Write},
    os::unix::net::UnixListener,
    path::PathBuf,
    process::{Command, Output},
    thread,
    time::Duration,
};

fn temp_dir() -> PathBuf {
    std::env::temp_dir().join(format!("flazsh-ctl-status-line-{}", std::process::id()))
}

/// A mock daemon: HELLO_ACK at once, then a delayed STATUS_RESULT so the client
/// lingers long enough for the test to sample its process tree.
fn mock_daemon(listener: UnixListener) {
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut parser = Parser::new(64 * 1024);
    let mut buf = [0u8; 8192];
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        let mut frames = Vec::new();
        parser.feed(&buf[..n], |frame| frames.push(frame)).unwrap();
        for frame in frames {
            let mut out = Vec::new();
            match frame.op.as_str() {
                "HELLO" => {
                    let fields: Vec<&[u8]> = frame.fields[..4]
                        .iter()
                        .map(Vec::as_slice)
                        .chain(["1".as_bytes(), "transport".as_bytes(), "0".as_bytes()])
                        .collect();
                    encode(&mut out, frame.reqid, "HELLO_ACK", &fields);
                }
                "STATUS" => {
                    thread::sleep(Duration::from_millis(400));
                    let fields: Vec<Vec<u8>> = frame.fields[..4]
                        .iter()
                        .cloned()
                        .chain([
                            b"/data/user/proj".to_vec(),
                            b"main".to_vec(),
                            b"1".to_vec(),
                            b"2".to_vec(),
                            b"0".to_vec(),
                            b"1".to_vec(),
                            b"0".to_vec(),
                            b"0".to_vec(),
                            b"0".to_vec(),
                            b"/data/user/proj".to_vec(),
                            b"rust".to_vec(),
                            b"2".to_vec(),
                            b"0".to_vec(),
                        ])
                        .collect();
                    let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
                    encode(&mut out, frame.reqid, "STATUS_RESULT", &refs);
                }
                _ => continue,
            }
            stream.write_all(&out).unwrap();
            stream.flush().unwrap();
        }
    }
}

/// Count the direct children of `pid` (`pgrep -P`); 0 means it forked no helpers.
fn child_count(pid: u32) -> usize {
    let output = Command::new("pgrep")
        .args(["-P", &pid.to_string()])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

#[test]
fn status_line_reads_the_socket_and_forks_no_helpers() {
    let directory = temp_dir();
    std::fs::create_dir_all(&directory).unwrap();
    let socket = directory.join("mock.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap();
    let daemon = thread::spawn(|| mock_daemon(listener));

    let binary = env!("CARGO_BIN_EXE_flazsh-ctl");
    let child = Command::new(binary)
        .args(["status-line", "/data/user/proj"])
        .env("FLAZSH_SOCKET", &socket)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();

    // Let the command connect and send STATUS; the mock holds the reply, so the
    // process is alive here. Sample its tree: it must have forked no helpers.
    thread::sleep(Duration::from_millis(150));
    assert_eq!(child_count(pid), 0, "status-line forked a helper");

    let Output {
        status,
        stdout,
        stderr,
    } = child.wait_with_output().unwrap();
    assert!(status.success(), "status-line failed: {stderr:?}");
    assert_eq!(
        String::from_utf8_lossy(&stdout).trim(),
        "proj main +1 ~2 ↑1↓0 J:2"
    );

    daemon.join().unwrap();
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_dir_all(&directory);
}
