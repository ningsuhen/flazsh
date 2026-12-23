//! Requires `make -C flazsh-module ...`; uses an isolated controlling PTY.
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

struct Process(Child);
impl Drop for Process {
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
        let mut command = if std::env::var_os("FLAZSH_TEST_COMPILED_PROFILE").is_some() {
            let policy = directory.join("read-only-home.sb");
            let literal = |path: &Path| {
                path.to_string_lossy()
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
            };
            fs::write(&policy, format!("(version 1)\n(allow default)\n(deny file-write* (subpath \"{}\"))\n(allow file-write* (subpath \"{}\"))\n(deny process-exec (literal \"/usr/bin/ssh-agent\") (literal \"/usr/bin/ssh-add\"))\n", literal(&PathBuf::from(std::env::var_os("HOME").unwrap())), literal(directory))).unwrap();
            let mut command = Command::new("/usr/bin/sandbox-exec");
            command.arg("-f").arg(policy).arg("/bin/zsh");
            command
        } else {
            Command::new("/bin/zsh")
        };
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
    fn capture(&mut self, directory: &Path) -> (String, String, usize) {
        let marker = directory.join("cursor");
        let _ = fs::remove_file(&marker);
        self.send(&[24, 2]);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            self.read();
            // The shell creates the file before it writes it: poll until the cursor parses.
            let cursor = fs::read_to_string(&marker).ok();
            if let Some(cursor) = cursor.and_then(|text| text.trim().parse().ok()) {
                return (
                    fs::read_to_string(directory.join("buffer")).unwrap(),
                    fs::read_to_string(directory.join("ghost")).unwrap(),
                    cursor,
                );
            }
        }
        panic!("capture missing: {}", String::from_utf8_lossy(&self.output));
    }
}
impl support::Terminal for Shell {
    fn keys(&mut self, bytes: &[u8]) {
        self.send(bytes);
    }
    fn seen(&self) -> &[u8] {
        &self.output
    }
    fn read_more(&mut self) {
        self.read();
    }
}
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

#[test]
#[ignore = "requires built native zsh module; run after make -C flazsh-module"]
fn native_contextual_typing_acceptance_and_unicode_cursor() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned();
    assert!(root.join("flazsh-module/flazsh.so").is_file());
    let directory = support::scratch_root().join(format!("editor-{}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("history.db");
    let mut history = History::open(&path).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mut events = Vec::new();
    for i in 0..20 {
        let sequence = i * 2 + 1;
        let command = if i == 19 {
            b"clear ; cat /var/folders/oneoff/magenta.txt".to_vec()
        } else {
            b"clear".to_vec()
        };
        events.push(Event {
            session: "fixture".into(),
            sequence,
            kind: EventKind::Begin {
                command,
                host: b"fixture".to_vec(),
                directory: directory.to_string_lossy().as_bytes().to_vec(),
                started: now - 20_000 + i as i64 * 1000,
            },
        });
        events.push(Event {
            session: "fixture".into(),
            sequence: sequence + 1,
            kind: EventKind::End {
                begin_sequence: sequence,
                exit_status: 0,
                finished: now - 19_000 + i as i64 * 1000,
            },
        });
    }
    history.commit(&events).unwrap();
    drop(history);
    // SAFETY: getuid has no preconditions and cannot fail.
    let socket = directory.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
    let daemon = Process(
        Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &directory)
            .env("FLAZSH_LOCK", directory.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &path)
            .env("FLAZSH_HISTORY_MODE", "read-only")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    support::wait_for_listener(&socket, Duration::from_secs(3));
    let init = directory.join("editor-init.zsh");
    fs::write(&init,format!("HISTFILE={}\nSAVEHIST=0\nbindkey -e\nmodule_path=({} $module_path)\nzmodload flazsh || exit 80\nsource {}\nPROMPT='NATIVE> '; RPROMPT=\n_native_precmd() {{ flazsh prompt 0; }}\nprecmd_functions=(_native_precmd)\n_native_capture() {{ print -rn -- \"$BUFFER\" >| {}; print -rn -- \"$POSTDISPLAY\" >| {}; print -r -- \"$CURSOR\" >| {}; }}\nzle -N _native_capture\nbindkey '^X^B' _native_capture\nprint -r -- NATIVE_READY\n",quote(&directory.join("shell-history")),quote(&root.join("flazsh-module")),quote(&root.join("flazsh-module/suggestions.zsh")),quote(&directory.join("buffer")),quote(&directory.join("ghost")),quote(&directory.join("cursor")))).unwrap();
    if let Some(profile) = std::env::var_os("FLAZSH_TEST_COMPILED_PROFILE") {
        let profile = PathBuf::from(profile);
        assert!(
            profile.is_file(),
            "compile the opt-in profile before testing it"
        );
        let original = fs::read_to_string(&init).unwrap().replace(
            "precmd_functions=(_native_precmd)",
            "precmd_functions+=(_native_precmd)",
        );
        fs::write(&init, format!("source {} || exit 81\nexport GPG_TTY=$TTY FZF_TMUX=0 FZF_TMUX_OPTS=\n_ZSH_HIGHLIGHT_PRIOR_BUFFER=''\n_ZSH_HIGHLIGHT_PRIOR_CURSOR=0\n{}", quote(&profile), original)).unwrap();
    }
    let mut shell = Shell::start(&directory, &socket);
    shell.send(format!("source {}\r", quote(&init)).as_bytes());
    shell.wait(b"\r\nNATIVE_READY\r\n");
    shell.send(b"cl");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let view = shell.capture(&directory);
        if view.0 == "cl" && view.1 == "ear" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "native ghost mismatch: {view:?}; {}",
            String::from_utf8_lossy(&shell.output)
        );
    }
    // With the daemon frozen (connected, never answering), the ghost must
    // still follow the edit: typing its next character or deleting back keeps
    // the rest of the command up. Clearing it per key and repainting on the
    // answer drew a blank frame per keystroke (flicker).
    let pid = daemon.0.id() as libc::pid_t;
    // SAFETY: kill takes plain integers; the pid is a process this test spawned.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    shell.send(b"e");
    let view = shell.capture(&directory);
    assert_eq!(
        (view.0.as_str(), view.1.as_str()),
        ("cle", "ar"),
        "typed into ghost"
    );
    shell.send(&[127, 127]);
    let view = shell.capture(&directory);
    assert_eq!(
        (view.0.as_str(), view.1.as_str()),
        ("c", "lear"),
        "deleted back"
    );
    shell.send(b"l");
    // SAFETY: kill takes plain integers; the pid is a process this test spawned.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    shell.send(b"\x1b[F");
    assert_eq!(
        shell.capture(&directory).0,
        "clear",
        "acceptance must edit rather than execute"
    );
    // Replies for the accepted line can still be arriving.
    support::interrupt_line(&mut shell);
    assert_eq!(shell.capture(&directory).0, "", "Ctrl-C left the line");
    let text = "printf 'naïve π 🦀'";
    shell.send(text.as_bytes());
    shell.send(b"\x1b[D\x1b[D");
    let view = shell.capture(&directory);
    assert_eq!(view.0, text);
    assert_eq!(view.2, text.chars().count() - 2);
    drop(shell);
    drop(daemon);
    fs::remove_dir_all(directory).unwrap();
}
