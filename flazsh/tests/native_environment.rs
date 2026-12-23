//! Explicit native ENV tests: private provider/config/database and controlling PTY.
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
        let base = support::scratch_root();
        let directory = base.join(format!(
            "native-env-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(directory.join("home")).unwrap();
        fs::create_dir_all(directory.join("config")).unwrap();
        fs::create_dir_all(directory.join("data")).unwrap();
        drop(History::open(directory.join("fixture.db")).unwrap());
        // SAFETY: getuid has no preconditions and cannot fail.
        let socket = directory.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
        // `@GATE@` blocks the provider until the test opens the gate: slow
        // exports without a fixed delay, so no machine load can reorder a test.
        let body = body.replace("@GATE@", &format!("'{}'", directory.join("gate").display()));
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
    /// Lets every provider run through, now and later.
    fn open_gate(&self) {
        fs::write(self.directory.join("gate-all"), "").unwrap();
    }
    /// Lets only the `n`th provider run through (1-based, in start order).
    fn release(&self, n: usize) {
        fs::write(self.directory.join(format!("gate-{n}")), "").unwrap();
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
        support::wait_for_listener(&self.socket, Duration::from_secs(5));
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
unset HISTFILE
bindkey -e
PROMPT='ENV> '; RPROMPT=
module_path=({} $module_path)
zmodload flazsh || exit 80
{}
FLAZSH_ENV_ENABLED={}
source {}
typeset -g _ENV_FIXTURE=$PWD
zmodload -F zsh/files b:zf_mv
_env_put() {{ print -r -- "$2" >| "$_ENV_FIXTURE/$1.new"; zf_mv -f "$_ENV_FIXTURE/$1.new" "$_ENV_FIXTURE/$1"; }}
_env_snapshot() {{ _env_put diagnostics "$_FLAZSH_ENV_ERROR"; _env_put parameters "${{SAFE-}} ${{ZZ_LOCKED-}}"; _env_put snapshot "${{_FLAZSH_ENV_STATUS:-unset}} ${{_FLAZSH_ENV_HELD:-0}} ${{BUFFER}}"; }}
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
        // SAFETY: the pointer is to one live, initialised pollfd and nfds is 1.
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
    /// In-order round trip with the shell: input sent earlier has been handled
    /// once the snapshot widget answers, so a negative check needs no timer.
    fn sync(&mut self, fixture: &Fixture) {
        self.snapshot(fixture);
    }
    fn snapshot(&mut self, fixture: &Fixture) -> String {
        let path = fixture.directory.join("snapshot");
        let _ = fs::remove_file(&path);
        self.send(&[24, 2]);
        // Input that lands while Enter is still held only cancels the hold, so
        // ask again (an idempotent query) until the widget answers.
        let mut asked = Instant::now();
        self.wait("snapshot", |s| {
            if !path.exists() && asked.elapsed() > Duration::from_millis(250) {
                s.send(&[24, 2]);
                asked = Instant::now();
            }
            path.exists()
        });
        fs::read_to_string(path).unwrap()
    }
    /// The line a command wrote to `file`: a redirect creates the file before it holds anything.
    fn line(&mut self, fixture: &Fixture, label: &str, file: &str) -> String {
        let path = fixture.directory.join(file);
        let mut text = String::new();
        self.wait(label, |_| match fs::read_to_string(&path) {
            Ok(read) => {
                text = read;
                text.ends_with('\n')
            }
            Err(_) => false,
        });
        text
    }
    fn applied(&mut self, fixture: &Fixture) {
        self.wait("environment applied", |s| {
            s.snapshot(fixture).starts_with("applied ")
        });
    }
}

const GATED_FRESH: &str = concat!(
    "c=$(cat @GATE@-count 2>/dev/null || echo 0); c=$((c+1)); echo $c > @GATE@-count; n=0; while [ ! -e @GATE@-all ] && [ ! -e @GATE@-$c ] && [ $n -lt 600 ]; do n=$((n+1)); /bin/sleep 0.03; done; ",
    "printf '{\"SAFE\":\"fresh\"}'"
);
const GATED_WRONG: &str = concat!(
    "c=$(cat @GATE@-count 2>/dev/null || echo 0); c=$((c+1)); echo $c > @GATE@-count; n=0; while [ ! -e @GATE@-all ] && [ ! -e @GATE@-$c ] && [ $n -lt 600 ]; do n=$((n+1)); /bin/sleep 0.03; done; ",
    "printf '{\"SAFE\":\"wrong-old-context\"}'"
);
const GATED_PWD: &str = concat!(
    "c=$(cat @GATE@-count 2>/dev/null || echo 0); c=$((c+1)); echo $c > @GATE@-count; n=0; while [ ! -e @GATE@-all ] && [ ! -e @GATE@-$c ] && [ $n -lt 600 ]; do n=$((n+1)); /bin/sleep 0.03; done; ",
    "printf '{\"SAFE\":\"%s\"}' \"$PWD\""
);

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_chunks_literals_unset_path_and_idle() {
    let fixture = Fixture::new(
        r#"printf x >> calls
printf '%s' '{"SAFE":"literal $(touch PWNED) `touch PWNED` quote\" newline\n","DROP":null,"PATH":"/bin:/usr/bin","LARGE":"'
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
    assert_eq!(
        shell.line(&fixture, "literal output", "result"),
        "12000 0 /bin:/usr/bin /bin /usr/bin\n"
    );
    assert!(fs::read_to_string(fixture.directory.join("literal"))
        .unwrap()
        .contains("$(touch PWNED)"));
    assert!(!fixture.directory.join("PWNED").exists());
    shell.applied(&fixture);
    let calls = fs::read(fixture.directory.join("calls")).unwrap();
    shell.sync(&fixture);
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
    shell.sync(&fixture);
    assert!(!fixture.directory.join("should-not-execute").exists());
    assert!(shell.snapshot(&fixture).starts_with("failed 0 "));
    shell.send(&[3]);
    assert!(shell.snapshot(&fixture).contains(" 0 "));
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_enter_waits_and_cancel_never_executes() {
    let fixture = Fixture::new(GATED_FRESH);
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, "");
    shell.send(b"print -r -- \"$SAFE\" > executed\r");
    // The export is gated shut: the held Enter cannot have executed yet.
    assert!(!fixture.directory.join("executed").exists());
    fixture.release(1);
    assert_eq!(
        shell.line(&fixture, "held physical Enter resumed", "executed"),
        "fresh\n"
    );
    shell.send(b"print -r -- nope > cancelled\r");
    shell.send(&[3]);
    // Provider 2 (the precmd refresh) was gated while Enter was held and cancelled.
    fixture.release(2);
    shell.sync(&fixture);
    shell.sync(&fixture);
    assert!(!fixture.directory.join("cancelled").exists());
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_new_input_cancels_without_consuming_or_replaying_it() {
    let fixture = Fixture::new(GATED_FRESH);
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, "");
    shell.send(b"print -r -- nope > must-not-execute\r");
    shell.send(b"x");
    let snapshot = shell.snapshot(&fixture);
    assert!(
        snapshot.contains(" 0 print -r -- nope > must-not-executex"),
        "{snapshot}"
    );
    // Release the slow export: its result must find the intent already cancelled.
    fixture.open_gate();
    shell.sync(&fixture);
    shell.sync(&fixture);
    assert!(!fixture.directory.join("must-not-execute").exists());
    assert!(!fixture.directory.join("must-not-executex").exists());
    shell.send(&[3]);
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_epoch_and_directory_changes_discard_old_results() {
    let fixture = Fixture::new(GATED_PWD);
    fs::create_dir(fixture.directory.join("child")).unwrap();
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, "");
    shell.send(&[7]);
    // The in-flight export finishes after the epoch bump, so its result is stale.
    fixture.open_gate();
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
    let fixture = Fixture::new(GATED_WRONG);
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, "export INPUT=initial");
    shell.send(&[24, 13]);
    fixture.open_gate();
    shell.wait("stale inherited environment", |s| {
        s.snapshot(&fixture).starts_with("stale ")
    });
    shell.send(b"print -r -- \"$SAFE\" > stale-executed\r");
    shell.sync(&fixture);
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
    assert_eq!(
        shell.line(&fixture, "approved execution", "approved"),
        "approved\n"
    );
}

/// Records what strict mode let through: the directory after each cd, and direnv's arguments.
const STRICT_PROBES: &str = "_probe_cwd() { print -r -- $PWD >| $_ENV_FIXTURE/cwd }; chpwd_functions+=(_probe_cwd); direnv() { print -r -- \"$*\" >| $_ENV_FIXTURE/direnv-ran }";

fn strict_holds(fixture: &Fixture, shell: &mut Shell, command: &str, marker: &str) {
    shell.send(format!("{command}\r").as_bytes());
    shell.sync(fixture);
    shell.sync(fixture);
    assert!(!fixture.directory.join(marker).exists(), "ran: {command}");
    shell.send(&[3]);
    // Bytes sent along with Ctrl-C can be lost to the interrupt (`cd` arriving as `d`),
    // so type on only once the line is empty.
    shell.wait("line interrupted", |s| {
        s.snapshot(fixture).ends_with(" 0 \n")
    });
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_strict_failure_names_the_cause_and_lets_cd_and_direnv_run() {
    let fixture = Fixture::new("echo 'direnv: error .envrc is blocked' >&2; exit 3");
    fs::create_dir_all(fixture.directory.join("child")).unwrap();
    let _daemon = fixture.daemon();
    let mut shell = Shell::start(&fixture, STRICT_PROBES);
    shell.wait("export failed", |s| {
        s.snapshot(&fixture).starts_with("failed ")
    });
    let said = fs::read_to_string(fixture.directory.join("diagnostics")).unwrap();
    assert!(said.contains("direnv export failed"), "{said}");
    assert!(
        said.contains("direnv allow") && said.contains("cd away"),
        "{said}"
    );
    strict_holds(&fixture, &mut shell, "print -r -- x > held", "held");
    // Nothing rides along with the way out.
    strict_holds(
        &fixture,
        &mut shell,
        "cd child; print -r -- x > rode",
        "rode",
    );
    strict_holds(
        &fixture,
        &mut shell,
        "direnv allow $(print -r -- x > rode)",
        "rode",
    );
    assert!(!fixture.directory.join("cwd").exists());
    shell.send(b"direnv allow .\r");
    assert_eq!(
        shell.line(&fixture, "direnv ran", "direnv-ran"),
        "allow .\n"
    );
    shell.send(b"cd child\r");
    assert!(shell.line(&fixture, "cd ran", "cwd").ends_with("/child\n"));
}

#[test]
#[ignore = "requires built native zsh module"]
fn native_environment_strict_says_the_daemon_is_down_and_lets_cd_run() {
    let fixture = Fixture::new("printf '{}'");
    fs::create_dir_all(fixture.directory.join("child")).unwrap();
    let mut shell = Shell::start(&fixture, STRICT_PROBES);
    strict_holds(&fixture, &mut shell, "print -r -- x > held", "held");
    let screen = String::from_utf8_lossy(&shell.output).into_owned();
    assert!(
        screen.contains("daemon not running; commands are held"),
        "{screen}"
    );
    shell.send(b"cd child\r");
    shell.wait("cd ran", |_| fixture.directory.join("cwd").exists());
}

const LEGACY_STUB: &str =
    "autoload -Uz add-zsh-hook; _direnv_hook() { print -r -- x >> legacy_calls; }";

fn run_after_degrade(fixture: &Fixture, shell: &mut Shell, reason: &str) {
    shell.send(b"print -r -- \"ran ${_FLAZSH_ENV_DEGRADED-none}\" > auto-result\r");
    assert_eq!(
        shell.line(fixture, "command executed", "auto-result"),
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
    assert_eq!(
        shell.line(&fixture, "command executed", "auto-result"),
        "fresh none\n"
    );
}
