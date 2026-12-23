//! Editor hardening regressions through a real PTY, temp daemon, temp socket and temp HOME.
//! Asserts through BUFFER/POSTDISPLAY/CURSOR dumped by a widget bound to ^X^B.
//! Run: `cargo build -p flazsh-ctl && cargo test -p flazsh --test hardening_editor -- --ignored --test-threads=1`
//! CI runs the ghost and Tab tests on Linux (hot-path-forks job) and on macOS (macos-smoke.yml).
//! Fixture commands are aliased because a ghost needs a command the shell knows.
//! (needs flazsh-module/flazsh.so; picker tests need target/debug/flazsh-ctl and skip loudly without it).
mod support;

use flazsh_history::{Event, EventKind, History};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const LONG: Duration = Duration::from_secs(8);

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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
    fn start(dir: &Path, socket: &Path) -> Self {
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
            .current_dir(dir)
            .env("HOME", dir)
            .env("ZDOTDIR", dir)
            .env("TERM", "xterm-256color")
            .env("FLAZSH_SOCKET", socket)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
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
    /// Plain text of everything read since the last `clear`, ANSI sequences removed.
    fn text(&self) -> String {
        let raw = String::from_utf8_lossy(&self.output);
        let mut out = String::new();
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for d in chars.by_ref() {
                        if ('@'..='~').contains(&d) {
                            break;
                        }
                    }
                } else {
                    chars.next();
                }
            } else if c != '\r' {
                out.push(c);
            }
        }
        out
    }
    fn wait_for(&mut self, what: &str, mut done: impl FnMut(&Shell) -> bool) {
        let deadline = Instant::now() + LONG;
        while Instant::now() < deadline {
            self.read();
            if done(self) {
                return;
            }
        }
        panic!("timeout waiting for {what}; screen: {:?}", self.text());
    }
    fn wait(&mut self, text: &str) {
        self.wait_for(text, |s| s.text().contains(text));
    }
    /// Dump (BUFFER, POSTDISPLAY, CURSOR) via ^X^B.
    fn capture(&mut self, dir: &Path) -> (String, String, usize) {
        let marker = dir.join("cursor");
        let _ = fs::remove_file(&marker);
        self.send(&[24, 2]);
        let deadline = Instant::now() + LONG;
        while Instant::now() < deadline {
            self.read();
            if marker.is_file() {
                let cursor = fs::read_to_string(&marker).unwrap();
                if let Ok(cursor) = cursor.trim().parse() {
                    return (
                        fs::read_to_string(dir.join("buffer")).unwrap(),
                        fs::read_to_string(dir.join("ghost")).unwrap(),
                        cursor,
                    );
                }
            }
        }
        panic!("capture missing: {:?}", self.text());
    }
    /// Poll captures until `ok`; panic with the last view on timeout.
    fn settle(
        &mut self,
        dir: &Path,
        what: &str,
        mut ok: impl FnMut(&(String, String, usize)) -> bool,
    ) -> (String, String, usize) {
        let deadline = Instant::now() + LONG;
        loop {
            let view = self.capture(dir);
            if ok(&view) {
                return view;
            }
            assert!(Instant::now() < deadline, "{what}: last view {view:?}");
        }
    }
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

struct Row {
    session: &'static str,
    command: &'static str,
    directory: String,
}
/// Rows are written oldest to newest.
fn seed(db: &Path, rows: &[Row]) {
    let mut history = History::open(db).unwrap();
    let now = now_ms();
    let mut events = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let sequence = i as u64 * 2 + 1;
        events.push(Event {
            session: row.session.into(),
            sequence,
            kind: EventKind::Begin {
                command: row.command.as_bytes().to_vec(),
                host: b"fixture".to_vec(),
                directory: row.directory.as_bytes().to_vec(),
                started: now - 100_000 + i as i64 * 1000,
            },
        });
        events.push(Event {
            session: row.session.into(),
            sequence: sequence + 1,
            kind: EventKind::End {
                begin_sequence: sequence,
                exit_status: 0,
                finished: now - 99_000 + i as i64 * 1000,
            },
        });
    }
    history.commit(&events).unwrap();
}

struct Env {
    root: PathBuf,
    dir: PathBuf,
    db: PathBuf,
    socket: PathBuf,
    /// Short TMPDIR holding the socket (sun_path is limited to 104 bytes).
    sock_dir: PathBuf,
}
impl Env {
    fn new(name: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_owned();
        assert!(
            root.join("flazsh-module/flazsh.so").is_file(),
            "build flazsh-module first"
        );
        let dir = root
            .join(".tmp")
            .join(format!("hardening-editor-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock_dir = std::env::temp_dir().join(format!("fh-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&sock_dir);
        fs::create_dir_all(&sock_dir).unwrap();
        // SAFETY: getuid has no preconditions and cannot fail.
        let socket = sock_dir.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
        Self {
            sock_dir,
            db: dir.join("history.db"),
            root,
            dir,
            socket,
        }
    }
    fn daemon(&self) -> Daemon {
        if !self.db.exists() {
            seed(&self.db, &[]);
        }
        let daemon = Daemon(
            Command::new(env!("CARGO_BIN_EXE_flazsh"))
                .env("TMPDIR", &self.sock_dir)
                .env("FLAZSH_LOCK", self.sock_dir.join("daemon.lock"))
                // Pinned, so an inherited FLAZSH_SOCKET never points this daemon at a live one.
                .env("FLAZSH_SOCKET", &self.socket)
                .env("FLAZSH_HISTORY_DB", &self.db)
                .env("FLAZSH_HISTORY_MODE", "read-only")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        support::wait_for_listener(&self.socket, LONG);
        daemon
    }
    /// Shell with native module, suggestions, history picker and a capture widget.
    fn shell(&self, vi: bool, extra: &str) -> Shell {
        let flazsh_ctl = self.root.join("target/debug/flazsh-ctl");
        let maps = if vi { "viins vicmd" } else { "emacs" };
        let binds: String = maps
            .split(' ')
            .map(|m| format!("bindkey -M {m} '^X^B' _native_capture\n"))
            .collect();
        let init = self.dir.join("init.zsh");
        fs::write(
            &init,
            format!(
                "HISTFILE={}\nSAVEHIST=0\n{}\nmodule_path=({} $module_path)\nzmodload flazsh || exit 80\nsource {}\nsource {}\nFLAZSH_CTL={}\n_FLAZSH_SESSION=s1\nPROMPT='NATIVE> '; RPROMPT=\n_native_precmd() {{ flazsh prompt 0; }}\nprecmd_functions=(_native_precmd)\n_native_capture() {{ print -rn -- \"$BUFFER\" >| {}; print -rn -- \"$POSTDISPLAY\" >| {}; print -r -- \"$CURSOR\" >| {}; }}\nzle -N _native_capture\n{}{}\nprint -r -- NATIVE_READY\n",
                quote(&self.dir.join("shell-history")),
                if vi { "bindkey -v; KEYTIMEOUT=5" } else { "bindkey -e" },
                quote(&self.root.join("flazsh-module")),
                quote(&self.root.join("flazsh-module/suggestions.zsh")),
                quote(&self.root.join("flazsh-module/history.zsh")),
                quote(&flazsh_ctl),
                quote(&self.dir.join("buffer")),
                quote(&self.dir.join("ghost")),
                quote(&self.dir.join("cursor")),
                binds,
                extra
            ),
        )
        .unwrap();
        let mut shell = Shell::start(&self.dir, &self.socket);
        shell.send(format!("source {}\r", quote(&init)).as_bytes());
        shell.wait("\nNATIVE_READY\n");
        // Cooked-mode input (e.g. ^R) is swallowed until ZLE owns the tty.
        shell.wait("NATIVE> ");
        shell.output.clear();
        shell
    }
    fn dirstr(&self) -> String {
        self.dir.to_string_lossy().into_owned()
    }
}
impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
        let _ = fs::remove_dir_all(&self.sock_dir);
    }
}

const SUGGESTIONS: [&str; 3] = ["hardalpha --one", "hardalpha --two", "hardbeta : ran"];
fn suggestion_rows(env: &Env) -> Vec<Row> {
    SUGGESTIONS
        .iter()
        .map(|command| Row {
            session: "s1",
            command,
            directory: env.dirstr(),
        })
        .collect()
}
fn consistent(view: &(String, String, usize)) -> bool {
    view.1.is_empty() || SUGGESTIONS.contains(&format!("{}{}", view.0, view.1).as_str())
}

#[test]
#[ignore = "requires built native zsh module; run after make -C flazsh-module"]
fn autosuggestion_lifecycle_edit_accept_enter() {
    let env = Env::new("suggest");
    seed(&env.db, &suggestion_rows(&env));
    let _daemon = env.daemon();
    let mut shell = env.shell(false, "alias hardalpha=true hardbeta=true\n");
    shell.send(b"hardal");
    let view = shell.settle(&env.dir, "ghost appears", |v| {
        v.0 == "hardal" && !v.1.is_empty()
    });
    assert!(consistent(&view), "{view:?}");
    // Diverging char clears it; backspace restores a consistent one.
    shell.send(b"x");
    shell.settle(&env.dir, "diverge clears", |v| {
        v.0 == "hardalx" && v.1.is_empty()
    });
    shell.send(b"\x7f");
    shell.settle(&env.dir, "backspace restores", |v| {
        v.0 == "hardal" && !v.1.is_empty()
    });
    // Backspace past the whole typed prefix leaves no ghost on an empty line.
    shell.send(&[0x7f; 6]);
    shell.settle(&env.dir, "empty line no ghost", |v| {
        v.0.is_empty() && v.1.is_empty()
    });
    // Right arrow accepts into BUFFER; no ghost left, nothing executed.
    shell.send(b"hardb");
    shell.settle(&env.dir, "beta ghost", |v| {
        v.0 == "hardb" && v.1 == "eta : ran"
    });
    shell.send(b"\x1b[C");
    let view = shell.settle(&env.dir, "accepted", |v| v.0 == "hardbeta : ran");
    assert!(
        view.1.is_empty() && view.2 == view.0.chars().count(),
        "{view:?}"
    );
    shell.send(&[0x15]);
    // End accepts too.
    shell.send(b"hardbe");
    shell.settle(&env.dir, "ghost again", |v| {
        v.0 == "hardbe" && !v.1.is_empty()
    });
    shell.send(b"\x1b[F");
    shell.settle(&env.dir, "End accepted", |v| {
        v.0 == "hardbeta : ran" && v.1.is_empty()
    });
    // Application cursor mode (smkx) sends Right as ^[OC; it accepts too.
    shell.send(&[0x15]);
    shell.send(b"hardb");
    shell.settle(&env.dir, "app-mode ghost", |v| {
        v.0 == "hardb" && v.1 == "eta : ran"
    });
    shell.send(b"\x1bOC");
    let view = shell.settle(&env.dir, "app-mode accepted", |v| {
        v.0 == "hardbeta : ran" && v.1.is_empty()
    });
    assert!(view.2 == view.0.chars().count(), "{view:?}");
    // Enter executes (a harmless `:` command) and the next prompt is empty.
    shell.output.clear();
    shell.send(b"\r");
    shell.wait("NATIVE> ");
    let view = shell.settle(&env.dir, "next prompt empty", |v| v.0.is_empty());
    assert!(view.1.is_empty() && view.2 == 0, "{view:?}");
}

#[test]
#[ignore = "requires built native zsh module; run after make -C flazsh-module"]
fn tab_menu_opens_and_tab_and_shift_tab_move_through_it() {
    let env = Env::new("tabmenu");
    // A history row makes a ghost visible while Tab is pressed: Tab must still complete.
    seed(
        &env.db,
        &[Row {
            session: "s1",
            command: "ls aa1 tail",
            directory: env.dirstr(),
        }],
    );
    for name in ["aa1", "aa2", "aa3"] {
        fs::write(env.dir.join(name), b"").unwrap();
    }
    let _daemon = env.daemon();
    let dump = env.dir.join("zcompdump");
    let extra = format!(
        "autoload -Uz compinit && compinit -u -d {}\nsetopt menu_complete\nbindkey '^[[Z' reverse-menu-complete\nzstyle ':completion:*' menu select\nzstyle ':completion:*' list-colors ''\n",
        quote(&dump)
    );
    let mut shell = env.shell(false, &extra);
    // Each step starts on a fresh line: the capture key leaves the menu.
    let step = |shell: &mut Shell, keys: &[u8], want: &str| {
        shell.send(&[0x15]);
        shell.send(b"ls aa");
        shell.settle(&env.dir, "typed prefix", |v| v.0 == "ls aa");
        shell.send(keys);
        // One capture only: a second ^X^B would itself move the menu.
        let view = shell.capture(&env.dir);
        assert_eq!(view.0, want, "after {keys:?}: {view:?}");
        assert_eq!(view.2, want.len(), "cursor after {keys:?}: {view:?}");
    };
    step(&mut shell, b"\t", "ls aa1 ");
    step(&mut shell, b"\t\t", "ls aa2 ");
    step(&mut shell, b"\t\t\t", "ls aa3 ");
    step(&mut shell, b"\t\t\x1b[Z", "ls aa1 ");
    step(&mut shell, b"\x1b[Z", "ls aa3 ");
}

#[test]
#[ignore = "requires built native zsh module; run after make -C flazsh-module"]
fn autosuggestion_survives_daemon_restart_and_never_stale() {
    let env = Env::new("restart");
    seed(&env.db, &suggestion_rows(&env));
    let daemon = env.daemon();
    let mut shell = env.shell(false, "alias hardalpha=true hardbeta=true\n");
    shell.send(b"hardal");
    shell.settle(&env.dir, "ghost before restart", |v| {
        v.0 == "hardal" && !v.1.is_empty()
    });
    shell.send(&[0x15]);
    shell.settle(&env.dir, "cleared", |v| v.0.is_empty());
    // Daemon gone: typing stays responsive, never hangs, and any ghost is still consistent.
    drop(daemon);
    shell.send(b"hardal");
    let view = shell.settle(&env.dir, "typing with daemon down", |v| v.0 == "hardal");
    assert!(consistent(&view), "{view:?}");
    shell.send(&[0x15]);
    shell.settle(&env.dir, "cleared", |v| v.0.is_empty() && v.1.is_empty());
    // Replacement daemon on the same socket and db: the ghost returns.
    let _daemon = env.daemon();
    shell.send(b"hardal");
    let deadline = Instant::now() + LONG;
    loop {
        let view = shell.capture(&env.dir);
        if view.0 == "hardal" && !view.1.is_empty() {
            assert!(consistent(&view), "{view:?}");
            break;
        }
        assert!(Instant::now() < deadline, "ghost never returned: {view:?}");
        // Edit to force a fresh suggestion request without relying on elapsed time.
        shell.send(b"\x7fl");
    }
    // Latest-only: type char by char with no waiting, every sample is consistent.
    shell.send(&[0x15]);
    shell.settle(&env.dir, "cleared", |v| v.0.is_empty());
    for byte in b"hardalpha --tw" {
        shell.send(&[*byte]);
        let view = shell.capture(&env.dir);
        assert!(consistent(&view), "stale ghost mid-typing: {view:?}");
    }
    let view = shell.settle(&env.dir, "final ghost", |v| {
        v.0 == "hardalpha --tw" && !v.1.is_empty()
    });
    assert_eq!(view.1, "o");
    // Burst without captures in between: final state matches final buffer.
    shell.send(&[0x15]);
    shell.settle(&env.dir, "cleared", |v| v.0.is_empty());
    for byte in b"hardalpha --on" {
        shell.send(&[*byte]);
    }
    let view = shell.settle(&env.dir, "burst final ghost", |v| {
        v.0 == "hardalpha --on" && !v.1.is_empty()
    });
    assert_eq!(view.1, "e");
}

fn ctl_or_skip(env: &Env) -> bool {
    let ctl = env.root.join("target/debug/flazsh-ctl");
    if !ctl.is_file() {
        eprintln!(
            "SKIP: {} missing; run `cargo build -p flazsh-ctl`",
            ctl.display()
        );
        return false;
    }
    true
}
fn picker_rows(env: &Env) -> Vec<Row> {
    let elsewhere = env.dirstr() + "/elsewhere";
    vec![
        Row {
            session: "s2",
            command: "touch pk-gamma-other",
            directory: elsewhere.clone(),
        },
        Row {
            session: "s1",
            command: "touch pk-beta-session",
            directory: elsewhere,
        },
        Row {
            session: "s1",
            command: "touch pk-alpha-one",
            directory: env.dirstr(),
        },
        Row {
            session: "s1",
            command: "touch pk-alpha-two",
            directory: env.dirstr(),
        },
    ]
}
/// Latest drawn frame text: from the last header to the end.
fn frame(shell: &Shell) -> String {
    let text = shell.text();
    text.rfind("F1 Session")
        .map(|i| {
            let start = if text[..i].ends_with('[') { i - 1 } else { i };
            text[start..].to_string()
        })
        .unwrap_or_default()
}

#[test]
#[ignore = "requires built native zsh module and target/debug/flazsh-ctl (cargo build -p flazsh-ctl)"]
fn ctrl_r_picker_filter_select_enter_esc_and_scopes() {
    let env = Env::new("picker");
    if !ctl_or_skip(&env) {
        return;
    }
    seed(&env.db, &picker_rows(&env));
    let _daemon = env.daemon();
    let mut shell = env.shell(false, "");
    // Open: default Directory scope shows only this directory's rows.
    shell.send(&[0x12]);
    shell.wait_for("directory rows", |s| {
        let f = frame(s);
        f.contains("[F2 Directory]") && f.contains("pk-alpha-two") && f.contains("pk-alpha-one")
    });
    assert!(!frame(&shell).contains("pk-beta-session"));
    // F3 widens to all history; F2 narrows back; F1 uses the shell session (s1).
    shell.send(b"\x1bOR");
    shell.wait_for("all history", |s| {
        let f = frame(s);
        f.contains("[F3 All]") && f.contains("pk-gamma-other") && f.contains("pk-beta-session")
    });
    shell.send(b"\x1bOP");
    shell.wait_for("session scope", |s| {
        let f = frame(s);
        // The picker repaints only changed rows, so assert on the header count.
        f.contains("[F1 Session]") && f.contains("3 matches")
    });
    shell.send(b"\x1bOQ");
    shell.wait_for("directory scope", |s| {
        let f = frame(s);
        f.contains("[F2 Directory]") && f.contains("2 matches")
    });
    // Filter narrows the list.
    shell.send(b"two");
    shell.wait_for("filtered", |s| {
        let f = frame(s);
        f.contains("1 match")
    });
    // Enter puts it in BUFFER, never executes.
    shell.output.clear();
    shell.send(b"\r");
    shell.wait("NATIVE> ");
    let view = shell.settle(&env.dir, "enter fills buffer", |v| !v.0.is_empty());
    assert_eq!(view.0, "touch pk-alpha-two");
    assert_eq!(view.2, view.0.chars().count());
    shell.send(&[0x15]);
    shell.settle(&env.dir, "cleared", |v| v.0.is_empty());
    // Arrow selection: first row is the newest; Down moves to the older one.
    let mut picks = Vec::new();
    for down in [false, true] {
        shell.send(&[0x12]);
        shell.wait_for("rows", |s| {
            let f = frame(s);
            f.contains("pk-alpha-two") && f.contains("pk-alpha-one")
        });
        shell.send(b"alpha");
        shell.wait_for("filter drawn", |s| frame(s).contains("alpha"));
        // Selection redraws asynchronously; give the filtered page time to land.
        shell.wait_for("filtered rows", |s| {
            let f = frame(s);
            f.contains("pk-alpha-two") && f.contains("pk-alpha-one") && !f.contains("pk-beta")
        });
        if down {
            shell.send(b"\x1b[B");
        }
        shell.output.clear();
        shell.send(b"\r");
        shell.wait("NATIVE> ");
        picks.push(shell.settle(&env.dir, "picked", |v| !v.0.is_empty()).0);
        shell.send(&[0x15]);
        shell.settle(&env.dir, "cleared", |v| v.0.is_empty());
    }
    assert_ne!(
        picks[0], picks[1],
        "Down must change the selection: {picks:?}"
    );
    assert!(picks.iter().all(|p| p.starts_with("touch pk-alpha-")));
    assert!(
        !env.dir.join("pk-alpha-one").exists() && !env.dir.join("pk-alpha-two").exists(),
        "picker must never execute the selection"
    );
    // Esc restores the pre-existing BUFFER and cursor.
    shell.send(b"ab cd");
    shell.send(b"\x1b[D\x1b[D\x1b[D");
    let before = shell.settle(&env.dir, "pre-state", |v| v.0 == "ab cd" && v.2 == 2);
    shell.send(&[0x12]);
    shell.wait_for("picker open", |s| frame(s).contains("[F2 Directory]"));
    shell.output.clear();
    shell.send(b"\x1b");
    shell.wait("NATIVE> ");
    let after = shell.capture(&env.dir);
    assert_eq!((after.0, after.2), (before.0, before.2));
}

#[test]
#[ignore = "requires built native zsh module; run after make -C flazsh-module"]
fn vi_mode_keys_do_not_corrupt_buffer_or_cursor() {
    let env = Env::new("vi");
    let _daemon = env.daemon();
    let mut shell = env.shell(true, "");
    shell.send(b"hello world");
    shell.settle(&env.dir, "typed", |v| v.0 == "hello world");
    let steps: &[(&[u8], &str, usize)] = &[
        (b"\x1b", "hello world", 10), // ESC moves left one
        (b"0", "hello world", 0),
        (b"w", "hello world", 6),
        (b"$", "hello world", 10),
        (b"b", "hello world", 6),
        (b"h", "hello world", 5),
        (b"l", "hello world", 6),
        (b"x", "hello orld", 6),
        (b"iX", "hello Xorld", 7),
        (b"\x1b", "hello Xorld", 6),
        (b"a", "hello Xorld", 7),
        (b"Y\x1b", "hello XYorld", 7),
        (b"A", "hello XYorld", 12),
        (b"!\x1b", "hello XYorld!", 12),
    ];
    for (keys, buffer, cursor) in steps {
        shell.send(keys);
        shell.settle(&env.dir, &format!("after {keys:?}"), |v| {
            v.0 == *buffer && v.2 == *cursor
        });
    }
    // Shell still executes and the line is intact semantically after ESC `0` `x`.
    shell.send(b"\x1b0x");
    shell.settle(&env.dir, "x at 0", |v| v.0 == "ello XYorld!" && v.2 == 0);
}

#[test]
#[ignore = "requires built native zsh module; run after make -C flazsh-module"]
fn bracketed_paste_inserts_literally_without_executing() {
    let env = Env::new("paste");
    let _daemon = env.daemon();
    let mut shell = env.shell(false, "");
    let pasted = "line1 'q' \"d\" $HOME `x` \\\ntouch PASTE_SENTINEL ;|&<> \u{3c0}\ttab";
    let mut bytes = b"\x1b[200~".to_vec();
    bytes.extend_from_slice(pasted.as_bytes());
    bytes.extend_from_slice(b"\x1b[201~");
    shell.send(&bytes);
    let view = shell.settle(&env.dir, "paste landed", |v| {
        v.0.chars().count() >= pasted.chars().count()
    });
    assert_eq!(view.0, pasted);
    assert_eq!(view.2, pasted.chars().count());
    assert!(!env.dir.join("PASTE_SENTINEL").exists(), "paste executed");
    // Still editable afterwards.
    shell.send(b"Z");
    shell.settle(&env.dir, "edit after paste", |v| {
        v.0 == format!("{pasted}Z")
    });
    assert!(!env.dir.join("PASTE_SENTINEL").exists());
}

#[test]
#[ignore = "requires built native zsh module; run after make -C flazsh-module"]
fn terminal_resize_keeps_buffer_and_cursor() {
    let env = Env::new("resize");
    let _daemon = env.daemon();
    let mut shell = env.shell(false, "");
    let long: String = (0..30).map(|i| format!("word{i:02} ")).collect();
    shell.send(long.as_bytes());
    shell.settle(&env.dir, "typed", |v| v.0 == long);
    shell.send(b"\x1b[D\x1b[D\x1b[D");
    let before = shell.settle(&env.dir, "moved", |v| v.2 == long.chars().count() - 3);
    let fd = shell.master.as_ref().unwrap().as_raw_fd();
    let pid = shell.child.id() as libc::pid_t;
    for (rows, cols) in [(20u16, 40u16), (40, 200), (10, 20)] {
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: fd is a live pty master and the pointer is to an initialised winsize that outlives the call.
        assert_eq!(
            // SAFETY: fd is a live pty master and the pointer is to an initialised winsize that outlives the call.
            unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as libc::c_ulong, &size) },
            0
        );
        // SAFETY: kill takes plain integers; the pid is a process this test spawned.
        unsafe { libc::kill(pid, libc::SIGWINCH) };
        let after = shell.capture(&env.dir);
        assert_eq!(
            (&after.0, after.2),
            (&before.0, before.2),
            "after {cols}x{rows}"
        );
    }
    shell.send(b"Q");
    shell.settle(&env.dir, "responsive", |v| {
        v.2 == before.2 + 1 && v.0.contains("Q")
    });
}

/// zle does not look at an interrupt that lands while a watch handler runs until a key arrives, and
/// that key is lost with the line. The module's handler must give the line up by itself.
#[test]
#[ignore = "requires built native zsh module; run after make -C flazsh-module"]
fn ctrl_c_during_a_reply_handler_gives_up_the_line_at_once() {
    let env = Env::new("held-interrupt");
    let _daemon = env.daemon();
    // A fifo fires the module's own reply handler, so ^C can be sent while its widget is running.
    let extra = r#"mkfifo gate; exec {gate}<>gate; zmodload zsh/zselect
_slow_apply() { if zselect -t 0 -r $gate; then local line; read -u $gate line; print -r -- in >| entered; zselect -t 500; else _flazsh_fd_apply; fi }
zle -N _flazsh_fd_apply _slow_apply; zle -F $gate _flazsh_fd
_count_prompt() { print -r -- p >> prompts }; precmd_functions+=(_count_prompt)"#;
    let mut shell = env.shell(false, extra);
    let prompts = || {
        fs::read_to_string(env.dir.join("prompts"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    shell.send(b"abc");
    shell.settle(&env.dir, "typed", |v| v.0 == "abc");
    let before = prompts();
    fs::write(env.dir.join("gate"), "go\n").unwrap();
    shell.wait_for("the handler to start", |_| env.dir.join("entered").exists());
    shell.send(&[3]);
    shell.wait_for("a new prompt with no further key", |_| prompts() > before);
    shell.send(b"x");
    shell.settle(&env.dir, "the next key kept", |v| v.0 == "x");
}
