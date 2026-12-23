//! A shell waits once per uncached directory, briefly, for the first git result: the reply
//! carries the branch when the job is quick and goes out without it when it is not.
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use flazsh::framing::{encode, Frame, Parser};

/// The daemon's `FIRST_GIT_WAIT`.
const WAIT: Duration = Duration::from_millis(30);

struct Daemon {
    child: Child,
    dir: PathBuf,
}
impl Daemon {
    fn start(name: &str) -> Self {
        // Short path: sun_path is limited to 104 bytes.
        let dir = std::env::temp_dir().join(format!("fz-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("FLAZSH_LOCK", dir.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", dir.join("history.db"))
            .env_remove("FLAZSH_SOCKET")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self { child, dir }
    }

    fn shell(&self, token: &str) -> Shell {
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let socket = self.dir.join(format!("flazsh-{uid}.sock"));
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match UnixStream::connect(&socket) {
                Ok(stream) => break stream,
                Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut shell = Shell {
            stream,
            parser: Parser::new(64 * 1024),
            token: token.into(),
            generation: 0,
        };
        let cwd = self.dir.as_os_str().as_bytes();
        shell.send(
            "HELLO",
            &[
                token.as_bytes(),
                b"0",
                b"0",
                b"0",
                b"1",
                b"prompt",
                b"1",
                cwd,
            ],
        );
        assert_eq!(shell.receive().op, "HELLO_ACK");
        shell
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Releases every git job blocked opening a FIFO, also when an assert fails, so none outlives the
/// test.
struct Release(PathBuf);
impl Drop for Release {
    fn drop(&mut self) {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&self.0);
    }
}

struct Shell {
    stream: UnixStream,
    parser: Parser,
    token: String,
    generation: u64,
}
impl Shell {
    fn send(&mut self, op: &str, fields: &[&[u8]]) {
        let mut wire = Vec::new();
        encode(&mut wire, self.generation + 1, op, fields);
        self.stream.write_all(&wire).unwrap();
    }

    fn receive(&mut self) -> Frame {
        let mut frames = Vec::new();
        let mut bytes = [0; 8192];
        while frames.is_empty() {
            let read = self.stream.read(&mut bytes).unwrap();
            assert!(read > 0, "daemon closed the connection");
            self.parser
                .feed(&bytes[..read], |frame| frames.push(frame))
                .unwrap();
        }
        frames.remove(0)
    }

    /// A prompt as the zsh module asks for it: whether it shows the branch, and how long it took.
    fn prompt(&mut self, repo: &Path) -> (bool, Duration) {
        self.generation += 1;
        let (token, generation) = (self.token.clone(), self.generation.to_string());
        let fields: [&[u8]; 12] = [
            token.as_bytes(),
            b"0",
            b"0",
            generation.as_bytes(),
            repo.as_os_str().as_bytes(),
            b"120",
            b"0",
            b"0",
            b"0",
            b"0",
            b"",
            b"sync",
        ];
        let start = Instant::now();
        self.send("PROMPT_CONTEXT", &fields);
        let reply = self.receive();
        let took = start.elapsed();
        assert_eq!(reply.op, "PROMPT_RESULT");
        let branch = reply
            .fields
            .iter()
            .any(|field| String::from_utf8_lossy(field).contains("cold-branch"));
        (branch, took)
    }

    /// What Enter sends.
    fn cancel(&mut self) {
        let (token, generation) = (self.token.clone(), self.generation.to_string());
        self.send(
            "PROMPT_CANCEL",
            &[token.as_bytes(), b"0", b"0", generation.as_bytes()],
        );
    }
}

fn repository(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    for args in [
        &["init", "-q", "-b", "cold-branch"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ],
    ] {
        let status = Command::new("git").current_dir(path).args(args).status();
        assert!(status.unwrap().success(), "git {args:?}");
    }
}

#[test]
fn first_prompt_in_an_unseen_repository_carries_its_branch() {
    let daemon = Daemon::start("cold");
    let mut shell = daemon.shell("cold-git");
    // A loaded machine can push one git job past the wait, so there are many unseen repositories
    // to try. A daemon that does not wait gives none of them their branch.
    let mut replies = Vec::new();
    for n in 0..20 {
        let repo = daemon.dir.join(format!("repo{n}"));
        repository(&repo);
        replies.push(shell.prompt(&repo));
        if replies.last().is_some_and(|(branch, _)| *branch) {
            return;
        }
    }
    panic!("no reply carried the branch: {replies:?}");
}

#[test]
fn slow_repository_holds_each_shell_once() {
    let daemon = Daemon::start("slow");
    let repo = daemon.dir.join("repo");
    repository(&repo);
    // A FIFO for an index: the git job blocks opening it until a writer shows up.
    let index = repo.join(".git/index");
    let _ = std::fs::remove_file(&index);
    let path = std::ffi::CString::new(index.as_os_str().as_bytes()).unwrap();
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let _release = Release(index);

    let mut shell = daemon.shell("slow-git");
    let (branch, held) = shell.prompt(&repo);
    // After Enter the same shell is not held again. The fastest of several tries, because a
    // loaded machine can delay any one reply.
    let next = (0..10)
        .map(|_| {
            shell.cancel();
            shell.prompt(&repo).1
        })
        .min()
        .unwrap();
    let (_, other) = daemon.shell("slow-git-2").prompt(&repo);

    assert!(!branch, "the git job was not slow");
    assert!(held >= WAIT, "first prompt was not held: {held:?}");
    assert!(next < WAIT, "held again after Enter: {next:?}");
    assert!(other >= WAIT, "another shell is held once too: {other:?}");
}
