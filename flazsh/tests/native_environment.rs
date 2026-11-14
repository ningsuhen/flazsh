//! Explicit native ENV tests: private provider/config/database and controlling PTY.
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
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}
struct Fixture {
    root: PathBuf,
    directory: PathBuf,
    socket: PathBuf,
    provider: PathBuf,
}
impl Fixture {
    fn new(body: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_owned();
        // The daemon socket lives in $TMPDIR and unix socket paths are capped at
        // 104 bytes on macOS; deep worktrees would otherwise never bind it.
        let mut base = root.join(".tmp");
        let longest = base
            .join("native-env-4294967295-99")
            .join("flazsh-4294967295.sock");
        if longest.as_os_str().len() > 100 {
            base = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".tmp");
        }
        let directory = base.join(format!(
            "native-env-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(directory.join("home")).unwrap();
        fs::create_dir_all(directory.join("config")).unwrap();
        fs::create_dir_all(directory.join("data")).unwrap();
        drop(History::open(directory.join("fixture.db")).unwrap());
        let socket = directory.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
        let provider = flazsh_env::fixture_executable(
            &base.join("fixture-bin"),
            &format!("#!/bin/sh\n{body}\n"),
        )
        .unwrap();
        Self {
            root,
            directory,
            socket,
            provider,
        }
    }
    fn daemon(&self) -> Daemon {
        self.daemon_with(self.provider.as_os_str())
    }
    fn daemon_with(&self, provider: &std::ffi::OsStr) -> Daemon {
        let child = Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .env("TMPDIR", &self.directory)
            .env("FLAZSH_LOCK", self.directory.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", self.directory.join("fixture.db"))
            .env("FLAZSH_HISTORY_MODE", "read-only")
            .env("FLAZSH_DIRENV", provider)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while !self.socket.exists() {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(10));
        }
        Daemon(child)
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
    fn start(fixture: &Fixture, setup: &str) -> Self {
        Self::start_mode(fixture, setup, "1")
    }
    fn start_mode(fixture: &Fixture, setup: &str, mode: &str) -> Self {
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
        let mut cmd = Command::new("/bin/zsh");
        cmd.args(["-d", "-f", "-i"])
            .current_dir(&fixture.directory)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("TERM", "xterm-256color")
            .env("HOME", fixture.directory.join("home"))
            .env("XDG_CONFIG_HOME", fixture.directory.join("config"))
            .env("XDG_DATA_HOME", fixture.directory.join("data"))
            .env("DIRENV_BASH", "/bin/bash")
            .env("FLAZSH_SOCKET", &fixture.socket)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut shell = Self {
            child: cmd.spawn().unwrap(),
            master: unsafe { File::from_raw_fd(master) },
            output: Vec::new(),
        };
        let init = fixture.directory.join("init.zsh");
        fs::write(&init,format!(r#"
unset HISTFILE
bindkey -e
PROMPT='ENV> '; RPROMPT=
module_path=({} $module_path)
zmodload flazsh || exit 80
{}
FLAZSH_ENV_ENABLED={}
source {}
typeset -g _ENV_FIXTURE=$PWD
_env_snapshot() {{ print -r -- "${{_FLAZSH_ENV_STATUS:-unset}} ${{_FLAZSH_ENV_HELD:-0}} ${{BUFFER}}" >| "$_ENV_FIXTURE/snapshot"; print -r -- "$_FLAZSH_ENV_ERROR" >| "$_ENV_FIXTURE/diagnostics"; print -r -- "${{SAFE-}} ${{ZZ_LOCKED-}}" >| "$_ENV_FIXTURE/parameters"; }}
_env_refresh() {{ _flazsh_env_precmd }}
_env_mutate() {{ export INPUT=changed; }}
_env_epoch() {{ (( ++_FLAZSH_ENV_EPOCH )); }}
_env_move() {{ cd child }}
zle -N _env_snapshot;zle -N _env_refresh;zle -N _env_mutate;zle -N _env_epoch;zle -N _env_move
bindkey '^X^B' _env_snapshot;bindkey '^X^R' _env_refresh;bindkey '^X^M' _env_mutate;bindkey '^G' _env_epoch;bindkey '^_' _env_move
print -r -- NATIVE_ENV_READY
"#,quote(&fixture.root.join("flazsh-module")),setup,mode,quote(&fixture.root.join("flazsh-module/environment.zsh")))).unwrap();
        shell.send(format!("source {}\r", quote(&init)).as_bytes());
        shell.wait("initialized", |s| {
            s.output.windows(18).any(|s| s == b"\r\nNATIVE_ENV_READY")
        });
        shell.wait("editor active", |s| {
            let Some(start) = s
                .output
                .windows(18)
                .position(|bytes| bytes == b"\r\nNATIVE_ENV_READY")
            else {
                return false;
            };
            s.output[start + 18..]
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
        if unsafe { libc::poll(&mut poll, 1, 10) } > 0 {
            let mut bytes = [0; 8192];
            if let Ok(count) = self.master.read(&mut bytes) {
                self.output.extend_from_slice(&bytes[..count]);
            }
        }
    }
    fn wait(&mut self, label: &str, mut condition: impl FnMut(&mut Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !condition(self) {
            self.read();
            assert!(
                Instant::now() < end,
                "{label}: {}",
                String::from_utf8_lossy(&self.output)
            );
        }
    }
    fn idle(&mut self, duration: Duration) {
        let end = Instant::now() + duration;
        while Instant::now() < end {
            self.read();
        }
    }
    fn snapshot(&mut self, fixture: &Fixture) -> String {
        let path = fixture.directory.join("snapshot");
        let _ = fs::remove_file(&path);
        self.send(&[24, 2]);
        self.wait("snapshot", |_| path.exists());
        fs::read_to_string(path).unwrap()
    }
    fn applied(&mut self, fixture: &Fixture) {
        self.wait("environment applied", |s| {
            s.snapshot(fixture).starts_with("applied ")
        });
    }
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_chunks_literals_unset_path_and_idle() {
    let fixture = Fixture::new(
        r#"printf x >> calls
printf '{"SAFE":"literal $(touch PWNED) `touch PWNED` quote\\\" newline\\n","DROP":null,"PATH":"/bin:/usr/bin","LARGE":"'
/usr/bin/head -c 12000 /dev/zero | /usr/bin/tr '\000' x
printf '"}'"#,
    );
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(
        &fixture,
        "typeset -U path; export DROP=old INPUT=original; export BIG=${(l:16000::x:)}",
    );
    shell.applied(&fixture);
    shell.send(b"print -r -- \"$SAFE\" > literal; print -r -- \"${#LARGE} ${+DROP} $PATH $path\" > result\r");
    shell.wait("literal output", |_| {
        fixture.directory.join("result").exists()
    });
    assert_eq!(
        fs::read_to_string(fixture.directory.join("result")).unwrap(),
        "12000 0 /bin:/usr/bin /bin /usr/bin\n"
    );
    assert!(fs::read_to_string(fixture.directory.join("literal"))
        .unwrap()
        .contains("$(touch PWNED)"));
    assert!(!fixture.directory.join("PWNED").exists());
    shell.applied(&fixture);
    let calls = fs::read(fixture.directory.join("calls")).unwrap();
    shell.idle(Duration::from_millis(400));
    assert_eq!(
        calls,
        fs::read(fixture.directory.join("calls")).unwrap(),
        "no idle export polling"
    );
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_preflight_is_all_or_nothing() {
    let fixture = Fixture::new("printf '{\"SAFE\":\"new\",\"ZZ_LOCKED\":\"changed\"}'");
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, "typeset -gr ZZ_LOCKED=old; export SAFE=initial");
    shell.wait("rejected diff", |s| {
        s.snapshot(&fixture).starts_with("failed ")
    });
    assert_eq!(
        fs::read_to_string(fixture.directory.join("parameters")).unwrap(),
        "initial old\n"
    );
    // A test-only inspection widget bypasses no execution barrier.
    shell.send(b"print -r -- \"$SAFE $ZZ_LOCKED\" > should-not-execute\r");
    shell.idle(Duration::from_millis(150));
    assert!(!fixture.directory.join("should-not-execute").exists());
    assert!(shell.snapshot(&fixture).starts_with("failed 0 "));
    shell.send(&[3]);
    shell.idle(Duration::from_millis(50));
    assert!(shell.snapshot(&fixture).contains(" 0 "));
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_enter_waits_and_cancel_never_executes() {
    let fixture = Fixture::new("/bin/sleep 0.35; printf '{\"SAFE\":\"fresh\"}'");
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, "");
    let started = Instant::now();
    shell.send(b"print -r -- \"$SAFE\" > executed\r");
    shell.idle(Duration::from_millis(80));
    assert!(!fixture.directory.join("executed").exists());
    shell.wait("held physical Enter resumed", |_| {
        fixture.directory.join("executed").exists()
    });
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(250) && waited < Duration::from_secs(3));
    eprintln!(
        "native ENV physical Enter barrier: {} ms (350 ms fixture export)",
        waited.as_millis()
    );
    assert_eq!(
        fs::read_to_string(fixture.directory.join("executed")).unwrap(),
        "fresh\n"
    );
    shell.send(b"print -r -- nope > cancelled\r");
    shell.send(&[3]);
    shell.idle(Duration::from_millis(600));
    assert!(!fixture.directory.join("cancelled").exists());
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_new_input_cancels_without_consuming_or_replaying_it() {
    let fixture = Fixture::new("/bin/sleep 0.35; printf '{\"SAFE\":\"fresh\"}'");
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, "");
    shell.send(b"print -r -- nope > must-not-execute\r");
    shell.idle(Duration::from_millis(60));
    let cancelled = Instant::now();
    shell.send(b"x");
    shell.idle(Duration::from_millis(70));
    let snapshot = shell.snapshot(&fixture);
    assert!(
        snapshot.contains(" 0 print -r -- nope > must-not-executex"),
        "{snapshot}"
    );
    eprintln!(
        "native ENV new-input cancellation observed within {} ms",
        cancelled.elapsed().as_millis()
    );
    shell.idle(Duration::from_millis(450));
    assert!(!fixture.directory.join("must-not-execute").exists());
    assert!(!fixture.directory.join("must-not-executex").exists());
    shell.send(&[3]);
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_epoch_and_directory_changes_discard_old_results() {
    let fixture = Fixture::new("/bin/sleep 0.2; printf '{\"SAFE\":\"%s\"}' \"$PWD\"");
    fs::create_dir(fixture.directory.join("child")).unwrap();
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, "");
    shell.send(&[7]);
    shell.wait("epoch invalidation", |s| {
        s.snapshot(&fixture).starts_with("stale ")
    });
    shell.send(&[31]);
    shell.applied(&fixture);
    assert_eq!(
        fs::read_to_string(fixture.directory.join("parameters")).unwrap(),
        format!("{} \n", fixture.directory.join("child").display())
    );
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_rejects_special_names_and_oversized_snapshot() {
    for json in [
        r#"{"SAFE":"new","RANDOM":"17"}"#,
        r#"{"SAFE":"new","bad-name":"invalid"}"#,
    ] {
        let fixture = Fixture::new(&format!("printf '%s' '{json}'"));
        let _daemon = fixture.daemon();
        let mut shell = Shell::start(&fixture, "export SAFE=initial");
        shell.wait("unsafe name rejected", |s| {
            s.snapshot(&fixture).starts_with("failed ")
        });
        assert_eq!(
            fs::read_to_string(fixture.directory.join("parameters")).unwrap(),
            "initial \n"
        );
    }
    let fixture = Fixture::new("printf x > called; printf '{}'");
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, "export BIG=${(l:262144::x:)}");
    shell.wait("oversized snapshot rejected", |s| {
        s.snapshot(&fixture).starts_with("failed ")
    });
    assert!(!fixture.directory.join("called").exists());
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_stale_inherited_state_is_not_applied() {
    let fixture = Fixture::new("/bin/sleep 0.35; printf '{\"SAFE\":\"wrong-old-context\"}'");
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, "export INPUT=initial");
    shell.send(&[24, 13]);
    shell.wait("stale inherited environment", |s| {
        s.snapshot(&fixture).starts_with("stale ")
    });
    shell.send(b"print -r -- \"$SAFE\" > stale-executed\r");
    shell.idle(Duration::from_millis(50));
    assert!(!fixture.directory.join("stale-executed").exists());
    shell.send(&[3]);
}

#[test]
#[ignore = "requires built native zsh module and installed direnv"]
fn native_environment_real_direnv_private_approval() {
    let executable = std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|directory| directory.join("direnv"))
                .find(|candidate| candidate.is_file())
        })
        .expect("direnv required for explicit native test");
    let mut fixture = Fixture::new("");
    fixture.provider = executable;
    fs::write(
        fixture.directory.join(".envrc"),
        "export REAL_APPROVED=approved\n",
    )
    .unwrap();
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, "");
    shell.wait("unapproved blocked", |s| {
        s.snapshot(&fixture).starts_with("failed ")
    });
    let status = Command::new(&fixture.provider)
        .args(["allow", ".envrc"])
        .current_dir(&fixture.directory)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", fixture.directory.join("home"))
        .env("XDG_CONFIG_HOME", fixture.directory.join("config"))
        .env("XDG_DATA_HOME", fixture.directory.join("data"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    shell.send(&[24, 18]);
    shell.applied(&fixture);
    shell.send(b"print -r -- \"$REAL_APPROVED\" > approved\r");
    shell.wait("approved execution", |_| {
        fixture.directory.join("approved").exists()
    });
    assert_eq!(
        fs::read_to_string(fixture.directory.join("approved")).unwrap(),
        "approved\n"
    );
}

const LEGACY_STUB: &str =
    "autoload -Uz add-zsh-hook; _direnv_hook() { print -r -- x >> legacy_calls; }";

fn run_after_degrade(fixture: &Fixture, shell: &mut Shell, reason: &str) {
    shell.send(b"print -r -- \"ran ${_FLAZSH_ENV_DEGRADED-none}\" > auto-result\r");
    shell.wait("command executed", |_| {
        fixture.directory.join("auto-result").exists()
    });
    assert_eq!(
        fs::read_to_string(fixture.directory.join("auto-result")).unwrap(),
        format!("ran {reason}\n")
    );
    assert!(fixture.directory.join("legacy_calls").exists());
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_auto_degrades_to_legacy_without_daemon_capability() {
    let fixture = Fixture::new("printf '{}'");
    let _daemon = fixture.daemon_with(std::ffi::OsStr::new(""));
    let mut shell = Shell::start_mode(&fixture, LEGACY_STUB, "auto");
    shell.wait("capabilities", |s| {
        s.send(b"\x18\x02");
        s.read();
        fixture.directory.join("snapshot").exists()
    });
    run_after_degrade(&fixture, &mut shell, "no-capability");
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_auto_degrades_when_daemon_is_unreachable() {
    let fixture = Fixture::new("printf '{}'");
    let mut shell = Shell::start_mode(&fixture, LEGACY_STUB, "auto");
    run_after_degrade(&fixture, &mut shell, "disconnected");
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_auto_keeps_native_when_daemon_serves_env() {
    let fixture = Fixture::new("printf '{\"SAFE\":\"fresh\"}'");
    let _daemon = fixture.daemon();
    let mut shell = Shell::start_mode(&fixture, LEGACY_STUB, "auto");
    shell.applied(&fixture);
    shell.send(b"print -r -- \"$SAFE ${_FLAZSH_ENV_DEGRADED-none}\" > auto-result\r");
    shell.wait("command executed", |_| {
        fixture.directory.join("auto-result").exists()
    });
    assert_eq!(
        fs::read_to_string(fixture.directory.join("auto-result")).unwrap(),
        "fresh none\n"
    );
}
