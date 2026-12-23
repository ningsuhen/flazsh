//! Private RW/RO fixtures for the native count-only retained transport.
mod support;

use flazsh::framing::{encode, Frame, Parser};
use flazsh_history::{feedback::Metrics, History};
use flazsh_service::{Mode, Request, Response, Service};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}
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
        let directory = support::scratch_root().join(format!(
            "native-utility-{}-{}",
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
    fn daemon(&self, writable: bool) -> Daemon {
        let child = Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &self.directory)
            .env("FLAZSH_LOCK", self.directory.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &self.database)
            .env(
                "FLAZSH_HISTORY_MODE",
                if writable { "read-write" } else { "read-only" },
            )
            .env("FLAZSH_DIRENV", "")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        support::wait_for_listener(&self.socket, Duration::from_secs(5));
        Daemon(child)
    }
    fn metrics(&self) -> Metrics {
        let (service, ready) = Service::start(&self.database, Mode::ReadOnly).unwrap();
        ready.blocking_recv().unwrap().unwrap();
        let Response::Metrics(metrics) = service
            .try_request(Request::Metrics)
            .unwrap()
            .blocking_recv()
            .unwrap()
            .unwrap()
        else {
            panic!("metrics reply")
        };
        metrics
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if !thread::panicking() {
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
struct Shell {
    child: Child,
    master: File,
    output: Vec<u8>,
}
impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Shell {
    fn start(fixture: &Fixture, socket: &Path) -> Self {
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
        let mut cmd = Command::new("/bin/zsh");
        cmd.args(["-d", "-f", "-i"])
            .current_dir(&fixture.directory)
            .env("TERM", "xterm-256color")
            .env("FLAZSH_SOCKET", socket)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // SAFETY: the pre_exec closure calls only async-signal-safe functions (setsid, ioctl) and allocates nothing.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // SAFETY: the fd was just returned by openpty and has no other owner, so File takes sole ownership.
        let mut shell = Self {
            child: cmd.spawn().unwrap(),
            // SAFETY: the fd was just returned by openpty and has no other owner, so File takes sole ownership.
            master: unsafe { File::from_raw_fd(master) },
            output: Vec::new(),
        };
        let init = fixture.directory.join("init.zsh");
        fs::write(&init,format!(r#"
unset HISTFILE; bindkey -e; PROMPT='UTILITY> '; RPROMPT=
zmodload zsh/files || exit 80
module_path=({} $module_path)
zmodload flazsh || exit 80
_utility_snapshot() {{ flazsh status >| status.next; print -r -- "${{_FLAZSH_UTILITY_PENDING:-0}} ${{_FLAZSH_UTILITY_SEQUENCE:-0}} ${{_FLAZSH_UTILITY_DROPPED:-0}} ${{_FLAZSH_UTILITY_BYTES:-0}} ${{_FLAZSH_UTILITY_TIMER:-0}} ${{_FLAZSH_UTILITY_RECORDED:-0}}" >| snapshot.next; builtin mv -f -- status.next status; builtin mv -f -- snapshot.next snapshot; }}
_utility_eligible() {{ flazsh utility-eligible }}
_utility_episode() {{ flazsh utility-episode 101 1 1 0 0 2 10 1 8 7 1 2 1 }}
_utility_cancelled() {{ flazsh utility-episode 102 1 1 0 0 2 10 1 3 0 1 1 '' }}
_utility_fill() {{ for i in {{1..80}}; do flazsh utility-eligible; done }}
_utility_fork() {{ ( flazsh utility-eligible; print -r -- $? > fork-result ); }}
_utility_unload() {{ zmodload -u flazsh; print -r -- $? > unload-result; }}
_utility_invalid() {{
  flazsh utility-eligible extra
  flazsh utility-episode 01 1 1 0 0 2 10 1 8 7 1 2 1
  flazsh utility-episode 1 1 1 0 0 2 10 1 9 7 1 2 1
  flazsh utility-episode 1 1 1 0 0 2 10 1 8 7 1 2 ''
  flazsh utility-episode 1 1 18446744073709551616 0 0 2 10 1 8 7 1 2 1
  flazsh utility-episode 1 1 1 0 0 2 10 1 0 0 1 0 ''
}}
zle -N _utility_snapshot; zle -N _utility_eligible; zle -N _utility_episode; zle -N _utility_cancelled
zle -N _utility_fill;zle -N _utility_fork;zle -N _utility_unload;zle -N _utility_invalid
bindkey '^B' _utility_snapshot;bindkey '^E' _utility_eligible;bindkey '^A' _utility_episode;bindkey '^K' _utility_cancelled
bindkey '^F' _utility_fill;bindkey '^G' _utility_fork;bindkey '^O' _utility_unload;bindkey '^T' _utility_invalid
print -r -- NATIVE_UTILITY_READY
"#,quote(&fixture.root.join("flazsh-module")))).unwrap();
        shell.send(format!("source {}\r", quote(&init)).as_bytes());
        shell.wait("utility editor active", |s| {
            let Some(start) = s
                .output
                .windows(22)
                .position(|bytes| bytes == b"\r\nNATIVE_UTILITY_READY")
            else {
                return false;
            };
            s.output[start + 22..]
                .windows(8)
                .any(|bytes| bytes == b"\x1b[?2004h")
        });
        shell
    }
    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
    }
    fn read(&mut self) {
        let mut poll = libc::pollfd {
            fd: self.master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the pointer is to one live, initialised pollfd and nfds is 1.
        if unsafe { libc::poll(&mut poll, 1, 10) } > 0 {
            let mut bytes = [0; 8192];
            if let Ok(count) = self.master.read(&mut bytes) {
                self.output.extend_from_slice(&bytes[..count]);
            }
        }
    }
    fn wait(&mut self, label: &str, mut condition: impl FnMut(&mut Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(12);
        while !condition(self) {
            self.read();
            assert!(
                Instant::now() < end,
                "{label}: {}",
                String::from_utf8_lossy(&self.output)
            );
        }
    }
    /// Round trips through the shell's input queue instead of a timed window:
    /// each snapshot proves everything sent earlier was handled, and a timer or
    /// retry spin would have changed the state these tests compare.
    fn settle(&mut self, fixture: &Fixture) {
        for _ in 0..3 {
            self.snapshot(fixture);
        }
    }
    fn snapshot(&mut self, fixture: &Fixture) -> Vec<u64> {
        let path = fixture.directory.join("snapshot");
        let _ = fs::remove_file(&path);
        self.send(&[2]);
        self.wait("snapshot", |_| path.exists());
        fs::read_to_string(path)
            .unwrap()
            .split_whitespace()
            .map(|v| v.parse().unwrap())
            .collect()
    }
    fn drained(&mut self, fixture: &Fixture) {
        self.wait("utility ACKs", |s| s.snapshot(fixture)[0] == 0);
    }
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_utility_repeated_acceptance_retains_negative_key_savings() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon(true);
    let mut shell = Shell::start(&fixture, &fixture.socket);
    shell.send(b"flazsh utility-episode 123 1 1 0 0 2 10 1 1 1 3 2 1\r");
    shell.wait("repeated acceptance accounting", |_| {
        fixture.metrics().shown_episodes == 1
    });
    shell.drained(&fixture);
    let metrics = fixture.metrics();
    assert_eq!(metrics.useful_executed_accepts, 1);
    assert_eq!(metrics.estimated_saved_keys, -4);
    assert_eq!(metrics.correction_actions, 2);
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_utility_persists_counts_validates_admission_and_has_no_idle_timer() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon(true);
    let mut shell = Shell::start(&fixture, &fixture.socket);
    shell.send(&[20]);
    assert_eq!(
        shell.snapshot(&fixture)[1],
        0,
        "invalid values reserve no ID"
    );
    shell.send(&[5, 1, 11]);
    shell.drained(&fixture);
    let metrics = fixture.metrics();
    assert_eq!(metrics.eligible_commands, 1);
    assert_eq!(metrics.shown_episodes, 2);
    assert_eq!(metrics.useful_executed_accepts, 1);
    assert_eq!(metrics.estimated_saved_keys, 4);
    assert_eq!(metrics.correction_actions, 3);
    assert_eq!(metrics.cancelled_episodes, 1);
    let snapshot = shell.snapshot(&fixture);
    assert_eq!(snapshot, vec![0, 3, 0, 0, 0, 3]);
    let status = fs::read_to_string(fixture.directory.join("status")).unwrap();
    shell.settle(&fixture);
    assert_eq!(shell.snapshot(&fixture), snapshot);
    assert_eq!(
        fs::read_to_string(fixture.directory.join("status")).unwrap(),
        status,
        "no idle utility I/O"
    );
    shell.send(&[7]);
    shell.wait("fork guard", |_| {
        // Created before written: wait for the content, not the file.
        fs::read_to_string(fixture.directory.join("fork-result")).is_ok_and(|text| !text.is_empty())
    });
    assert_eq!(
        fs::read_to_string(fixture.directory.join("fork-result")).unwrap(),
        "1\n"
    );
    assert_eq!(shell.snapshot(&fixture), snapshot);
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_utility_overflow_reserves_ids_and_unload_refuses_loss() {
    let fixture = Fixture::new();
    let mut shell = Shell::start(&fixture, &fixture.socket);
    shell.send(&[6]);
    shell.wait("bounded queue", |s| {
        s.snapshot(&fixture).get(1) == Some(&80)
    });
    let snapshot = shell.snapshot(&fixture);
    assert_eq!(&snapshot[..3], &[64, 80, 16]);
    assert!(snapshot[3] > 0 && snapshot[3] <= 65536);
    assert_eq!(snapshot[4], 1);
    shell.send(&[15]);
    shell.wait("unload refused", |_| {
        fixture.directory.join("unload-result").exists()
    });
    assert_eq!(
        fs::read_to_string(fixture.directory.join("unload-result")).unwrap(),
        "1\n"
    );
    let _daemon = fixture.daemon(true);
    shell.drained(&fixture);
    assert_eq!(fixture.metrics().eligible_commands, 64);
    assert_eq!(shell.snapshot(&fixture), vec![0, 80, 16, 0, 0, 64]);
    shell.send(&[5]);
    shell.drained(&fixture);
    assert_eq!(
        shell.snapshot(&fixture)[5],
        81,
        "dropped IDs are never reused"
    );
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_utility_readonly_retains_without_retry_spin() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon(false);
    let mut shell = Shell::start(&fixture, &fixture.socket);
    shell.send(&[5]);
    shell.wait("readonly capability", |s| {
        let x = s.snapshot(&fixture);
        x[0] == 1 && x[4] == 0
    });
    let snapshot = shell.snapshot(&fixture);
    let status = fs::read_to_string(fixture.directory.join("status")).unwrap();
    shell.settle(&fixture);
    assert_eq!(shell.snapshot(&fixture), snapshot);
    assert_eq!(
        fs::read_to_string(fixture.directory.join("status")).unwrap(),
        status
    );
    assert_eq!(fixture.metrics().eligible_commands, 0);
    drop(daemon);
    let _daemon = fixture.daemon(true);
    shell.send(b"flazsh reconnect\r");
    shell.drained(&fixture);
    assert_eq!(fixture.metrics().eligible_commands, 1);
}

struct Proxy {
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
    events: Arc<Mutex<Vec<Frame>>>,
    thread: Option<thread::JoinHandle<()>>,
    socket: PathBuf,
}
impl Proxy {
    fn start(fixture: &Fixture) -> Self {
        let socket = fixture.directory.join("utility-proxy.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let events = Arc::new(Mutex::new(Vec::new()));
        let (stop_thread, dropped_thread, events_thread) =
            (Arc::clone(&stop), Arc::clone(&dropped), Arc::clone(&events));
        let daemon = fixture.socket.clone();
        let thread = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                let (mut client, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => panic!("proxy accept: {error}"),
                };
                let Ok(mut server) = UnixStream::connect(&daemon) else {
                    continue;
                };
                client
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                server
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let (mut incoming, mut outgoing) = (Parser::new(8192), Parser::new(8192));
                'connection: while !stop_thread.load(Ordering::Relaxed) {
                    let mut fds = [
                        libc::pollfd {
                            fd: client.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: server.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    // SAFETY: the pointer is to a live array of two initialised pollfd structs and nfds is 2.
                    if unsafe { libc::poll(fds.as_mut_ptr(), 2, 20) } <= 0 {
                        continue;
                    }
                    for (index, fd) in fds.iter().enumerate() {
                        if fd.revents == 0 {
                            continue;
                        }
                        let mut bytes = [0; 16384];
                        let result = if index == 0 {
                            client.read(&mut bytes)
                        } else {
                            server.read(&mut bytes)
                        };
                        let Ok(count) = result else { break 'connection };
                        if count == 0 {
                            break 'connection;
                        }
                        if index == 0 {
                            incoming
                                .feed(&bytes[..count], |frame| {
                                    if frame.op.starts_with("UTILITY_") {
                                        events_thread.lock().unwrap().push(frame.clone());
                                    }
                                })
                                .unwrap();
                            if server.write_all(&bytes[..count]).is_err() {
                                break 'connection;
                            }
                        } else {
                            let mut responses = Vec::new();
                            outgoing
                                .feed(&bytes[..count], |frame| responses.push(frame.clone()))
                                .unwrap();
                            for response in responses {
                                if response.op == "UTILITY_RECORDED"
                                    && !dropped_thread.load(Ordering::Relaxed)
                                {
                                    for changed in 0..3 {
                                        let mut wrong = response.clone();
                                        if changed == 0 {
                                            wrong.reqid += 100;
                                        } else if changed == 1 {
                                            wrong.fields[0] = vec![b'f'; 32];
                                        } else {
                                            wrong.fields[4] = b"999".to_vec();
                                        }
                                        let mut encoded = Vec::new();
                                        encode(
                                            &mut encoded,
                                            wrong.reqid,
                                            &wrong.op,
                                            &wrong
                                                .fields
                                                .iter()
                                                .map(Vec::as_slice)
                                                .collect::<Vec<_>>(),
                                        );
                                        let _ = client.write_all(&encoded);
                                    }
                                    dropped_thread.store(true, Ordering::Relaxed);
                                    break 'connection;
                                }
                                let mut encoded = Vec::new();
                                encode(
                                    &mut encoded,
                                    response.reqid,
                                    &response.op,
                                    &response
                                        .fields
                                        .iter()
                                        .map(Vec::as_slice)
                                        .collect::<Vec<_>>(),
                                );
                                if client.write_all(&encoded).is_err() {
                                    break 'connection;
                                }
                            }
                        }
                    }
                }
            }
        });
        Self {
            stop,
            dropped,
            events,
            thread: Some(thread),
            socket,
        }
    }
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_utility_lost_ack_replays_exactly_after_restart_and_rejects_false_acks() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon(true);
    let proxy = Proxy::start(&fixture);
    let mut shell = Shell::start(&fixture, &proxy.socket);
    shell.send(&[1]);
    shell.wait("persisted ACK deliberately lost", |_| {
        proxy.dropped.load(Ordering::Relaxed)
    });
    assert_eq!(fixture.metrics().shown_episodes, 1);
    assert_eq!(
        shell.snapshot(&fixture)[0],
        1,
        "false ACKs must not drop retention"
    );
    drop(daemon);
    let _daemon = fixture.daemon(true);
    shell.drained(&fixture);
    assert_eq!(
        fixture.metrics().shown_episodes,
        1,
        "exact replay is idempotent across daemon restart"
    );
    let events = proxy.events.lock().unwrap();
    assert!(events.len() >= 2);
    assert_eq!(events[0].fields.len(), 18);
    assert_eq!(events[0].fields, events[1].fields);
    assert_ne!(events[0].reqid, events[1].reqid);
    assert_eq!(shell.snapshot(&fixture), vec![0, 1, 0, 0, 0, 1]);
}
