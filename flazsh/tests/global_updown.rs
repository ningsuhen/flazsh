//! Daemon-wide Up/Down. RECENT against the real daemon on a temp socket and a seeded temp
//! history DB, and the Up/Down keys in a PTY zsh behind FLAZSH_GLOBAL_UPDOWN. Never the live
//! socket or database.
mod support;

use flazsh::framing::{encode, Frame, Parser};
use flazsh::transport::MAX_FRAME;
use flazsh_history::{Event, EventKind, History};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const TOKEN: &[u8] = b"updown-token";

struct Shell {
    child: Child,
    master: Option<File>,
    output: Vec<u8>,
}
impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.child.kill();
        drop(self.master.take());
        let _ = self.child.wait();
    }
}
impl Shell {
    fn start(directory: &Path, socket: &Path) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: master and slave are valid out-pointers to c_ints; the termios pointer may be null and the winsize pointer is null or live.
        assert_eq!(
            // SAFETY: master and slave are valid out-pointers to c_ints; the termios pointer may be null and the winsize pointer is null or live.
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &raw mut size,
                )
            },
            0
        );
        for fd in [master, slave] {
            // SAFETY: fd is an open descriptor owned by this test; F_SETFD takes an integer flag, no pointer.
            assert_eq!(
                // SAFETY: fd is an open descriptor owned by this test; F_SETFD takes an integer flag, no pointer.
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        // SAFETY: the fd was just returned by openpty and has no other owner, so File takes sole ownership.
        let slave = unsafe { File::from_raw_fd(slave) };
        let mut command = Command::new("/bin/zsh");
        command
            .args(["-d", "-f", "-i"])
            .current_dir(directory)
            .env("TERM", "xterm-256color")
            .env("FLAZSH_SOCKET", socket)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        // SAFETY: the pre_exec closure calls only async-signal-safe functions (setsid, ioctl) and allocates nothing.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // SAFETY: the fd was just returned by openpty and has no other owner, so File takes sole ownership.
        Self {
            child: command.spawn().unwrap(),
            // SAFETY: the fd was just returned by openpty and has no other owner, so File takes sole ownership.
            master: Some(unsafe { File::from_raw_fd(master) }),
            output: Vec::new(),
        }
    }
    fn send(&mut self, bytes: &[u8]) {
        self.master.as_mut().unwrap().write_all(bytes).unwrap();
    }
    fn read(&mut self) {
        let fd = self.master.as_ref().unwrap().as_raw_fd();
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the pointer is to one live, initialised pollfd and nfds is 1.
        if unsafe { libc::poll(&mut poll, 1, 10) } > 0 {
            let mut buffer = [0u8; 8192];
            if let Ok(count) = self.master.as_mut().unwrap().read(&mut buffer) {
                self.output.extend_from_slice(&buffer[..count]);
            }
        }
    }
    fn wait(&mut self, text: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            self.read();
            if self.output.windows(text.len()).any(|part| part == text) {
                return;
            }
        }
        panic!(
            "terminal marker missing: {}",
            String::from_utf8_lossy(&self.output)
        );
    }
}
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

/// (session, command, minutes ago): two panes interleaved; a command run twice keeps its newest run.
const SEED: &[(&str, &str, i64)] = &[
    ("pane-a", "git status", 50),
    ("pane-b", "git log --oneline", 40),
    ("pane-a", "git switch main", 30),
    ("pane-b", "ls -la", 20),
    ("pane-b", "git status", 10),
    ("pane-a", "git stash", 5),
];

fn seed(database: &Path) {
    let mut history = History::open(database).unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mut sequence = std::collections::HashMap::<&str, u64>::new();
    let mut events = Vec::new();
    for (session, command, minutes) in SEED {
        let started = now_ms - minutes * 60_000;
        let next = sequence.entry(session).or_insert(0);
        *next += 1;
        events.push(Event {
            session: (*session).into(),
            sequence: *next,
            kind: EventKind::Begin {
                command: command.as_bytes().to_vec(),
                host: b"host".to_vec(),
                directory: b"/project".to_vec(),
                started,
            },
        });
        *next += 1;
        events.push(Event {
            session: (*session).into(),
            sequence: *next,
            kind: EventKind::End {
                begin_sequence: *next - 1,
                exit_status: 0,
                finished: started + 1,
            },
        });
    }
    history.commit(&events).unwrap();
}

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
    fn start(tag: &str) -> Self {
        // Short path: sun_path is limited to 104 bytes.
        let dir = std::env::temp_dir().join(format!("fz-ud-{}-{tag}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let database = dir.join("history.db");
        seed(&database);
        // SAFETY: getuid has no preconditions and cannot fail.
        let socket = dir.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
        let child = Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &dir)
            .env("FLAZSH_LOCK", dir.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &database)
            .env("FLAZSH_HISTORY_MODE", "read-only")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self { child, dir, socket };
        support::wait_for_listener(&daemon.socket, Duration::from_secs(10));
        daemon
    }
}

struct Client {
    stream: UnixStream,
    parser: Parser,
    next: u64,
}
impl Client {
    fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = Self {
            stream,
            parser: Parser::new(MAX_FRAME),
            next: 1,
        };
        assert_eq!(
            client
                .call("HELLO", &[b"1", b"prompt", b"1", b"/fixture"])
                .op,
            "HELLO_ACK"
        );
        client
    }

    fn call(&mut self, op: &str, fields: &[&[u8]]) -> Frame {
        let mut all: Vec<&[u8]> = vec![TOKEN, b"0", b"0", b"0"];
        all.extend_from_slice(fields);
        let mut out = Vec::new();
        encode(&mut out, self.next, op, &all);
        self.next += 1;
        self.stream.write_all(&out).unwrap();
        let mut frames = Vec::new();
        let mut bytes = [0; 16384];
        while frames.is_empty() {
            let n = self.stream.read(&mut bytes).expect("no reply in time");
            assert!(n > 0, "daemon closed the connection");
            self.parser
                .feed(&bytes[..n], |frame| frames.push(frame))
                .unwrap();
        }
        frames.swap_remove(0)
    }

    fn recent(&mut self, prefix: &str, limit: &str) -> Vec<String> {
        let reply = self.call("RECENT", &[prefix.as_bytes(), limit.as_bytes()]);
        assert_eq!(reply.op, "COMPLETION_RESULT", "{reply:?}");
        let count: usize = reply.field_str(4).unwrap().parse().unwrap();
        assert_eq!(reply.fields.len(), 5 + count);
        reply.fields[5..]
            .iter()
            .map(|field| String::from_utf8(field.clone()).unwrap())
            .collect()
    }
}

/// The index builds in the background after the daemon starts: wait for the first answer.
fn ready(client: &mut Client) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while client.recent("git", "5").is_empty() {
        assert!(Instant::now() < deadline, "history never became ready");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn recent_is_newest_first_across_sessions_and_prefix_filtered() {
    let daemon = Daemon::start("proto");
    let mut client = Client::connect(&daemon.socket);
    ready(&mut client);
    assert_eq!(
        client.recent("git", "32"),
        [
            "git stash",
            "git status",
            "git switch main",
            "git log --oneline"
        ],
        "two panes' commands interleave by when they last ran"
    );
    assert_eq!(client.recent("git", "2"), ["git stash", "git status"]);
    assert_eq!(client.recent("git s", "32").len(), 3);
    assert_eq!(
        client.recent("", "1"),
        ["git stash"],
        "empty prefix: newest of all"
    );
    assert_eq!(client.recent("", "32").len(), 5, "five distinct commands");
    assert!(
        client.recent("git status", "32").is_empty(),
        "equal is not longer"
    );
    assert!(client.recent("nope", "32").is_empty());
    let bad = client.call("RECENT", &[b"git"]);
    assert_ne!(bad.op, "COMPLETION_RESULT", "wrong field count is rejected");
}

fn flazsh_ctl(root: &Path) -> PathBuf {
    let ctl = root.join("target/debug/flazsh-ctl");
    assert!(ctl.exists(), "build flazsh-ctl and flazsh-module first");
    ctl
}

#[test]
#[ignore = "requires built native module, flazsh-ctl and daemon; isolated read-only DB and PTY"]
fn up_down_walk_global_history_by_prefix_and_restore_the_typed_line() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned();
    let daemon = Daemon::start("pty");
    ready(&mut Client::connect(&daemon.socket));
    let directory = daemon.dir.clone();
    let seen = directory.join("seen");
    let init = directory.join("updown-init.zsh");
    fs::write(&init, format!(
        "SAVEHIST=0; HISTFILE={}; bindkey -e\nFLAZSH_CTL={}\nFLAZSH_GLOBAL_UPDOWN=${{UPDOWN:-0}}\nsource {} || exit 80\n_dump() {{ print -r -- \"BUF[$BUFFER]\" >> {}; }}\nzle -N _dump; bindkey '^X^D' _dump\nPROMPT='UPDOWN> '; RPROMPT=\nprint -r -- UPDOWN_READY\n",
        quote(&directory.join("shell-history")), quote(&flazsh_ctl(&root)),
        quote(&root.join("flazsh-module/init.zsh")), quote(&seen))).unwrap();

    let mut shell = Shell::start(&directory, &daemon.socket);
    shell.send(format!("UPDOWN=1 source {}\n", quote(&init)).as_bytes());
    shell.wait(b"\r\nUPDOWN_READY\r\n");
    shell.wait(b"UPDOWN> ");
    let dump = |shell: &mut Shell, count: usize| {
        shell.send(b"\x18\x04");
        let deadline = Instant::now() + Duration::from_secs(3);
        while fs::read_to_string(&seen).map_or(0, |text| text.lines().count()) < count {
            assert!(Instant::now() < deadline, "buffer dump never arrived");
            shell.read();
        }
        fs::read_to_string(&seen)
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .to_string()
    };
    // Typed "git", then Up twice: newest across both panes first, then the next older.
    shell.send(b"git\x1b[A");
    assert_eq!(dump(&mut shell, 1), "BUF[git stash]");
    shell.send(b"\x1b[A");
    assert_eq!(dump(&mut shell, 2), "BUF[git status]");
    shell.send(b"\x1bOA\x1b[A");
    assert_eq!(dump(&mut shell, 3), "BUF[git log --oneline]");
    shell.send(b"\x1b[A");
    assert_eq!(
        dump(&mut shell, 4),
        "BUF[git log --oneline]",
        "oldest match: stays"
    );
    // Down walks back and ends on the typed text.
    shell.send(b"\x1b[B\x1b[B\x1b[B");
    assert_eq!(dump(&mut shell, 5), "BUF[git stash]");
    shell.send(b"\x1b[B");
    assert_eq!(dump(&mut shell, 6), "BUF[git]");
    // Editing starts a fresh walk from the new text.
    shell.send(b" sw\x1b[A");
    assert_eq!(dump(&mut shell, 7), "BUF[git switch main]");
    // Empty line: Up is the newest command of any pane.
    shell.send(b"\x15\x1b[A");
    assert_eq!(dump(&mut shell, 8), "BUF[git stash]");
    drop(shell);

    // Without the flag Up is zsh's own (it recalls this shell's own last line).
    let mut shell = Shell::start(&directory, &daemon.socket);
    shell.send(format!("UPDOWN=0 source {}\n", quote(&init)).as_bytes());
    shell.wait(b"\r\nUPDOWN_READY\r\n");
    shell.wait(b"UPDOWN> ");
    shell.send(b"git\x1b[A");
    assert_ne!(
        dump(&mut shell, 9),
        "BUF[git stash]",
        "zsh's own Up, not the global walk"
    );
}

#[test]
fn widgets_are_inert_without_the_flag() {
    let adapter = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("flazsh-module/updown.zsh");
    let output = Command::new("/bin/zsh")
        .args(["-d", "-f", "-c"])
        .arg(format!(
            "FLAZSH_CTL=/bin/true; source {}; print -r -- ${{+functions[flazsh-global-up]}}",
            quote(&adapter)
        ))
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"0\n");
}
