//! The STATUS op against the real daemon on a temp socket. Never the live socket.
mod support;

use flazsh::framing::{encode, Frame, Parser};
use flazsh::transport::MAX_FRAME;
use std::{
    fs,
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

struct Daemon {
    child: Child,
    dir: PathBuf,
    socket: PathBuf,
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}
impl Daemon {
    fn start(tag: &str, status: bool) -> Self {
        // Short path: sun_path is limited to 104 bytes.
        let dir = std::env::temp_dir().join(format!("fz-st-{}-{tag}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // SAFETY: getuid has no preconditions and cannot fail.
        let socket = dir.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
        let mut command = Command::new(env!("CARGO_BIN_EXE_flazsh"));
        command
            .env("TMPDIR", &dir)
            .env("FLAZSH_LOCK", dir.join("daemon.lock"))
            .env_remove("FLAZSH_HISTORY_DB")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if status {
            command.env("FLAZSH_STATUS", "on");
        } else {
            command.env_remove("FLAZSH_STATUS");
        }
        let daemon = Self {
            child: command.spawn().unwrap(),
            dir,
            socket,
        };
        support::wait_for_listener(&daemon.socket, Duration::from_secs(10));
        daemon
    }
}

struct Client {
    stream: UnixStream,
    parser: Parser,
    token: Vec<u8>,
    next: u64,
}
impl Client {
    /// One session: HELLO as the shell with `pid`, token `token`.
    fn connect(socket: &Path, token: &str, pid: u32) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = Self {
            stream,
            parser: Parser::new(MAX_FRAME),
            token: token.as_bytes().to_vec(),
            next: 1,
        };
        let pid = pid.to_string();
        let ack = client.call("HELLO", &[b"1", b"prompt", pid.as_bytes(), b"/project"]);
        assert_eq!(ack.op, "HELLO_ACK", "{ack:?}");
        client
    }

    fn call(&mut self, op: &str, fields: &[&[u8]]) -> Frame {
        let mut all: Vec<&[u8]> = vec![&self.token, b"0", b"0", b"0"];
        all.extend_from_slice(fields);
        let mut out = Vec::new();
        encode(&mut out, self.next, op, &all);
        self.next += 1;
        self.stream.write_all(&out).unwrap();
        self.read_until(|frame| frame.op != "PROMPT_RESULT" && frame.op != "PROMPT_UPDATE")
    }

    fn read_until(&mut self, accept: impl Fn(&Frame) -> bool) -> Frame {
        let mut bytes = [0; 16384];
        loop {
            let n = self.stream.read(&mut bytes).expect("no reply in time");
            assert!(n > 0, "daemon closed the connection");
            let mut frames = Vec::new();
            self.parser
                .feed(&bytes[..n], |frame| frames.push(frame))
                .unwrap();
            if let Some(frame) = frames.into_iter().find(|frame| accept(frame)) {
                return frame;
            }
        }
    }
}

#[test]
fn status_is_refused_while_the_flag_is_off() {
    let daemon = Daemon::start("off", false);
    let mut client = Client::connect(&daemon.socket, "ctl", 7);
    let reply = client.call("STATUS", &[b"/project"]);
    assert_eq!(reply.op, "ERROR");
    assert!(
        reply.field_str(0).unwrap().contains("disabled"),
        "{reply:?}"
    );
}

#[test]
fn status_reports_a_pane_shells_jobs_and_exit_from_a_separate_connection() {
    let daemon = Daemon::start("on", true);
    // The pane's shell: its precmd reports exit 3 and 70000 jobs (above u16).
    let mut shell = Client::connect(&daemon.socket, "shell-a", 4242);
    let _ = shell.call(
        "PROMPT_CONTEXT",
        &[b"/project", b"80", b"3", b"0", b"70000", b"0"],
    );
    // The status bar connects as its own session and asks about that shell.
    let mut ctl = Client::connect(&daemon.socket, "ctl", 99);

    let reply = ctl.call("STATUS", &[b"/project", b"4242"]);
    assert_eq!(reply.op, "STATUS_RESULT", "{reply:?}");
    assert_eq!(reply.field_str(4), Some("/project"));
    assert_eq!(reply.field_str(5), Some(""), "no git: nothing cached");
    assert_eq!(reply.field_str(12), Some("1"), "stale when cold");
    assert_eq!(
        reply.field_str(15),
        Some("70000"),
        "jobs of the pane's shell"
    );
    assert_eq!(reply.field_str(16), Some("3"), "exit of the pane's shell");

    // No pid, or an unknown one, reads this connection: no jobs, no exit.
    for fields in [vec![&b"/project"[..]], vec![&b"/project"[..], b"31337"]] {
        let reply = ctl.call("STATUS", &fields);
        assert_eq!(reply.op, "STATUS_RESULT", "{reply:?}");
        assert_eq!(reply.field_str(15), Some("0"));
        assert_eq!(reply.field_str(16), Some(""));
    }

    // An empty cwd means the target shell's own cwd; a relative one is refused.
    let reply = ctl.call("STATUS", &[b"", b"4242"]);
    assert_eq!(reply.field_str(4), Some("/project"));
    assert_eq!(ctl.call("STATUS", &[b"relative"]).op, "ERROR");
}
