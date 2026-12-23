//! Opt-in native history validation against private RW fixtures and controlling PTYs.
mod support;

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
        let base = support::scratch_root();
        let directory = base.join(format!(
            "native-history-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&directory).unwrap();
        let database = directory.join("fixture.db");
        drop(History::open(&database).unwrap());
        // SAFETY: getuid has no preconditions and cannot fail.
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
        support::wait_for_listener(&self.socket, wait_budget());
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
/// How long one wait may take. Sixty seconds, measured rather than guessed: at load 231-286 on a
/// 128-core pool host the whole gap test took 16-29 s, and the wait that missed ten seconds was
/// the module's zsh timer firing late, not the reconnect backoff, which caps at 2 s. Waits were
/// never measured apart from the total, so the bound is twice the worst total seen rather than
/// the smallest round number above it. `FLAZSH_TEST_DEADLINE_SECS` lifts it for one run, so a
/// miss can be shown to be time and not a stall.
fn wait_budget() -> Duration {
    std::env::var("FLAZSH_TEST_DEADLINE_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(60))
}
fn eventually(label: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + wait_budget();
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "native history deadline: {label}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Retries a whole scenario on a fresh fixture at most three times, and only when the shell
/// printed `message`. Every caller retries a product bound the test may not raise, and both bounds
/// are the same 500 ms exit flush with a flushing client disconnected once a pending event is
/// 175 ms old: on a loaded host a daemon receipt can miss that window and the module prints
/// "exit flush incomplete", or refuses the unload with "refusing to discard" because its own
/// retained line has not reached the daemon in time. A genuinely broken drain or unload prints
/// the message three times and still fails. Every other assertion fails at once, because a retry
/// would hide it.
///
/// The limit of the retry, recorded because it changes what a green run means: a flush that
/// succeeds only on a second or third attempt now passes, so the attempt counts go to stderr and
/// a run that does not capture them cannot show the rate.
fn retry_on<T>(label: &str, message: &str, mut scenario: impl FnMut() -> Result<T, String>) -> T {
    let mut seen: Vec<String> = Vec::new();
    for attempt in 1..=3 {
        match scenario() {
            Ok(value) => return value,
            Err(text) => seen.push(text),
        }
        eprintln!("{label}: {message} on attempt {attempt} of 3");
    }
    let last = seen.last().map_or("", String::as_str);
    panic!("{label}: {message} on all 3 attempts: {last}");
}

/// Writes one receipt. A shell that gives up on the exit flush closes its end
/// while a receipt is in flight, which is the failure the scenario reports and
/// not a peer fault: the peer ends quietly instead of panicking where the join
/// would name it as one.
fn write_receipt(stream: &mut impl Write, response: &[u8]) -> bool {
    match stream.write_all(response) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => false,
        Err(error) => panic!("exit peer could not write its receipt: {error}"),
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
        let mut shell = Self::spawn(fixture);
        shell.load(fixture);
        shell
    }
    /// The shell before its init runs, so a test can see what loading the module adds.
    fn spawn(fixture: &Fixture) -> Self {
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
            .current_dir(&fixture.directory)
            .env("TERM", "xterm-256color")
            .env("FLAZSH_SOCKET", &fixture.socket)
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
    fn load(&mut self, fixture: &Fixture) {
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
# The snapshot is written last. A test waits for that file and then reads the other two, so they
# must already be there: written first, a snapshot taken before a gap went in flight is still the
# one a later test reads, and the in-flight range comes back zero.
_history_snapshot() {{ print -r -- "${{_FLAZSH_LAST_OP:-none}} ${{_FLAZSH_HISTORY_ERROR:-none}}" >| diagnostics; print -r -- "${{_FLAZSH_HISTORY_LOST_EVENTS:-0}} ${{_FLAZSH_HISTORY_LOST_RECORDED:-0}} ${{_FLAZSH_HISTORY_LAST_GAP_START:-0}} ${{_FLAZSH_HISTORY_LAST_GAP_END:-0}} ${{_FLAZSH_HISTORY_GAP_INFLIGHT_START:-0}} ${{_FLAZSH_HISTORY_GAP_INFLIGHT_END:-0}}" >| loss; print -r -- "${{_FLAZSH_HISTORY_PENDING:-0}} ${{_FLAZSH_HISTORY_BYTES:-0}} ${{_FLAZSH_HISTORY_DURABLE:-0}} ${{_FLAZSH_HISTORY_SEQUENCE:-0}} ${{_FLAZSH_HISTORY_GAP_START:-0}} ${{_FLAZSH_HISTORY_GAP_END:-0}}" >| {}; }}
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
        self.send(format!("source {}\r", quote(&init)).as_bytes());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self
            .output
            .windows(22)
            .any(|s| s == b"\r\nNATIVE_HISTORY_READY")
        {
            self.read();
            assert!(
                Instant::now() < deadline,
                "shell init failed: {}",
                String::from_utf8_lossy(&self.output)
            );
        }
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
        // SAFETY: the pointer is to one live, initialised pollfd and nfds is 1.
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
            // SAFETY: kill takes plain integers; the pid is a process this test spawned.
            assert_eq!(
                // SAFETY: kill takes plain integers; the pid is a process this test spawned.
                unsafe { libc::kill(daemon.0.id() as i32, libc::SIGSTOP) },
                0
            );
        }
        let started = Instant::now();
        shell.send(b"flazsh utility-eligible; exit 7\r");
        assert_eq!(wait_shell_exit(&mut shell).code(), Some(7));
        assert!(
            started.elapsed() < Duration::from_secs(4),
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

/// Stands in for the daemon with real durable History commits, delayed receipts
/// and a connection restart after a committed BEGIN. Hands back the number of
/// connections the shell needed.
fn slow_receipts_peer(
    listener: UnixListener,
    database: PathBuf,
    lost_ack: bool,
    pause_shell: bool,
) -> std::thread::JoinHandle<usize> {
    std::thread::spawn(move || {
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
                            fields
                                .extend([session.into_bytes(), watermark.to_string().into_bytes()]);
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
                        // SAFETY: kill takes plain integers; the pid is a process this test spawned.
                        assert_eq!(unsafe { libc::kill(shell_pid, libc::SIGSTOP) }, 0);
                        let written = write_receipt(&mut stream, &response);
                        std::thread::sleep(Duration::from_millis(220));
                        // SAFETY: kill takes plain integers; the pid is a process this test spawned.
                        assert_eq!(unsafe { libc::kill(shell_pid, libc::SIGCONT) }, 0);
                        if !written {
                            return connections;
                        }
                    } else if !write_receipt(&mut stream, &response) {
                        return connections;
                    }
                    if frame.op == "END" {
                        return connections;
                    }
                }
            }
        }
    })
}

/// A private peer uses real durable History commits while delaying receipts or
/// restarting its connection after a committed BEGIN. Lost ACK recovery must
/// replay/RESUME the same sequence instead of losing END or duplicating history.
fn exit_flush_against_slow_receipts(lost_ack: bool, pause_shell: bool) {
    retry_on(
        &format!("lost_ack={lost_ack}, pause_shell={pause_shell}"),
        "exit flush incomplete",
        || {
            let fixture = Fixture::new();
            let listener = UnixListener::bind(&fixture.socket).unwrap();
            let peer =
                slow_receipts_peer(listener, fixture.database.clone(), lost_ack, pause_shell);
            let mut shell = Shell::start(&fixture);
            shell.send(b"exit 7\r");
            assert_eq!(wait_shell_exit(&mut shell).code(), Some(7));
            let output = String::from_utf8_lossy(&shell.output).into_owned();
            if output.contains("exit flush incomplete") {
                return Err(output);
            }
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
            Ok(())
        },
    );
}

#[test]
#[ignore = "requires built native module; controlled private durable peer PTYs"]
fn exit_flush_handles_slow_receipts_and_lost_ack_reconnect() {
    for lost_ack in [false, true] {
        exit_flush_against_slow_receipts(lost_ack, false);
    }
}

/// Pausing the shell spends its exit-flush time budget, so a loaded host can miss it: pull request
/// runs skip this test by name and the scheduled soak runs it.
#[test]
#[ignore = "requires built native module; times the exit flush budget, runs in soak.yml"]
fn exit_flush_budget_holds_while_the_shell_is_paused() {
    exit_flush_against_slow_receipts(false, true);
}

#[test]
#[ignore = "requires built native module; private overflow/reconnect/exit PTY"]
fn exit_flush_drains_retained_prefix_and_audits_gap_after_reconnect() {
    retry_on("retained prefix", "exit flush incomplete", || {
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
        let output = String::from_utf8_lossy(&shell.output).into_owned();
        if output.contains("exit flush incomplete") {
            return Err(output);
        }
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
        Ok(())
    });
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
    assert!(started.elapsed() < Duration::from_secs(4));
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

/// Descriptors a live process holds, read from outside so the shell runs no extra command.
fn open_fds(pid: u32) -> Vec<u32> {
    let mut fds: Vec<u32> = fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap_or_else(|error| panic!("cannot read /proc/{pid}/fd: {error}"))
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().to_str().and_then(|n| n.parse().ok()))
        .collect();
    fds.sort_unstable();
    fds
}

/// The same descriptors, each with what it points at (`pipe:[123]`, `socket:[456]`). Two processes
/// that share an inherited descriptor share its target, so a target identifies the descriptor and
/// not merely the number it happens to hold.
fn fd_targets(pid: u32) -> Vec<(u32, String)> {
    let mut held: Vec<(u32, String)> = open_fds(pid)
        .into_iter()
        .filter_map(|fd| {
            fs::read_link(format!("/proc/{pid}/fd/{fd}"))
                .ok()
                .map(|target| (fd, target.to_string_lossy().into_owned()))
        })
        .collect();
    held.sort_by_key(|(fd, _)| *fd);
    held
}

/// The descriptors loading the module added: its own pipes and socket, picked out by what they
/// point at. A number proves nothing about who opened it — the runner hands the shell a jobserver
/// pipe too — but a target shared with the pre-load shell is inherited, not the module's.
fn module_fds(baseline: &[(u32, String)], held: &[(u32, String)]) -> Vec<(u32, String)> {
    held.iter()
        .filter(|(_, target)| {
            (target.starts_with("pipe:") || target.starts_with("socket:"))
                && !baseline.iter().any(|(_, base)| base == target)
        })
        .cloned()
        .collect()
}

/// The descriptor flags the kernel reports for one descriptor, or `None` if the shell closed it
/// between the two reads.
fn fd_flags(pid: u32, fd: u32) -> Option<u32> {
    let octal = fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("flags:\t"))
        .unwrap_or_default()
        .trim()
        .to_owned();
    Some(u32::from_str_radix(&octal, 8).unwrap_or(0))
}

/// User and system ticks the process has spent, so a poll spin is visible.
fn cpu_ticks(pid: u32) -> u64 {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    // The comm field can hold spaces and parentheses; everything after the last one is fixed.
    let rest = &text[text.rfind(')').unwrap() + 1..];
    rest.split_whitespace().nth(11).unwrap().parse().unwrap()
}

/// Run a line at the prompt and wait for it to write `marker` to `path`. Waiting on the file keeps
/// the terminal's echo of the line from standing in for the result.
fn run_and_wait(shell: &mut Shell, path: &Path, line: &str, marker: &str) {
    let _ = fs::remove_file(path);
    let mark = shell.output.len();
    shell.send(format!("{line} >| {} 2>&1\r", quote(path)).as_bytes());
    let deadline = Instant::now() + wait_budget();
    while !fs::read_to_string(path).is_ok_and(|text| text.contains(marker)) {
        shell.read();
        // A bare deadline names only what was missing. The file and the terminal say why.
        assert!(
            Instant::now() < deadline,
            "native history deadline: {marker}\nfile: {:?}\nterminal: {}",
            fs::read_to_string(path).ok(),
            String::from_utf8_lossy(&shell.output[mark..])
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "requires built native zsh module"]
fn module_descriptors_stay_out_of_the_users_range() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let mut shell = Shell::spawn(&fixture);
    let pid = shell.child.id();

    // A bare shell answers before the module exists. Its descriptors are the baseline: the runner's
    // jobserver pipe, the pty and whatever zsh keeps for itself. Only what loading adds is ours, so
    // judge that and nothing else — a number alone proves nothing about who opened it. The quoted
    // form keeps the terminal's echo of the line from standing in for its output.
    shell.send(b"print -r -- \"BASE\"\"LINE\"\r");
    eventually("the bare shell answers", || {
        shell.read();
        shell.output.windows(8).any(|s| s == b"BASELINE")
    });
    let baseline = fd_targets(pid);
    shell.load(&fixture);

    // `pipe` and `socket` hand back the lowest free descriptor: 3 and 4 in a normal shell, exactly
    // where a user's `exec 3>file` lands and where zsh keeps its own. The module moves both ends to
    // 10 or above with `movefd` and sets CLOEXEC, so neither a redirection nor a command takes them.
    let held = fd_targets(pid);
    let added = module_fds(&baseline, &held);
    assert!(
        !added.is_empty(),
        "loading the module added no descriptor: baseline {baseline:?}, held {held:?}"
    );
    assert!(
        added.iter().all(|(fd, _)| *fd >= 10),
        "module descriptors sit in the user's range: {added:?}"
    );
    for (fd, target) in &added {
        let flags = fd_flags(pid, *fd)
            .unwrap_or_else(|| panic!("descriptor {fd} closed before its flags could be read"));
        assert_ne!(
            flags & 0o2000000,
            0,
            "descriptor {fd} ({target}) reaches every command the shell runs"
        );
    }

    // A command the shell runs inherits none of them. Matched by target, not by number: the child
    // inherits the runner's pipes too, and those are not the module's to keep.
    let probe = fixture.directory.join("probe.zsh");
    fs::write(
        &probe,
        r#"zsh -fc 'for f in /proc/$$/fd/*; do readlink $f; done' > child-fds 2>&1
print -r -- PROBE_DONE > probe-done
"#,
    )
    .unwrap();
    run_and_wait(
        &mut shell,
        &fixture.directory.join("probe-done"),
        &format!("source {}", quote(&probe)),
        "PROBE_DONE",
    );
    let inherited = fs::read_to_string(fixture.directory.join("child-fds")).unwrap();
    for (_, target) in &added {
        assert!(
            !inherited.contains(target),
            "a command inherited the module's {target}"
        );
    }

    // Unloading and reloading must leave the same descriptors behind, not one more of each. The
    // command that unloads is itself a retained event, so the module gives it its bounded chance
    // to reach the daemon and refuses when that chance misses. Waiting for durability first
    // cannot help, because the line is recorded at accept-line and is already retained when
    // cleanup_ runs, so the test gives the unload repeated chances instead: each one gets its own
    // bounded flush, and the assertion is on the result rather than on the first refusal. This
    // test is about descriptors, so a refusal that later succeeds is not its finding.
    let before = open_fds(pid).len();
    let reload = fixture.directory.join("reload");
    let mut text = String::new();
    for _attempt in 1..=8 {
        // Removed first: the wait below passes on the moment the file says "reload=", so a file
        // left by the previous attempt would satisfy it before this one's shell had written.
        let _ = fs::remove_file(&reload);
        shell.send(
            format!(
                "{{ zmodload -u flazsh; print -r -- unload=$?; zmodload flazsh; print -r -- reload=$?; }} >| {} 2>&1\r",
                quote(&reload)
            )
            .as_bytes(),
        );
        eventually("module unload and reload", || {
            shell.read();
            fs::read_to_string(&reload).is_ok_and(|text| text.contains("reload="))
        });
        text = fs::read_to_string(&reload).unwrap();
        if text.contains("unload=0") {
            break;
        }
    }
    assert!(
        text.contains("unload=0"),
        "unload refused after 8 attempts: {text}"
    );
    assert!(text.contains("reload=0"), "reload failed: {text}");
    let after = fd_targets(pid);
    assert_eq!(
        after.len(),
        before,
        "reloading the module leaked descriptors: {before} became {after:?}"
    );
    // The reloaded module must take back exactly what it gave up, and nowhere near the user.
    let reopened = module_fds(&baseline, &after);
    assert!(
        reopened.iter().all(|(fd, _)| *fd >= 10),
        "the reloaded module took a descriptor in the user's range: {reopened:?}"
    );
    assert_eq!(
        reopened.len(),
        added.len(),
        "the reloaded module holds a different set: was {added:?}, now {reopened:?}"
    );
}

#[test]
#[ignore = "requires built native zsh module"]
fn user_descriptor_range_does_not_break_the_wake_drain() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let reader = fixture.reader();
    let mut shell = Shell::start(&fixture);
    let pid = shell.child.id();

    // The user claims descriptor 3, writes through it and gives it back. Had the module's wake pipe
    // sat there, `flazsh wake` would read the user's file and zsh would go on watching a descriptor
    // that is now closed, so poll would spin on it.
    let user_fd = fixture.directory.join("user-fd");
    shell.send(
        format!(
            "exec 3>| {}; print -r -- written >&3; exec 3>&-\r",
            quote(&user_fd)
        )
        .as_bytes(),
    );
    eventually("the user's descriptor worked", || {
        shell.read();
        fs::read_to_string(&user_fd).is_ok_and(|text| text.contains("written"))
    });
    run_and_wait(
        &mut shell,
        &fixture.directory.join("alive"),
        "print -r -- alive",
        "alive",
    );
    // The prompt is back, so nothing is spinning; measure an idle stretch to be sure.
    let idle = cpu_ticks(pid);
    std::thread::sleep(Duration::from_millis(300));
    shell.read();
    assert!(
        cpu_ticks(pid) - idle < 10,
        "the shell spun on a descriptor it no longer owns"
    );

    // The drain still works: a command typed after the dance still reaches the daemon.
    shell.send(b"true\r");
    eventually("history still records", || {
        shell.read();
        occurrences(&reader, b"true")
            .first()
            .is_some_and(|row| row.exit_status == Some(0))
    });
}

/// The line that unloads the module is itself retained: `zshaddhistory` records it at accept-line,
/// before the command runs. Unloading gives that event a bounded chance to reach the daemon instead
/// of refusing outright.
///
/// The unload is the bare command, not a compound line: the daemon matches a recorded command by
/// its whole text, so a redirect or a status capture would put a path in the line being looked for.
/// A refusal announces itself on the terminal instead, which is what the second test waits for.
///
/// The refusal is retried because the product can refuse and still deliver: the module stays
/// loaded when the flush's window expires before the ACK, and its timer hands the retained event
/// over afterwards. This test is about the line reaching the daemon, so it asserts that and gives
/// the bounded window a few attempts, rather than asserting the first one wins.
#[test]
#[ignore = "requires built native zsh module"]
fn unloading_the_module_flushes_the_line_that_unloads_it() {
    retry_on("unload", "refusing to discard", || {
        let fixture = Fixture::new();
        let _daemon = fixture.daemon();
        let reader = fixture.reader();
        let mut shell = Shell::start(&fixture);

        // History is active and the daemon has a session before the unload.
        run_and_wait(
            &mut shell,
            &fixture.directory.join("first"),
            "print -r -- first",
            "first",
        );

        let mark = shell.output.len();
        shell.send(b"zmodload -u flazsh\r");

        // The retained line reached the daemon rather than being discarded with the module. Its
        // exit status cannot arrive: the module is gone by the time the command ends.
        eventually("the unloading line is durable", || {
            shell.read();
            !occurrences(&reader, b"zmodload -u flazsh").is_empty()
        });
        // The refusal is checked after the wait, not before it: the module prints it inside the
        // flush's window, and a wait that passed first gives that message time to land.
        let tail = String::from_utf8_lossy(&shell.output[mark..]).into_owned();
        if tail.contains("refusing to discard") {
            return Err(tail);
        }
        Ok(())
    });
}

/// With no daemon to take the retained event, unloading must still refuse rather than discard it.
#[test]
#[ignore = "requires built native zsh module"]
fn unloading_still_refuses_when_no_daemon_can_take_the_event() {
    let fixture = Fixture::new();
    let mut daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture);

    run_and_wait(
        &mut shell,
        &fixture.directory.join("first"),
        "print -r -- first",
        "first",
    );

    // Take the daemon away. The socket file stays, but nothing listens, so the retained event has
    // nowhere to go and the unload must refuse rather than drop it.
    let _ = daemon.0.kill();
    let _ = daemon.0.wait();

    let mark = shell.output.len();
    shell.send(b"zmodload -u flazsh\r");
    eventually("the unload answers", || {
        shell.read();
        String::from_utf8_lossy(&shell.output[mark..]).contains("refusing to discard")
    });
}

/// Unloading the module must take its hook entries with it. A hook left registered calls the
/// `flazsh` builtin the module just removed, so the shell reports "command not found" on the
/// next prompt instead of behaving as stock zsh.
#[test]
#[ignore = "requires built native zsh module"]
fn unloading_the_module_takes_its_hooks_with_it() {
    retry_on("unload", "refusing to discard", || {
        let fixture = Fixture::new();
        let _daemon = fixture.daemon();
        let mut shell = Shell::start(&fixture);

        run_and_wait(
            &mut shell,
            &fixture.directory.join("first"),
            "print -r -- first",
            "first",
        );

        // The unload and its status are one line, so the marker proves the module is gone before
        // anything is judged. A refusal prints instead of unloading, and `unload=1` says so.
        let mark = shell.output.len();
        run_and_wait(
            &mut shell,
            &fixture.directory.join("unload"),
            "{ zmodload -u flazsh; print -r -- unload=$?; }",
            "unload=",
        );
        let unload_text = fs::read_to_string(fixture.directory.join("unload")).unwrap();
        let refusal = String::from_utf8_lossy(&shell.output[mark..]).into_owned();

        // Only the bounded-flush refusal is retried. The module stays loaded when the flush's
        // window expires before the ACK, and the next attempt gets its own window; any other
        // failure falls through to the assertions below and fails.
        if unload_text.contains("refusing to discard") || refusal.contains("refusing to discard") {
            return Err(format!("{refusal}{unload_text}"));
        }
        assert!(
            unload_text.contains("unload=0"),
            "the unload did not succeed"
        );

        // A command at the prompt after the unload must be silent. A hook's complaint can land on the
        // terminal or in the line's own file depending on when it fires, so both are judged.
        run_and_wait(
            &mut shell,
            &fixture.directory.join("after"),
            "print -r -- after",
            "after",
        );
        let tail = String::from_utf8_lossy(&shell.output[mark..]);
        let after = fs::read_to_string(fixture.directory.join("after")).unwrap();
        assert!(
            !tail.contains("command not found") && !after.contains("command not found"),
            "a flazsh hook still runs after the unload: {tail}{after}"
        );

        // Nothing the module registered survives: no hook array keeps an entry, and no function of
        // the module's remains. The line is judged from its file, so the terminal's echo of it
        // cannot stand in for the answer.
        let hooks = fixture.directory.join("hooks");
        run_and_wait(
            &mut shell,
            &hooks,
            r#"print -r -- "HOOKS=${(j:,:)precmd_functions} ${(j:,:)preexec_functions} ${(j:,:)chpwd_functions} ${(j:,:)zshaddhistory_functions} ${(j:,:)zshexit_functions} LEFT=${functions[_flazsh_history_precmd]+present} END""#,
            "END",
        );
        let text = fs::read_to_string(&hooks).unwrap();
        assert!(
            !text.contains("_flazsh") && !text.contains("present"),
            "the unload left module state registered: {text}"
        );
        Ok(())
    })
}

/// After `zmodload -u flazsh`, no key the module bound still reaches module code. The
/// up/down, completion, ^R and suggestion keys are restored to what they were before the load, and
/// _zsh_highlight is not left retired. The module saves each binding it overrides and the original
/// _zsh_highlight, then restores both on unload.
#[test]
#[ignore = "requires built native zsh module"]
fn unloading_the_module_restores_the_keys_and_highlighter_it_overrode() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let mut shell = Shell::spawn(&fixture);

    // Enable the opt-in features so their keys are bound and must be restored, and define a
    // _zsh_highlight before loading so the save and restore are exercised: the module retires it
    // on load and must put the original back on unload.
    let pre = fixture.directory.join("pre");
    run_and_wait(
        &mut shell,
        &pre,
        r#"export FLAZSH_GLOBAL_UPDOWN=1 FLAZSH_COMPLETION_ENABLED=1; function _zsh_highlight() { : stock-highlight; return 0 }; print -r -- "PRE_R=$(bindkey -M emacs '^R')" "PRE_END=$(bindkey -M emacs '^[[F')" "PRE_UP=$(bindkey -M emacs '^[[A')" "PRE_XH=$(bindkey '^Xh')" END"#,
        "END",
    );
    let pre_text = fs::read_to_string(&pre).unwrap();

    // Load the module.
    shell.load(&fixture);

    // Source the feature files that bind the keys. The test's `load` only sources
    // history-events.zsh; the key bindings live in suggestions.zsh (which defines
    // _flazsh_bind), history.zsh, completion.zsh and updown.zsh. The latter two are
    // gated on FLAZSH_CTL being executable, so point it at /usr/bin/true: this test
    // checks the bindings, not that the widgets work.
    let features = fixture.directory.join("features");
    run_and_wait(
        &mut shell,
        &features,
        &format!(
            r#"export FLAZSH_CTL=/usr/bin/true; source {}; source {}; source {}; source {}; print -r -- FEATURES_READY"#,
            quote(&fixture.root.join("flazsh-module/suggestions.zsh")),
            quote(&fixture.root.join("flazsh-module/history.zsh")),
            quote(&fixture.root.join("flazsh-module/completion.zsh")),
            quote(&fixture.root.join("flazsh-module/updown.zsh"))
        ),
        "FEATURES_READY",
    );

    // Retire _zsh_highlight explicitly. The paint runs on line-pre-redraw, but the first prompt
    // may not trigger it (no EDIT_RESULT yet), so call it directly to ensure the save happens.
    let loaded = fixture.directory.join("loaded");
    run_and_wait(
        &mut shell,
        &loaded,
        r#"_flazsh_hl_paint; print -r -- "LOAD_R=$(bindkey -M emacs '^R')" "LOAD_END=$(bindkey -M emacs '^[[F')" "LOAD_UP=$(bindkey -M emacs '^[[A')" "LOAD_XH=$(bindkey '^Xh')" "LOAD_HL=${functions[_zsh_highlight]:-none}" END"#,
        "END",
    );
    let loaded_text = fs::read_to_string(&loaded).unwrap();

    // The module bound the keys and retired _zsh_highlight.
    assert!(
        loaded_text.contains("_flazsh_history_picker"),
        "^R was not bound to the history picker: {loaded_text}"
    );
    assert!(
        loaded_text.contains("_flazsh_suggest_accept"),
        "the End key was not bound to the suggestion accept: {loaded_text}"
    );
    assert!(
        loaded_text.contains("flazsh-global-up"),
        "the Up arrow was not bound to the global up: {loaded_text}"
    );
    assert!(
        loaded_text.contains("flazsh-history-complete"),
        "^Xh was not bound to the history completion: {loaded_text}"
    );
    assert!(
        loaded_text.contains("flazsh-retired"),
        "_zsh_highlight was not retired: {loaded_text}"
    );

    // Unload. The line that unloads is itself a retained event, so cleanup_ gives it one bounded
    // flush chance and refuses when that chance misses; on a loaded host the window can close.
    // Every attempt gets its own bounded flush, so judge the result rather than the first refusal
    // — the pattern module_descriptors_stay_out_of_the_users_range documents.
    let unload = fixture.directory.join("unload");
    let mut unload_text = String::new();
    for _attempt in 1..=8 {
        // Removed first: the wait below passes the moment the file says "unload=", so a file left
        // by the previous attempt would satisfy it before this one's shell had written.
        let _ = fs::remove_file(&unload);
        shell.send(
            format!(
                "{{ zmodload -u flazsh; print -r -- unload=$?; }} >| {} 2>&1\r",
                quote(&unload)
            )
            .as_bytes(),
        );
        eventually("the module unloads", || {
            shell.read();
            fs::read_to_string(&unload).is_ok_and(|text| text.contains("unload="))
        });
        unload_text = fs::read_to_string(&unload).unwrap();
        if unload_text.contains("unload=0") {
            break;
        }
    }
    assert!(
        unload_text.contains("unload=0"),
        "the unload did not succeed: {unload_text}"
    );

    // After unload, the keys are restored and _zsh_highlight is not retired.
    let after = fixture.directory.join("after");
    run_and_wait(
        &mut shell,
        &after,
        r#"print -r -- "AFTER_R=$(bindkey -M emacs '^R')" "AFTER_END=$(bindkey -M emacs '^[[F')" "AFTER_UP=$(bindkey -M emacs '^[[A')" "AFTER_XH=$(bindkey '^Xh')" "AFTER_HL=${functions[_zsh_highlight]:-none}" END"#,
        "END",
    );
    let after_text = fs::read_to_string(&after).unwrap();

    // No key still reaches module code: none of the module's widgets is bound.
    assert!(
        !after_text.contains("_flazsh_history_picker")
            && !after_text.contains("_flazsh_suggest")
            && !after_text.contains("flazsh-global")
            && !after_text.contains("flazsh-history-complete"),
        "a key still reaches module code after the unload: {after_text}"
    );
    // _zsh_highlight is not left retired: the original is restored.
    assert!(
        !after_text.contains("flazsh-retired"),
        "_zsh_highlight was left retired after the unload: {after_text}"
    );
    assert!(
        after_text.contains("stock-highlight"),
        "_zsh_highlight was not restored to the original: {after_text}"
    );

    // The restored bindings match what was there before the load. The exact stock binding varies
    // by zsh version, so judge the restore against the pre-load value, not a fixed string.
    for (label, pre_label, after_label) in [
        ("^R", "PRE_R", "AFTER_R"),
        ("End", "PRE_END", "AFTER_END"),
        ("Up", "PRE_UP", "AFTER_UP"),
        ("^Xh", "PRE_XH", "AFTER_XH"),
    ] {
        let pre_widget = widget_of(&pre_text, pre_label);
        let after_widget = widget_of(&after_text, after_label);
        assert_eq!(
            pre_widget, after_widget,
            "{label} was not restored to its pre-load binding: pre {pre_widget}, after {after_widget}"
        );
    }
}

/// Extract the widget name from a `LABEL="key" widget` fragment in the test output. The bindkey
/// query prints `"key" widget`, so the widget is the first word after the closing quote. An
/// unbound key prints `undefined-key`.
fn widget_of(text: &str, label: &str) -> String {
    let start = text
        .find(&format!("{label}="))
        .unwrap_or_else(|| panic!("{label} not found in: {text}"));
    let rest = &text[start + label.len() + 1..];
    // Skip the opening quote and the key, then the closing quote: the widget follows.
    let after_open = rest.find('"').map(|i| &rest[i + 1..]).unwrap_or(rest);
    let after_close = after_open
        .find('"')
        .map(|i| &after_open[i + 1..])
        .unwrap_or(after_open);
    after_close
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_owned()
}
