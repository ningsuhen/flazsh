//! Requires `make -C flazsh-module ...`; uses an isolated controlling PTY.
mod support;

use flazsh_history::History;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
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
/// The adapter disables itself without an executable CLI, which would leave a visit test passing or
/// failing for a reason that has nothing to do with what it measures.
fn require_cli(root: &Path) {
    assert!(root.join("target/debug/flazsh-ctl").is_file());
}
fn wait_visits(database: &Path, directory: &Path, expected: u64) {
    let history = History::open(database).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let visits = history.directories().unwrap();
        if visits.iter().any(|row| {
            row.path == directory.as_os_str().as_encoded_bytes() && row.visits == expected
        }) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "optional visits did not reach fixture database"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[ignore = "requires built native module, daemon and flazsh-ctl; isolated RW database and PTY"]
fn native_visits_jump_exact_paths_nohit_and_offline_fallback() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned();
    require_cli(&root);
    let directory = support::scratch_root().join(format!("directories-{}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    let database = directory.join("history.db");
    // SAFETY: getuid has no preconditions and cannot fail.
    let socket = directory.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
    let preferred = directory.join("-星 project\nquoted ' destination");
    let secondary = directory.join("星 project second");
    fs::create_dir_all(&preferred).unwrap();
    fs::create_dir_all(&secondary).unwrap();
    let daemon = Process(
        Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &directory)
            .env("FLAZSH_LOCK", directory.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &database)
            .env("FLAZSH_HISTORY_MODE", "read-write")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    support::wait_for_listener(&socket, Duration::from_secs(10));
    let init = directory.join("directories-init.zsh");
    fs::write(&init, format!(
        "SAVEHIST=0; HISTFILE={}; bindkey -e\nz() {{ print -r -- LEGACY_Z; }}\nFLAZSH_CTL={}\nFLAZSH_DIRECTORIES_ENABLED=1\nsource {} || exit 80\nPROMPT='DIRECTORIES> '; RPROMPT=\nprint -r -- DIRECTORY_READY\n",
        quote(&directory.join("shell-history")), quote(&root.join("target/debug/flazsh-ctl")),
        quote(&root.join("flazsh-module/init.zsh")))).unwrap();
    let mut shell = Shell::start(&directory, &socket);
    shell.send(format!("source {}\n", quote(&init)).as_bytes());
    shell.wait(b"\r\nDIRECTORY_READY\r\n");
    shell.send(format!("builtin cd -- {}; builtin cd -- {}; builtin cd -- {}; builtin cd -- {}; builtin cd -- {}; print -r -- VISITED\n",
        quote(&preferred), quote(&directory), quote(&secondary), quote(&directory), quote(&preferred)).as_bytes());
    shell.wait(b"\r\nVISITED\r\n");
    // Separate turns allow only asynchronous daemon work, never blocking visit hooks.
    shell.send(
        format!(
            "builtin cd -- {}; flazsh pump; print -r -- FLUSHED\n",
            quote(&directory)
        )
        .as_bytes(),
    );
    shell.wait(b"\r\nFLUSHED\r\n");
    wait_visits(&database, &preferred, 2);
    shell.send(
        format!(
            "z 星 project; [[ $PWD == {} ]] && print -r -- EXACT_JUMP\n",
            quote(&preferred)
        )
        .as_bytes(),
    );
    shell.wait(b"\r\nEXACT_JUMP\r\n");
    shell.send(format!("z definitely_absent_jump_token; result=$?; [[ $result == 1 && $PWD == {} ]] && print -r -- NO_HIT_SAFE\n", quote(&preferred)).as_bytes());
    shell.wait(b"\r\nNO_HIT_SAFE\r\n");
    shell.send(
        format!(
            "z -- {}; [[ $PWD == {} ]] && print -r -- DIRECT_PATH\n",
            quote(&secondary),
            quote(&secondary)
        )
        .as_bytes(),
    );
    shell.wait(b"\r\nDIRECT_PATH\r\n");
    shell.send(b"FLAZSH_SOCKET=$PWD/missing.sock; z offline; print -r -- OFFLINE_DONE\n");
    shell.wait(b"\r\nLEGACY_Z\r\n");
    shell.wait(b"\r\nOFFLINE_DONE\r\n");
    // No prompt-triggered visits: pumps/status do not add observations.
    shell.send(b"flazsh visit; flazsh visit; flazsh pump; print -r -- DEDUP_DONE\n");
    shell.wait(b"\r\nDEDUP_DONE\r\n");
    wait_visits(&database, &secondary, 2);
    drop(shell);
    drop(daemon);
    let history = History::open(&database).unwrap();
    let visits = history.directories().unwrap();
    let preferred_row = visits
        .iter()
        .find(|row| row.path == preferred.as_os_str().as_encoded_bytes())
        .unwrap();
    assert_eq!(
        preferred_row.visits, 3,
        "startup and each actual transition only"
    );
    assert!(
        preferred_row.last_seen > 1_700_000_000 && preferred_row.last_seen < 100_000_000_000,
        "stored frecency uses seconds"
    );
    let secondary_row = visits
        .iter()
        .find(|row| row.path == secondary.as_os_str().as_encoded_bytes())
        .unwrap();
    assert_eq!(
        secondary_row.visits, 2,
        "repeated visit calls do not inflate counts"
    );
}

#[test]
fn directory_provider_requires_opt_in_and_executable_cli() {
    let adapter = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("flazsh-module/directories.zsh");
    for enabled in ["0", "1"] {
        let output = Command::new("/bin/zsh").args(["-d", "-f", "-c"])
            .arg(format!("z() {{ print -r -- LEGACY; }}; flazsh() {{ return 99; }}; FLAZSH_DIRECTORIES_ENABLED={enabled}; FLAZSH_CTL=/nonexistent/flazsh-ctl; source {}; z; print -r -- ACTIVE=$_FLAZSH_DIRECTORIES_ACTIVE", quote(&adapter)))
            .output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"LEGACY\nACTIVE=0\n");
    }
}

#[test]
#[ignore = "requires built native module and daemon; private read-only database and PTY"]
fn readonly_daemon_never_receives_native_visit_writes() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned();
    require_cli(&root);
    let directory =
        support::scratch_root().join(format!("directories-readonly-{}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    let database = directory.join("history.db");
    drop(History::open(&database).unwrap());
    // SAFETY: getuid has no preconditions and cannot fail.
    let socket = directory.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
    let daemon = Process(
        Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &directory)
            .env("FLAZSH_LOCK", directory.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &database)
            .env("FLAZSH_HISTORY_MODE", "read-only")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    support::wait_for_listener(&socket, Duration::from_secs(10));
    let mut shell = Shell::start(&directory, &socket);
    let init = directory.join("readonly-init.zsh");
    fs::write(&init, format!("SAVEHIST=0; HISTFILE={}; FLAZSH_CTL={}; FLAZSH_DIRECTORIES_ENABLED=1; source {}; PROMPT='READONLY> '; RPROMPT=; print -r -- READONLY_READY\n",
        quote(&directory.join("shell-history")), quote(&root.join("target/debug/flazsh-ctl")), quote(&root.join("flazsh-module/init.zsh")))).unwrap();
    shell.send(format!("source {}\n", quote(&init)).as_bytes());
    shell.wait(b"\r\nREADONLY_READY\r\n");
    shell.send(b"builtin cd ..; flazsh visit; flazsh pump; print -r -- READONLY_DONE\n");
    shell.wait(b"\r\nREADONLY_DONE\r\n");
    drop(shell);
    drop(daemon);
    assert!(History::open(&database)
        .unwrap()
        .directories()
        .unwrap()
        .is_empty());
}
