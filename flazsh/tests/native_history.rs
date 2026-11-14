//! Opt-in native history validation against private RW fixtures and controlling PTYs.
use flazsh::framing::{encode, Parser};
use flazsh_history::{Event, EventKind, GapReason, History, RecordingGap};
use flazsh_service::{Mode, Occurrence, Request, Response, Service};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{net::UnixListener, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

struct Fixture {
    root: PathBuf,
    directory: PathBuf,
    database: PathBuf,
    socket: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_owned();
        // Unix socket paths are capped at 104 bytes on macOS; deep worktrees
        // fall back to a short scratch dir under $HOME/.tmp.
        let mut base = root.join(".tmp");
        let longest = base
            .join("native-history-4294967295-99")
            .join("flazsh-4294967295.sock");
        if longest.as_os_str().len() > 100 {
            base = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".tmp");
        }
        let directory = base.join(format!(
            "native-history-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&directory).unwrap();
        let database = directory.join("fixture.db");
        drop(History::open(&database).unwrap());
        let socket = directory.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
        Self {
            root,
            directory,
            database,
            socket,
        }
    }
    fn daemon(&self) -> Daemon {
        self.daemon_mode("read-write")
    }
    fn daemon_mode(&self, mode: &str) -> Daemon {
        let child = Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &self.directory)
            .env("FLAZSH_LOCK", self.directory.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &self.database)
            .env("FLAZSH_HISTORY_MODE", mode)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        eventually("daemon socket ready", || self.socket.exists());
        Daemon(child)
    }
    fn reader(&self) -> Service {
        let (service, ready) = Service::start(self.database.clone(), Mode::ReadOnly).unwrap();
        ready.blocking_recv().unwrap().unwrap();
        service
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }
}
struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}
fn eventually(label: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "native history deadline: {label}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
fn occurrences(service: &Service, command: &[u8]) -> Vec<Occurrence> {
    let Response::Detail(rows) = service
        .try_request(Request::Occurrences {
            command: command.to_vec(),
            offset: 0,
            limit: 20,
        })
        .unwrap()
        .blocking_recv()
        .unwrap()
        .unwrap()
    else {
        panic!("unexpected detail result")
    };
    rows
}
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
    fn start(fixture: &Fixture) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(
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
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        let slave = unsafe { File::from_raw_fd(slave) };
        let mut command = Command::new("/bin/zsh");
        command
            .args(["-d", "-f", "-i"])
            .current_dir(&fixture.directory)
            .env("TERM", "xterm-256color")
            .env("FLAZSH_SOCKET", &fixture.socket)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut shell = Self {
            child: command.spawn().unwrap(),
            master: Some(unsafe { File::from_raw_fd(master) }),
            output: Vec::new(),
        };
        let init = fixture.directory.join("init.zsh");
        fs::write(&init,format!(r#"
unset HISTFILE
SAVEHIST=0
HISTSIZE=128
bindkey -e
PROMPT='HISTORY> ';RPROMPT=
module_path=({} $module_path)
zmodload flazsh || exit 80
FLAZSH_HISTORY_ENABLED=1
source {}
print -rn -- "$_FLAZSH_SESSION" > {}
_history_snapshot() {{ print -r -- "${{_FLAZSH_HISTORY_PENDING:-0}} ${{_FLAZSH_HISTORY_BYTES:-0}} ${{_FLAZSH_HISTORY_DURABLE:-0}} ${{_FLAZSH_HISTORY_SEQUENCE:-0}} ${{_FLAZSH_HISTORY_GAP_START:-0}} ${{_FLAZSH_HISTORY_GAP_END:-0}}" >| {}; print -r -- "${{_FLAZSH_LAST_OP:-none}} ${{_FLAZSH_HISTORY_ERROR:-none}}" >| diagnostics; print -r -- "${{_FLAZSH_HISTORY_LOST_EVENTS:-0}} ${{_FLAZSH_HISTORY_LOST_RECORDED:-0}} ${{_FLAZSH_HISTORY_LAST_GAP_START:-0}} ${{_FLAZSH_HISTORY_LAST_GAP_END:-0}} ${{_FLAZSH_HISTORY_GAP_INFLIGHT_START:-0}} ${{_FLAZSH_HISTORY_GAP_INFLIGHT_END:-0}}" >| loss; }}
_history_large() {{ flazsh history-begin "$(<{})"; flazsh history-exec; flazsh history-end 7; }}
_history_lost_ack() {{ flazsh history-begin 'lost-ack fixture'; flazsh history-exec; flazsh history-end 9; flazsh reconnect; }}
_history_fill() {{ for i in {{1..200}}; do flazsh history-begin "offline-$i"; flazsh history-exec; flazsh history-end 0; done; }}
_history_gap_more() {{ flazsh history-begin 'missed while audit in flight'; }}
_history_recovered() {{ flazsh history-begin 'recording recovered'; flazsh history-exec; flazsh history-end 0; }}
_history_filters() {{
  local command
  setopt localoptions histignorespace
  for command in '' 'ls' 'cd' 'top' 'htop' 'histdb search' ' private fixture'; do
    _flazsh_history_addhistory "$command"$'\n'
  done
  local -a _HISTDB_RS_BORING=('^fixture-private' '^ ')
  _flazsh_history_addhistory $'fixture-private custom\n'
  _flazsh_history_addhistory $'fixture-visible\n'
  flazsh history-exec; flazsh history-end 0
}}
zle -N _history_snapshot; zle -N _history_large; zle -N _history_lost_ack;zle -N _history_fill
zle -N _history_filters;bindkey '^X^P' _history_filters
zle -N _history_gap_more;bindkey '^X^G' _history_gap_more
zle -N _history_recovered;bindkey '^X^N' _history_recovered
bindkey '^X^B' _history_snapshot;bindkey '^X^L' _history_large;bindkey '^X^R' _history_lost_ack;bindkey '^X^F' _history_fill
print -r -- NATIVE_HISTORY_READY
"#,quote(&fixture.root.join("flazsh-module")),quote(&fixture.root.join("flazsh-module/history-events.zsh")),quote(&fixture.directory.join("token")),quote(&fixture.directory.join("snapshot")),quote(&fixture.directory.join("large")))).unwrap();
        shell.send(format!("source {}\r", quote(&init)).as_bytes());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !shell
            .output
            .windows(22)
            .any(|s| s == b"\r\nNATIVE_HISTORY_READY")
        {
            shell.read();
            assert!(
                Instant::now() < deadline,
                "shell init failed: {}",
                String::from_utf8_lossy(&shell.output)
            );
        }
        shell
    }
    fn send(&mut self, bytes: &[u8]) {
        self.master.as_mut().unwrap().write_all(bytes).unwrap();
    }
    fn read(&mut self) {
        let mut poll = libc::pollfd {
            fd: self.master.as_ref().unwrap().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut poll, 1, 10) } > 0 {
            let mut bytes = [0u8; 8192];
            if let Ok(count) = self.master.as_mut().unwrap().read(&mut bytes) {
                self.output.extend_from_slice(&bytes[..count]);
            }
        }
    }
    fn snapshot(&mut self, fixture: &Fixture) -> Vec<u64> {
        let path = fixture.directory.join("snapshot");
        let _ = fs::remove_file(&path);
        self.send(&[24, 2]);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.read();
            if let Ok(text) = fs::read_to_string(&path) {
                let values: Vec<_> = text
                    .split_whitespace()
                    .map(|value| value.parse::<u64>().unwrap())
                    .collect();
                if values.len() == 6 {
                    return values;
                }
            }
            assert!(
                Instant::now() < deadline,
                "snapshot missing: {}",
                String::from_utf8_lossy(&self.output)
            );
        }
    }
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_history_preserves_default_and_custom_privacy_filters() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let reader = fixture.reader();
    let mut shell = Shell::start(&fixture);
    shell.send(&[24, 16]);
    eventually("filtered history delivery", || {
        shell.read();
        occurrences(&reader, b"fixture-visible")
            .first()
            .is_some_and(|row| row.exit_status == Some(0))
    });
    for command in [
        b"".as_slice(),
        b"ls",
        b"cd",
        b"top",
        b"htop",
        b"histdb search",
        b" private fixture",
        b"fixture-private custom",
    ] {
        assert!(
            occurrences(&reader, command).is_empty(),
            "private/filtered command recorded"
        );
    }
    assert_eq!(
        occurrences(&reader, b"fixture-visible")[0].exit_status,
        Some(0)
    );
}

#[test]
#[ignore = "requires built native zsh module"]
fn exact_multiline_outcome_large_chunks_and_resume_without_duplicate() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon();
    let reader = fixture.reader();
    let large = format!("printf '\u{03c0}\t{}\nlarge-end'", "x".repeat(32768));
    fs::write(fixture.directory.join("large"), &large).unwrap();
    let mut shell = Shell::start(&fixture);
    let command = "printf 'native-line-one\nnative-line-two'; false";
    shell.send(format!("{command}\r").as_bytes());
    eventually("multiline durable outcome", || {
        shell.read();
        let rows = occurrences(&reader, command.as_bytes());
        rows.first().is_some_and(|row| row.exit_status == Some(1))
    });
    shell.send(&[24, 12]);
    eventually("large chunk durable outcome", || {
        occurrences(&reader, large.as_bytes())
            .first()
            .is_some_and(|row| row.exit_status == Some(7))
    });
    eventually("first four events durable", || {
        shell.snapshot(&fixture)[2] == 4
    });
    let token = fs::read_to_string(fixture.directory.join("token")).unwrap();
    shell.send(&[24, 18]);
    eventually("lost-ack BEGIN committed", || {
        occurrences(&reader, b"lost-ack fixture").len() == 1
    });
    let retained = shell.snapshot(&fixture);
    assert_eq!(retained[0], 2, "unacknowledged events must remain retained");
    assert_eq!(retained[2], 4);
    drop(daemon);
    let _restarted = fixture.daemon();
    eventually("restarted END committed", || {
        occurrences(&reader, b"lost-ack fixture")
            .first()
            .is_some_and(|row| row.exit_status == Some(9))
    });
    eventually("retained queue drained", || {
        shell.snapshot(&fixture)[0] == 0
    });
    assert_eq!(occurrences(&reader, b"lost-ack fixture").len(), 1);
    assert_eq!(
        History::open_readonly(&fixture.database)
            .unwrap()
            .watermark(&token)
            .unwrap(),
        6
    );
    assert_eq!(shell.snapshot(&fixture)[2], 6);
    assert_eq!(
        occurrences(&reader, command.as_bytes())[0].command,
        command.as_bytes()
    );
    assert_eq!(
        occurrences(&reader, large.as_bytes())[0].command,
        large.as_bytes()
    );
}

#[test]
#[ignore = "requires built native zsh module"]
fn offline_backpressure_is_bounded_and_exposes_gap_without_ack() {
    let fixture = Fixture::new();
    fs::write(fixture.directory.join("large"), "x".repeat(70000)).unwrap();
    let mut shell = Shell::start(&fixture);
    let start = Instant::now();
    shell.send(&[24, 6]);
    eventually("offline overflow exposed", || {
        shell.snapshot(&fixture)[4] > 0
    });
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "offline admission must not wait for IPC"
    );
    let state = shell.snapshot(&fixture);
    assert_eq!(state[0], 128);
    assert!(state[1] <= 65536);
    assert_eq!(state[2], 0);
    assert_eq!(state[4], 129);
    assert!(state[5] >= 200);
    let second = Fixture::new();
    fs::write(second.directory.join("large"), "x".repeat(70000)).unwrap();
    let mut oversized = Shell::start(&second);
    oversized.send(&[24, 12]);
    let state = oversized.snapshot(&second);
    assert_eq!(state[0], 0);
    assert_eq!(state[1], 0);
    assert_eq!(state[2], 0);
    assert_eq!(state[4], 1);
    assert_eq!(state[5], 1);
}

fn loss_state(fixture: &Fixture) -> Vec<u64> {
    fs::read_to_string(fixture.directory.join("loss"))
        .unwrap()
        .split_whitespace()
        .map(|value| value.parse().unwrap())
        .collect()
}

#[test]
#[ignore = "requires built native zsh module"]
fn offline_overflow_audits_loss_then_future_commands_record_normally() {
    let fixture = Fixture::new();
    let mut shell = Shell::start(&fixture);
    shell.send(&[24, 6]);
    eventually("offline overflow", || shell.snapshot(&fixture)[4] > 0);
    let before = shell.snapshot(&fixture);
    let token = fs::read_to_string(fixture.directory.join("token")).unwrap();
    let readonly = fixture.daemon_mode("read-only");
    eventually("read-only peer preserves unresolved loss", || {
        shell.snapshot(&fixture);
        fs::read_to_string(fixture.directory.join("diagnostics"))
            .is_ok_and(|text| text.contains("read-only"))
    });
    let unchanged = shell.snapshot(&fixture);
    assert_eq!(
        unchanged, before,
        "read-only peer must not acknowledge records or loss"
    );
    drop(readonly);
    let _daemon = fixture.daemon();
    eventually("prefix drains and loss is audited", || {
        let state = shell.snapshot(&fixture);
        state[0] == 0 && state[4] == 0 && state[2] == before[3]
    });
    let lost = before[5] - before[4] + 1;
    assert_eq!(
        &loss_state(&fixture)[..4],
        &[lost, lost, before[4], before[5]]
    );
    let mut database = History::open(&fixture.database).unwrap();
    assert_eq!(
        database
            .record_gap(&RecordingGap {
                session: token.clone(),
                first: before[4],
                last: before[5],
                reason: GapReason::RetryBufferOverflow
            })
            .unwrap()
            .watermark,
        before[3]
    );
    assert_eq!(
        database.commands().unwrap().len(),
        64,
        "loss must not fabricate commands"
    );
    let reader = fixture.reader();
    shell.send(&[24, 14]);
    eventually("future command durable", || {
        shell.read();
        occurrences(&reader, b"recording recovered")
            .first()
            .is_some_and(|row| row.exit_status == Some(0))
    });
    eventually("future retained events drained", || {
        shell.snapshot(&fixture)[2] == before[3] + 2
    });
    assert_eq!(occurrences(&reader, b"recording recovered").len(), 1);
    assert_eq!(loss_state(&fixture)[0], lost);
    assert_eq!(database.watermark(&token).unwrap(), before[3] + 2);
}

/// Controlled private peer persists real events/audits, then deliberately sends
/// one malformed receipt and drops the next valid receipt. No timing-dependent
/// kill between SQLite commit and socket write is needed to test lost ACK replay.
#[test]
#[ignore = "requires built native zsh module"]
fn malformed_and_lost_gap_receipts_preserve_frozen_range_and_later_loss() {
    use std::sync::mpsc;
    let fixture = Fixture::new();
    let mut shell = Shell::start(&fixture);
    shell.send(&[24, 6]);
    eventually("offline overflow", || shell.snapshot(&fixture)[4] > 0);
    let before = shell.snapshot(&fixture);
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    let database = fixture.database.clone();
    let (observed, events) = mpsc::channel();
    let (resume, control) = mpsc::channel();
    let peer = std::thread::spawn(move || {
        let mut history = History::open(database).unwrap();
        let mut attempts = 0;
        let mut gaps = Vec::new();
        'connections: loop {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            let mut parser = Parser::new(8192);
            loop {
                let mut input = [0; 16384];
                let count = stream.read(&mut input).unwrap();
                if count == 0 {
                    break;
                }
                let mut frames = Vec::new();
                parser
                    .feed(&input[..count], |frame| frames.push(frame.clone()))
                    .unwrap();
                for frame in frames {
                    let session = frame.field_str(0).unwrap().to_owned();
                    let value = |index| frame.field_str(index).unwrap().parse::<u64>().unwrap();
                    let mut fields = frame.fields[..4].to_vec();
                    let operation = match frame.op.as_str() {
                        "HELLO" => {
                            fields.extend([
                                b"1".to_vec(),
                                b"hist,gap-audit".to_vec(),
                                b"1".to_vec(),
                            ]);
                            "HELLO_ACK"
                        }
                        "RESUME" => {
                            fields.extend([
                                history
                                    .watermark(&session)
                                    .unwrap()
                                    .to_string()
                                    .into_bytes(),
                                b"0".to_vec(),
                            ]);
                            "RESUME_ACK"
                        }
                        "HISTORY_CHUNK" => {
                            assert_eq!(value(5), 0);
                            assert_eq!(value(4) as usize, frame.fields[6].len());
                            let event = Event {
                                session: session.clone(),
                                sequence: value(1),
                                kind: EventKind::Begin {
                                    command: frame.fields[6].clone(),
                                    host: frame.fields[7].clone(),
                                    directory: frame.fields[8].clone(),
                                    started: value(9) as i64,
                                },
                            };
                            let watermark = history.commit(&[event]).unwrap()[0].sequence;
                            fields
                                .extend([session.into_bytes(), watermark.to_string().into_bytes()]);
                            "DURABLE"
                        }
                        "END" => {
                            let event = Event {
                                session: session.clone(),
                                sequence: value(1),
                                kind: EventKind::End {
                                    begin_sequence: value(4),
                                    exit_status: frame.field_str(5).unwrap().parse().unwrap(),
                                    finished: value(6) as i64,
                                },
                            };
                            let watermark = history.commit(&[event]).unwrap()[0].sequence;
                            fields
                                .extend([session.into_bytes(), watermark.to_string().into_bytes()]);
                            if attempts >= 4 {
                                let mut bytes = Vec::new();
                                encode(
                                    &mut bytes,
                                    frame.reqid,
                                    "DURABLE",
                                    &fields.iter().map(Vec::as_slice).collect::<Vec<_>>(),
                                );
                                stream.write_all(&bytes).unwrap();
                                break 'connections;
                            }
                            "DURABLE"
                        }
                        "GAP" => {
                            assert_eq!(frame.fields.len(), 7);
                            let gap = RecordingGap {
                                session,
                                first: value(4),
                                last: value(5),
                                reason: GapReason::parse(frame.field_str(6).unwrap()).unwrap(),
                            };
                            let receipt = history.record_gap(&gap).unwrap();
                            gaps.push(gap.clone());
                            attempts += 1;
                            if attempts <= 2 {
                                observed.send(gap.clone()).unwrap();
                                control.recv_timeout(Duration::from_secs(10)).unwrap();
                            }
                            if attempts == 2 {
                                drop(stream);
                                continue 'connections;
                            }
                            fields.extend([
                                if attempts == 1 {
                                    (gap.first + 1).to_string().into_bytes()
                                } else {
                                    gap.first.to_string().into_bytes()
                                },
                                gap.last.to_string().into_bytes(),
                                gap.reason.as_str().as_bytes().to_vec(),
                                receipt.watermark.to_string().into_bytes(),
                                b"lost-range-recorded".to_vec(),
                            ]);
                            "GAP_RECORDED"
                        }
                        operation => panic!("unexpected private peer op {operation}"),
                    };
                    let mut bytes = Vec::new();
                    encode(
                        &mut bytes,
                        frame.reqid,
                        operation,
                        &fields.iter().map(Vec::as_slice).collect::<Vec<_>>(),
                    );
                    stream.write_all(&bytes).unwrap();
                }
            }
        }
        gaps
    });
    let mut first = None;
    eventually("first gap in flight", || {
        shell.read();
        if let Ok(gap) = events.try_recv() {
            first = Some(gap);
        }
        first.is_some()
    });
    let first = first.unwrap();
    assert_eq!((first.first, first.last), (before[4], before[5]));
    shell.send(&[24, 7]);
    eventually("later loss retained separately", || {
        shell.snapshot(&fixture)[5] == before[5] + 1
    });
    assert_eq!(&loss_state(&fixture)[4..], &[first.first, first.last]);
    resume.send(()).unwrap();
    let mut second = None;
    eventually(
        "malformed receipt rejected and exact range replayed",
        || {
            shell.read();
            if let Ok(gap) = events.try_recv() {
                second = Some(gap);
            }
            second.is_some()
        },
    );
    assert_eq!(second.unwrap(), first);
    let still_pending = shell.snapshot(&fixture);
    assert_eq!(
        still_pending[2],
        before[4] - 1,
        "malformed/RESUME receipts cannot acknowledge loss"
    );
    assert_eq!(still_pending[4], first.first);
    assert_eq!(loss_state(&fixture)[1], 0);
    resume.send(()).unwrap();
    eventually("lost ACK replay and following gap both audited", || {
        shell.snapshot(&fixture)[4] == 0
    });
    let loss = loss_state(&fixture);
    assert_eq!(loss[0], before[5] - before[4] + 2);
    assert_eq!(loss[1], loss[0]);
    assert_eq!((loss[2], loss[3]), (first.last + 1, first.last + 1));
    shell.send(&[24, 14]);
    eventually("post-recovery recording", || {
        shell.snapshot(&fixture)[2] == before[5] + 3
    });
    let attempts = peer.join().unwrap();
    assert_eq!(attempts.len(), 4);
    assert_eq!(&attempts[..3], &[first.clone(), first.clone(), first]);
    let reader = fixture.reader();
    assert_eq!(occurrences(&reader, b"recording recovered").len(), 1);
}

fn wait_shell_exit(shell: &mut Shell) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        shell.read();
        if let Some(status) = shell.child.try_wait().unwrap() {
            // Drain terminal warnings after process termination too.
            for _ in 0..3 {
                shell.read();
            }
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "shell exit hung: {}",
            String::from_utf8_lossy(&shell.output)
        );
    }
}

#[test]
#[ignore = "requires built native module; private daemon and controlling PTYs"]
fn exit_flush_records_actual_zero_and_nonzero_status() {
    for outcome in [0, 7] {
        let fixture = Fixture::new();
        let _daemon = fixture.daemon();
        let mut shell = Shell::start(&fixture);
        let command = if outcome == 0 {
            format!("exit {outcome}")
        } else {
            format!("flazsh utility-eligible; exit {outcome}")
        };
        shell.send(format!("{command}\r").as_bytes());
        assert_eq!(wait_shell_exit(&mut shell).code(), Some(outcome));
        assert!(!String::from_utf8_lossy(&shell.output).contains("exit flush incomplete"));
        let reader = fixture.reader();
        let rows = occurrences(&reader, command.as_bytes());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].exit_status, Some(outcome));
    }
}

#[test]
#[ignore = "requires built native module; absent and stopped private daemon PTYs"]
fn exit_flush_deadline_warns_for_history_and_utility_without_hanging() {
    for stopped in [false, true] {
        let fixture = Fixture::new();
        let daemon = stopped.then(|| fixture.daemon());
        let mut shell = Shell::start(&fixture);
        if let Some(daemon) = &daemon {
            assert_eq!(
                unsafe { libc::kill(daemon.0.id() as i32, libc::SIGSTOP) },
                0
            );
        }
        let started = Instant::now();
        shell.send(b"flazsh utility-eligible; exit 7\r");
        assert_eq!(wait_shell_exit(&mut shell).code(), Some(7));
        assert!(
            started.elapsed() < Duration::from_millis(1200),
            "exit flush exceeded its bounded budget"
        );
        let output = String::from_utf8_lossy(&shell.output);
        assert!(
            output.contains("exit flush incomplete"),
            "missing warning: {output}"
        );
        assert!(
            output.contains("retained utility=1"),
            "utility loss hidden: {output}"
        );
        assert!(output.contains("unacknowledged events may be lost"));
        drop(daemon);
        let history = History::open_readonly(&fixture.database).unwrap();
        let session = fs::read_to_string(fixture.directory.join("token")).unwrap();
        assert_eq!(
            history.watermark(&session).unwrap(),
            0,
            "no fabricated durability on timeout"
        );
    }
}

/// A private peer uses real durable History commits while delaying receipts or
/// restarting its connection after a committed BEGIN. Lost ACK recovery must
/// replay/RESUME the same sequence instead of losing END or duplicating history.
#[test]
#[ignore = "requires built native module; controlled private durable peer PTYs"]
fn exit_flush_handles_slow_receipts_and_lost_ack_reconnect() {
    for (lost_ack, pause_shell) in [(false, false), (true, false), (false, true)] {
        let fixture = Fixture::new();
        let listener = UnixListener::bind(&fixture.socket).unwrap();
        let database = fixture.database.clone();
        let peer = std::thread::spawn(move || {
            let mut history = History::open(database).unwrap();
            let mut lost = false;
            let mut connections = 0;
            let mut shell_pid = 0;
            'connections: loop {
                let (mut stream, _) = listener.accept().unwrap();
                connections += 1;
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut parser = Parser::new(8192);
                loop {
                    let mut bytes = [0u8; 16384];
                    let count = stream.read(&mut bytes).unwrap();
                    if count == 0 {
                        continue 'connections;
                    }
                    let mut frames = Vec::new();
                    parser
                        .feed(&bytes[..count], |frame| frames.push(frame.clone()))
                        .unwrap();
                    for frame in frames {
                        let session = frame.field_str(0).unwrap().to_owned();
                        let value = |index| frame.field_str(index).unwrap().parse::<u64>().unwrap();
                        let mut fields = frame.fields[..4].to_vec();
                        let operation = match frame.op.as_str() {
                            "HELLO" => {
                                shell_pid = value(6) as i32;
                                fields.extend([
                                    b"1".to_vec(),
                                    b"hist,gap-audit".to_vec(),
                                    b"1".to_vec(),
                                ]);
                                "HELLO_ACK"
                            }
                            "RESUME" => {
                                fields.extend([
                                    history
                                        .watermark(&session)
                                        .unwrap()
                                        .to_string()
                                        .into_bytes(),
                                    b"0".to_vec(),
                                ]);
                                "RESUME_ACK"
                            }
                            "HISTORY_CHUNK" | "END" => {
                                let ending = frame.op == "END";
                                let kind = if ending {
                                    EventKind::End {
                                        begin_sequence: value(4),
                                        exit_status: frame.field_str(5).unwrap().parse().unwrap(),
                                        finished: value(6) as i64,
                                    }
                                } else {
                                    EventKind::Begin {
                                        command: frame.fields[6].clone(),
                                        host: frame.fields[7].clone(),
                                        directory: frame.fields[8].clone(),
                                        started: value(9) as i64,
                                    }
                                };
                                let watermark = history
                                    .commit(&[Event {
                                        session: session.clone(),
                                        sequence: value(1),
                                        kind,
                                    }])
                                    .unwrap()[0]
                                    .sequence;
                                fields.extend([
                                    session.into_bytes(),
                                    watermark.to_string().into_bytes(),
                                ]);
                                if lost_ack && !lost && !ending {
                                    lost = true;
                                    drop(stream);
                                    continue 'connections;
                                }
                                "DURABLE"
                            }
                            other => panic!("unexpected exit peer operation {other}"),
                        };
                        // Delay durable event receipts, not cold-session setup:
                        // this regression targets exit delivery, independently
                        // of filesystem/thread scheduling during HELLO/RESUME.
                        if !lost_ack && operation == "DURABLE" {
                            std::thread::sleep(Duration::from_millis(60));
                        }
                        let mut response = Vec::new();
                        encode(
                            &mut response,
                            frame.reqid,
                            operation,
                            &fields.iter().map(Vec::as_slice).collect::<Vec<_>>(),
                        );
                        if pause_shell && frame.op == "HISTORY_CHUNK" {
                            // Stop only this private shell while its exit drain
                            // is waiting. The ACK is readable before it resumes,
                            // beyond the 175ms request retry interval but within
                            // the unchanged 500ms exit budget.
                            assert!(shell_pid > 0);
                            assert_eq!(unsafe { libc::kill(shell_pid, libc::SIGSTOP) }, 0);
                            stream.write_all(&response).unwrap();
                            std::thread::sleep(Duration::from_millis(220));
                            assert_eq!(unsafe { libc::kill(shell_pid, libc::SIGCONT) }, 0);
                        } else {
                            stream.write_all(&response).unwrap();
                        }
                        if frame.op == "END" {
                            return connections;
                        }
                    }
                }
            }
        });
        let mut shell = Shell::start(&fixture);
        shell.send(b"exit 7\r");
        assert_eq!(wait_shell_exit(&mut shell).code(), Some(7));
        assert!(
            !String::from_utf8_lossy(&shell.output).contains("exit flush incomplete"),
            "{}",
            String::from_utf8_lossy(&shell.output)
        );
        let connections = peer.join().unwrap();
        assert_eq!(
            connections,
            if lost_ack { 2 } else { 1 },
            "a readable late ACK must be consumed before timeout reconnect"
        );
        let reader = fixture.reader();
        let rows = occurrences(&reader, b"exit 7");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].exit_status, Some(7));
    }
}

#[test]
#[ignore = "requires built native module; private overflow/reconnect/exit PTY"]
fn exit_flush_drains_retained_prefix_and_audits_gap_after_reconnect() {
    let fixture = Fixture::new();
    fs::write(fixture.directory.join("large"), "x".repeat(70000)).unwrap();
    let mut shell = Shell::start(&fixture);
    shell.snapshot(&fixture); // The ZLE snapshot proves raw input is ready.
    shell.send(&[24, 18]);
    shell.send(&[24, 12]);
    eventually("offline prefix and loss queued", || {
        shell.snapshot(&fixture)[4] > 0
    });
    let before = shell.snapshot(&fixture);
    let token = fs::read_to_string(fixture.directory.join("token")).unwrap();
    let _daemon = fixture.daemon();
    shell.send(b"exit 0\r");
    assert_eq!(wait_shell_exit(&mut shell).code(), Some(0));
    assert!(
        !String::from_utf8_lossy(&shell.output).contains("exit flush incomplete"),
        "{}",
        String::from_utf8_lossy(&shell.output)
    );
    let history = History::open_readonly(&fixture.database).unwrap();
    assert_eq!(
        history.watermark(&token).unwrap(),
        before[3] + 1,
        "exit command in the exhausted range must receive an audited loss receipt"
    );
    assert_eq!(
        history.commands().unwrap().len(),
        1,
        "auditing never fabricates missed commands"
    );
}

#[test]
#[ignore = "requires built native module; private offline utility overflow PTY"]
fn exit_flush_warns_about_permanently_dropped_utility_counts() {
    let fixture = Fixture::new();
    let mut shell = Shell::start(&fixture);
    shell.send(b"for i in {1..65}; do flazsh utility-eligible; done; exit 0\r");
    assert_eq!(wait_shell_exit(&mut shell).code(), Some(0));
    let output = String::from_utf8_lossy(&shell.output);
    assert!(
        output.contains("retained utility=64"),
        "retained counts hidden: {output}"
    );
    assert!(
        output.contains("dropped utility=1"),
        "permanent count loss hidden: {output}"
    );
}

#[test]
#[ignore = "requires built native module; healthy daemon with maximum private backlog"]
fn exit_flush_max_backlog_honestly_reports_remaining_deadline_work() {
    let fixture = Fixture::new();
    let mut shell = Shell::start(&fixture);
    shell.snapshot(&fixture);
    shell.send(&[24, 6]);
    eventually("maximum retained backlog", || {
        shell.snapshot(&fixture)[0] == 128
    });
    let before = shell.snapshot(&fixture);
    let token = fs::read_to_string(fixture.directory.join("token")).unwrap();
    let _daemon = fixture.daemon();
    let started = Instant::now();
    shell.send(b"exit 0\r");
    assert_eq!(wait_shell_exit(&mut shell).code(), Some(0));
    assert!(started.elapsed() < Duration::from_millis(1200));
    let history = History::open_readonly(&fixture.database).unwrap();
    let persisted = history.watermark(&token).unwrap();
    assert!(persisted <= before[3] + 1);
    assert!(
        history.commands().unwrap().len() <= 64,
        "gap cannot fabricate commands"
    );
    let output = String::from_utf8_lossy(&shell.output);
    if let Some(warning) = output
        .split("exit flush incomplete; retained history=")
        .nth(1)
    {
        let pending: u64 = warning.split(',').next().unwrap().parse().unwrap();
        assert!(pending <= 128);
        assert!(
            persisted >= 128 - pending,
            "retained events were acknowledged before persistence"
        );
        assert!(warning.contains("unresolved gap="));
        assert!(warning.contains("unacknowledged events may be lost"));
    } else {
        assert_eq!(
            persisted,
            before[3] + 1,
            "success requires durable prefix and audited gap"
        );
    }
}
