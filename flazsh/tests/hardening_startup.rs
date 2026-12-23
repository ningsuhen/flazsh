//! Startup/cutover hardening regressions. Every shell here is the REAL cutover
//! flow: `flazsh-cutover prepare` output (`zshrc.candidate`) installed as
//! `$HOME/.zshrc`, the legacy rc kept as `.zshrc.pre-flazsh`, a store generation
//! built by `flazsh-build` (via `flazsh-build/profile.zsh` over a small legacy rc
//! fixture) and runtime assets copied into `$FLAZSH_HOME/runtime`.
//!
//! Isolation: temp HOME/TMPDIR/FLAZSH_HOME/FLAZSH_SOCKET under `.tmp/`, a
//! sandbox-exec read-only-real-HOME policy, never the live daemon socket, tmux,
//! `~/.zshrc` or `~/.histdb`. Synchronization is by files and deadlines, never
//! by sleeping. PTY tests are `#[ignore]` like their siblings:
//!   cargo +1.97.1-aarch64-apple-darwin test -p flazsh --test hardening_startup \
//!     -- --ignored --test-threads=1
mod support;

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

/// Load-tolerant wait deadline. Shell startup and vmmap under the loaded CI
/// runner can run far slower than on an idle machine; a tight bound flaked.
const DEADLINE: Duration = Duration::from_secs(60);

/// Legacy rc fixture. `promptsubst` is on like the owner's real rc: the
/// compiled flow must leave it on or `${_FLAZSH_PROMPT:-...}` prints literally.
/// The marker write only fires when the test exports LEGACY_MARK, so it is a
/// run-time proof that the legacy rc executed (the store capture never has it).
const LEGACY_RC: &str = r#"setopt extendedglob histignorealldups promptsubst autocd interactivecomments
setopt nobeep noflowcontrol pushdignoredups nomatch globdots sharehistory histverify
setopt autopushd pushdminus listpacked nolistbeep
unsetopt hup checkjobs
[[ -z ${LEGACY_MARK:-} ]] || print -r -- ran >>| $LEGACY_MARK
function .autocomplete__main:precmd { :; }
PROMPT='LEGACY %~ %# '
"#;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned()
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

/// Build the sibling packages' binaries once per test process (cheap no-op when
/// fresh) so a stale `target/debug/flazsh-cutover` cannot hide a regression.
fn tool(name: &str) -> PathBuf {
    static BUILT: OnceLock<()> = OnceLock::new();
    BUILT.get_or_init(|| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let status = Command::new(cargo)
            .current_dir(root())
            .args([
                "build",
                "-p",
                "flazsh-build",
                "-p",
                "flazsh-cutover",
                "-p",
                "flazsh-ctl",
            ])
            .status()
            .unwrap();
        assert!(
            status.success(),
            "building flazsh-build/flazsh-cutover failed"
        );
    });
    let path = root().join("target/debug").join(name);
    assert!(path.is_file(), "missing {}", path.display());
    path
}

struct Fixture {
    dir: PathBuf,
    home: PathBuf,
    flazsh_home: PathBuf,
    /// Short private directory: the full fixture path overflows sun_path.
    socket_dir: PathBuf,
    socket: PathBuf,
    ready: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if std::thread::panicking() || std::env::var_os("FLAZSH_TEST_KEEP").is_some() {
            eprintln!("kept fixture at {}", self.dir.display());
            return;
        }
        // Store generations are sealed read-only.
        let _ = Command::new("/bin/chmod")
            .args(["-R", "u+w"])
            .arg(&self.dir)
            .status();
        let _ = fs::remove_dir_all(&self.dir);
        let _ = fs::remove_dir_all(&self.socket_dir);
    }
}

impl Fixture {
    /// Full cutover flow. `tail` is appended to the installed `~/.zshrc` (after
    /// the candidate), like a user's trailing lines.
    fn new(name: &str) -> Self {
        let dir = support::scratch_root().join(format!("hardening-{name}-{}", std::process::id()));
        if dir.exists() {
            let _ = Command::new("/bin/chmod")
                .args(["-R", "u+w"])
                .arg(&dir)
                .status();
        }
        let _ = fs::remove_dir_all(&dir);
        let dir = {
            fs::create_dir_all(&dir).unwrap();
            dir.canonicalize().unwrap()
        };
        let home = dir.join("home");
        let flazsh_home = home.join(".local/share/flazsh");
        for child in [
            "home/work",
            "home/empty-zdotdir",
            "home/.local/share/flazsh/runtime",
            "home/.local/share/flazsh/bin",
            "cache",
            "state",
        ] {
            fs::create_dir_all(dir.join(child)).unwrap();
        }
        // The compiler faithfully restores captured options. Fork accounting
        // must capture xtrace=on, otherwise options.zsh turns its probe off.
        let legacy = format!(
            "{LEGACY_RC}{}",
            if name.starts_with("forks-") {
                "setopt xtrace\n"
            } else {
                ""
            }
        );
        fs::write(home.join(".zshrc"), &legacy).unwrap();
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let socket_dir = support::scratch_root().join(format!(
            "k{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&socket_dir);
        fs::create_dir_all(&socket_dir).unwrap();
        let fixture = Self {
            // SAFETY: getuid has no preconditions and cannot fail.
            socket: socket_dir.join(format!("flazsh-{}.sock", unsafe { libc::getuid() })),
            socket_dir,
            ready: dir.join("ready"),
            dir,
            home,
            flazsh_home,
        };
        // 1. The real cutover tool stages the candidate from the "live" rc.
        let prepared = Command::new(tool("flazsh-cutover"))
            .current_dir(root())
            .args(["prepare"])
            .arg(fixture.dir.join("stage"))
            .env("HOME", &fixture.home)
            .env_remove("ZDOTDIR")
            .env_remove("CLAUDECODE")
            .output()
            .unwrap();
        assert!(
            prepared.status.success(),
            "prepare: {}",
            String::from_utf8_lossy(&prepared.stderr)
        );
        // 2. What apply.sh does: legacy becomes the fallback, candidate goes live.
        fs::rename(
            fixture.home.join(".zshrc"),
            fixture.home.join(".zshrc.pre-flazsh"),
        )
        .unwrap();
        let mut rc = fs::read_to_string(fixture.dir.join("stage/zshrc.candidate")).unwrap();
        // Readiness hook: a file bumped by every zle-line-init, plus an xtrace
        // marker so fork counting can window on prompt cycles.
        rc.push_str(&format!(
            "\ntypeset -gi _T_N=0\n_t_ready() {{ print -r -- $((++_T_N)) >| {ready} }}\ntypeset -gi _T_M=0\n_t_mark() {{ : @@MARK$((++_T_M)) }}\nprecmd_functions+=(_t_mark)\nautoload -Uz add-zle-hook-widget\nadd-zle-hook-widget line-init _t_ready\n",
            ready = quote(&fixture.ready)
        ));
        fs::write(fixture.home.join(".zshrc"), rc).unwrap();
        // 3. Compile a store generation exactly like profile.zsh users do.
        let input = fixture.dir.join("build-input.zsh");
        fs::write(
            &input,
            format!(
                "HISTDB_RS_CLIENT=/usr/bin/true\nsource {}\n",
                quote(&root().join("flazsh-build/profile.zsh"))
            ),
        )
        .unwrap();
        let built = Command::new(tool("flazsh-build"))
            .arg(&input)
            .arg(fixture.flazsh_home.join("store"))
            .env("HOME", &fixture.home)
            .env("FLAZSH_PROFILE_RC", fixture.home.join(".zshrc.pre-flazsh"))
            .env("XDG_CACHE_HOME", fixture.dir.join("cache"))
            .env("TMPDIR", &fixture.dir)
            .env("FLAZSH_LOCK", fixture.dir.join("daemon.lock"))
            .env_remove("CLAUDECODE")
            .env_remove("LEGACY_MARK")
            .env_remove("ZDOTDIR")
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "flazsh-build: {}",
            String::from_utf8_lossy(&built.stderr)
        );
        // 4. Runtime assets, as install-assets.sh lays them out.
        for entry in fs::read_dir(root().join("flazsh-module")).unwrap() {
            let path = entry.unwrap().path();
            if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("zsh" | "so")
            ) {
                fs::copy(
                    &path,
                    fixture
                        .flazsh_home
                        .join("runtime")
                        .join(path.file_name().unwrap()),
                )
                .unwrap();
            }
        }
        assert!(
            fixture.flazsh_home.join("runtime/flazsh.so").is_file(),
            "build flazsh-module/flazsh.so first"
        );
        std::os::unix::fs::symlink(
            tool("flazsh-ctl"),
            fixture.flazsh_home.join("bin/flazsh-ctl"),
        )
        .unwrap();
        fixture
    }

    fn policy(&self) -> PathBuf {
        let policy = self.dir.join("read-only-home.sb");
        let literal = |path: &Path| {
            path.to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
        };
        fs::write(
            &policy,
            format!(
                "(version 1)\n(allow default)\n(deny file-write* (subpath \"{}\"))\n(allow file-write* (subpath \"{}\"))\n(deny process-exec (literal \"/usr/bin/ssh-agent\") (literal \"/usr/bin/ssh-add\"))\n",
                literal(&PathBuf::from(std::env::var_os("HOME").unwrap())),
                literal(&self.dir)
            ),
        )
        .unwrap();
        policy
    }

    /// Sandboxed arm64 interactive zsh with the fixture environment. `zdotdir`
    /// None reads the installed `~/.zshrc`.
    fn command(&self, zdotdir: Option<&Path>, socket: &Path) -> Command {
        // macOS: sandboxed arm64 zsh. Elsewhere (the Linux CI fork-count job) there is no
        // sandbox-exec or arch: run zsh directly; HOME is the fixture's private directory.
        let mut command = if cfg!(target_os = "macos") {
            let mut sandboxed = Command::new("/usr/bin/sandbox-exec");
            sandboxed.arg("-f").arg(self.policy()).args([
                "/usr/bin/arch",
                "-arm64",
                "/bin/zsh",
                "-d",
                "-i",
            ]);
            sandboxed
        } else {
            let mut plain = Command::new("zsh");
            plain.args(["-d", "-i"]);
            plain
        };
        command
            .current_dir(self.home.join("work"))
            .env("HOME", &self.home)
            .env("TERM", "xterm-256color")
            .env("TMPDIR", &self.dir)
            .env("FLAZSH_LOCK", self.dir.join("daemon.lock"))
            .env("FLAZSH_HOME", &self.flazsh_home)
            .env("FLAZSH_SOCKET", socket)
            .env("HISTFILE", self.dir.join("shell-history"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("XDG_STATE_HOME", self.dir.join("state"))
            .env("FZF_TMUX", "0")
            .env("LEGACY_MARK", self.dir.join("legacy-ran"));
        for name in [
            "CLAUDECODE",
            "TMUX",
            "TMUX_PANE",
            "ZDOTDIR",
            "DIRENV_DIFF",
            "DIRENV_FILE",
            "DIRENV_DIR",
            "DIRENV_WATCHES",
            "FLAZSH_DISABLE",
            "FLAZSH_LEGACY_ZSHRC",
            "FLAZSH_HISTORY_ENABLED",
            "FLAZSH_DIRECTORIES_ENABLED",
            "FLAZSH_COMPLETION_ENABLED",
            "FLAZSH_ENV_ENABLED",
            "FLAZSH_CTL",
            "HISTDB_RS_CLIENT",
        ] {
            command.env_remove(name);
        }
        if let Some(zdotdir) = zdotdir {
            command.env("ZDOTDIR", zdotdir);
        }
        command
    }

    fn no_daemon_socket(&self) -> PathBuf {
        self.socket_dir.join("no-daemon.sock")
    }

    /// Non-PTY interactive `zsh -c`; startup files run as for any interactive shell.
    fn run(&self, vars: &[(&str, &str)], script: &str) -> Output {
        let mut command = self.command(None, &self.no_daemon_socket());
        for (name, value) in vars {
            command.env(name, value);
        }
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// The same legacy rc under plain zsh: nothing but the legacy file.
    fn run_legacy(&self, script: &str) -> Output {
        let zdotdir = self.home.join("empty-zdotdir");
        self.command(Some(&zdotdir), &self.no_daemon_socket())
            .args([
                "-c",
                &format!(
                    "source {}; {script}",
                    quote(&self.home.join(".zshrc.pre-flazsh"))
                ),
            ])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn spawn_daemon(&self) -> Process {
        let daemon = Process(
            Command::new(env!("CARGO_BIN_EXE_flazsh"))
                .current_dir(self.home.join("work"))
                .env("TMPDIR", &self.socket_dir)
                .env("FLAZSH_LOCK", self.socket_dir.join("daemon.lock"))
                .env("FLAZSH_DIRENV", "")
                .env_remove("FLAZSH_SOCKET")
                .stdout(Stdio::null())
                .stderr(Stdio::from(
                    File::create(self.dir.join("daemon.log")).unwrap(),
                ))
                .spawn()
                .unwrap(),
        );
        support::wait_for_listener(&self.socket, DEADLINE);
        daemon
    }
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Parse `key=value` lines.
fn pairs(output: &Output) -> BTreeMap<String, String> {
    assert!(output.status.success(), "shell failed: {}", text(output));
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

// ---------------------------------------------------------------- PTY shell

struct Pty {
    child: Child,
    master: Option<File>,
    output: Vec<u8>,
    commands: usize,
    ready: PathBuf,
    dir: PathBuf,
    /// zsh sends xtrace of a redirected block to its fd 2, so tracing runs
    /// must not merge stderr into the capture file.
    merge_stderr: bool,
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        drop(self.master.take());
        let _ = self.child.wait();
    }
}

impl Pty {
    fn start(fixture: &Fixture, socket: &Path, vars: &[(&str, &str)]) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 32,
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
        for descriptor in [master, slave] {
            // SAFETY: fd is an open descriptor owned by this test; F_SETFD takes an integer flag, no pointer.
            assert_eq!(
                // SAFETY: fd is an open descriptor owned by this test; F_SETFD takes an integer flag, no pointer.
                unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        // SAFETY: the fd was just returned by openpty and has no other owner, so File takes sole ownership.
        let slave = unsafe { File::from_raw_fd(slave) };
        let _ = fs::remove_file(&fixture.ready);
        let mut command = fixture.command(None, socket);
        for (name, value) in vars {
            command.env(name, value);
        }
        command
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
        let mut pty = Self {
            child: command.spawn().unwrap(),
            // SAFETY: the fd was just returned by openpty and has no other owner, so File takes sole ownership.
            master: Some(unsafe { File::from_raw_fd(master) }),
            output: vec![],
            commands: 0,
            merge_stderr: true,
            ready: fixture.ready.clone(),
            dir: fixture.dir.clone(),
        };
        pty.wait_ready(0);
        pty
    }

    fn pump(&mut self) {
        let mut poll = libc::pollfd {
            fd: self.master.as_ref().unwrap().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the pointer is to one live, initialised pollfd and nfds is 1.
        if unsafe { libc::poll(&mut poll, 1, 10) } > 0 {
            let mut bytes = [0u8; 16384];
            if let Ok(length) = self.master.as_mut().unwrap().read(&mut bytes) {
                self.output.extend_from_slice(&bytes[..length]);
                // fzf-style cursor position query; a raw PTY has no emulator.
                if bytes[..length].windows(4).any(|part| part == b"\x1b[6n") {
                    self.master
                        .as_mut()
                        .unwrap()
                        .write_all(b"\x1b[20;1R")
                        .unwrap();
                }
            }
        }
    }

    fn tail(&self) -> String {
        String::from_utf8_lossy(&self.output[self.output.len().saturating_sub(2500)..]).into_owned()
    }

    fn ready_count(&self) -> usize {
        fs::read_to_string(&self.ready)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    /// Block until the editor has started a line more often than `after` times.
    fn wait_ready(&mut self, after: usize) {
        let deadline = Instant::now() + DEADLINE;
        while self.ready_count() <= after {
            self.pump();
            assert!(
                Instant::now() < deadline,
                "shell never reached the editor; tail {:?}",
                self.tail()
            );
        }
    }

    /// Type one command line; returns (exit status, combined output). Data goes
    /// through files so terminal echo and prompt painting cannot confuse parsing.
    fn exec(&mut self, line: &str) -> (i32, String) {
        self.commands += 1;
        let out = self.dir.join(format!("out.{}", self.commands));
        let done = self.dir.join(format!("done.{}", self.commands));
        let seen = self.ready_count();
        let merge = if self.merge_stderr { " 2>&1" } else { "" };
        let typed = format!(
            "{{ {line}; }} >| {}{merge}; print -r -- $? >| {}\r",
            quote(&out),
            quote(&done)
        );
        // Written from a thread while the loop below reads. A terminal buffers about 1 KiB each
        // way on macOS: a longer line written first leaves zsh blocked echoing it and us blocked
        // writing it.
        let mut input = self.master.as_ref().unwrap().try_clone().unwrap();
        let writer = std::thread::spawn(move || input.write_all(typed.as_bytes()));
        let deadline = Instant::now() + DEADLINE;
        while !done.exists() {
            self.pump();
            assert!(
                Instant::now() < deadline,
                "command {line:?} never finished; tail {:?}",
                self.tail()
            );
        }
        writer.join().unwrap().unwrap();
        self.wait_ready(seen);
        let status = fs::read_to_string(&done).unwrap().trim().parse().unwrap();
        (status, fs::read_to_string(&out).unwrap_or_default())
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

// ------------------------------------------------------------------- tests

fn dump_options() -> &'static str {
    "for k in ${(ok)options}; do [[ $k == local(options|traps|loops|patterns) ]] || print -r -- opt:$k=$options[$k]; done"
}

fn option_map(map: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    map.iter()
        .filter_map(|(k, v)| k.strip_prefix("opt:").map(|k| (k.to_owned(), v.clone())))
        .collect()
}

fn diff(left: &BTreeMap<String, String>, right: &BTreeMap<String, String>) -> String {
    let mut lines = vec![];
    for key in left
        .keys()
        .chain(right.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        if left.get(key) != right.get(key) {
            lines.push(format!(
                "{key}: flazsh={:?} legacy={:?}",
                left.get(key),
                right.get(key)
            ));
        }
    }
    lines.join("\n")
}

#[test]
#[ignore = "requires built flazsh.so; sandboxed non-PTY and PTY zsh with temp daemon"]
fn candidate_flow_keeps_promptsubst_prompt_and_every_legacy_option() {
    let fx = Fixture::new("options");
    let script = format!(
        "zmodload -e flazsh && print loaded=1 || print loaded=0; print -r -- rendered=\"$(print -P -- \"$PROMPT\")\"; print -r -- raw=$PROMPT; {}",
        dump_options()
    );
    let flazsh = pairs(&fx.run(&[], &script));
    assert_eq!(
        flazsh["loaded"], "1",
        "flazsh must be active in the candidate flow"
    );
    assert_eq!(flazsh["opt:promptsubst"], "on");
    assert_eq!(flazsh["opt:promptpercent"], "on");
    assert_eq!(flazsh["raw"], "${_FLAZSH_PROMPT:-%~ %# }");
    assert!(
        !flazsh["rendered"].contains("${_FLAZSH") && !flazsh["rendered"].is_empty(),
        "prompt did not render: {:?}",
        flazsh["rendered"]
    );
    assert!(
        !fx.dir.join("legacy-ran").exists(),
        "legacy rc ran although flazsh loaded"
    );
    let legacy = pairs(&fx.run_legacy(dump_options()));
    let (a, b) = (option_map(&flazsh), option_map(&legacy));
    assert!(a.len() > 150, "option dump looks truncated: {}", a.len());
    assert_eq!(
        a,
        b,
        "option mismatch (flazsh vs plain-zsh legacy):\n{}",
        diff(&a, &b)
    );

    // Real PTY: same parity (zle/monitor on) and the painted prompt is rendered.
    let _daemon = fx.spawn_daemon();
    let mut shell = Pty::start(&fx, &fx.socket, &[]);
    let (status, out) = shell.exec(&format!("{}; print -rP -- prompt:$PROMPT", dump_options()));
    assert_eq!(status, 0, "{out}");
    let pty_flazsh: BTreeMap<String, String> = out
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    drop(shell);
    let legacy_dir = fx.home.join("legacy-zdotdir");
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::write(
        legacy_dir.join(".zshrc"),
        fs::read_to_string(fx.home.join(".zshrc.pre-flazsh")).unwrap(),
    )
    .unwrap();
    let command_env: Vec<(&str, String)> =
        vec![("ZDOTDIR", legacy_dir.to_string_lossy().into_owned())];
    let vars: Vec<(&str, &str)> = command_env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    // The legacy PTY shell has no candidate, so no flazsh readiness hook: reuse
    // the editor hook by appending it to its rc.
    let mut rc = fs::read_to_string(legacy_dir.join(".zshrc")).unwrap();
    rc.push_str(&format!(
        "zmodload zsh/zle\ntypeset -gi _T_N=0\n_t_ready() {{ print -r -- $((++_T_N)) >| {} }}\nautoload -Uz add-zle-hook-widget\nadd-zle-hook-widget line-init _t_ready\n",
        quote(&fx.ready)
    ));
    fs::write(legacy_dir.join(".zshrc"), rc).unwrap();
    let mut plain = Pty::start(&fx, &fx.no_daemon_socket(), &vars);
    let (status, out) = plain.exec(dump_options());
    assert_eq!(status, 0, "{out}");
    let pty_legacy: BTreeMap<String, String> = out
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let (a, b) = (option_map(&pty_flazsh), option_map(&pty_legacy));
    assert!(a.len() > 150, "PTY option dump truncated: {}", a.len());
    assert_eq!(
        a,
        b,
        "PTY option mismatch (flazsh vs plain-zsh legacy):\n{}",
        diff(&a, &b)
    );
}

#[test]
#[ignore = "requires built flazsh.so; real PTY with temp daemon"]
fn pty_prompt_line_never_shows_literal_prompt_variable() {
    let fx = Fixture::new("prompt");
    let _daemon = fx.spawn_daemon();
    let mut shell = Pty::start(&fx, &fx.socket, &[]);
    // Let the daemon prompt arrive and repaint at least once.
    let deadline = Instant::now() + DEADLINE;
    loop {
        let (_, out) = shell.exec("print -r -- len=${#_FLAZSH_PROMPT}");
        if out.trim() != "len=0" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "daemon prompt never arrived; tail {:?}",
            shell.tail()
        );
    }
    let painted = String::from_utf8_lossy(&shell.output).into_owned();
    assert!(
        !painted.contains("${_FLAZSH"),
        "literal prompt variable painted: {:?}",
        shell.tail()
    );
    assert!(
        !painted.contains("_FLAZSH_PROMPT:-"),
        "literal fallback painted: {:?}",
        shell.tail()
    );
}

fn assert_no_legacy_fallback(name: &str, vars: &[(&str, &str)], prepare: impl FnOnce(&Fixture)) {
    let fx = Fixture::new(name);
    prepare(&fx);
    let output = fx.run(
        vars,
        "zmodload -e flazsh && print loaded=1 || print loaded=0; print -r -- prompt=$PROMPT; print -r -- cpu=$CPUTYPE; print -r -- pid=${_FLAZSH_RUNTIME_PID:-none}",
    );
    let got = pairs(&output);
    assert!(
        !fx.dir.join("legacy-ran").exists(),
        "{name}: retired legacy config executed"
    );
    if name.starts_with("disable-") || name == "x86_64" {
        assert_eq!(
            got["loaded"], "1",
            "{name}: obsolete override disabled the installed runtime"
        );
    } else {
        assert!(
            !output.stderr.is_empty(),
            "{name}: missing assets must produce a diagnostic"
        );
    }
}

#[test]
#[ignore = "requires built flazsh.so; sandboxed zsh"]
fn final_cutover_ignores_retired_switches_and_never_replays_legacy_rc() {
    // Positive control: with nothing wrong the candidate must NOT fall back.
    let fx = Fixture::new("control");
    let got = pairs(&fx.run(
        &[],
        "zmodload -e flazsh && print loaded=1 || print loaded=0",
    ));
    assert_eq!(got["loaded"], "1");
    assert!(!fx.dir.join("legacy-ran").exists());
    drop(fx);

    assert_no_legacy_fallback("disable-env", &[("FLAZSH_DISABLE", "1")], |_| {});
    assert_no_legacy_fallback("disable-file", &[], |fx| {
        fs::write(fx.flazsh_home.join("disable"), "").unwrap()
    });
    assert_no_legacy_fallback("missing-module", &[], |fx| {
        fs::remove_file(fx.flazsh_home.join("runtime/flazsh.so")).unwrap()
    });
    assert_no_legacy_fallback("missing-runtime-init", &[], |fx| {
        fs::remove_file(fx.flazsh_home.join("runtime/init.zsh")).unwrap()
    });
    assert_no_legacy_fallback("missing-store", &[], |fx| {
        let _ = Command::new("/bin/chmod")
            .args(["-R", "u+w"])
            .arg(fx.flazsh_home.join("store"))
            .status();
        fs::remove_dir_all(fx.flazsh_home.join("store")).unwrap()
    });
    assert_no_legacy_fallback("missing-assets-dir", &[], |fx| {
        fs::remove_dir_all(fx.flazsh_home.join("runtime")).unwrap()
    });
    // CPUTYPE is set by zsh itself at startup; .zshenv overrides it like an
    // Intel host would report it before ~/.zshrc runs.
    assert_no_legacy_fallback("x86_64", &[], |fx| {
        fs::write(fx.home.join(".zshenv"), "CPUTYPE=x86_64\n").unwrap()
    });
}

#[test]
#[ignore = "requires built flazsh.so; sandboxed zsh"]
fn rm_mv_stat_stay_external_and_only_mkdir_becomes_builtin() {
    let fx = Fixture::new("builtins");
    let script = "for c in rm mv stat ln chmod chown chgrp rmdir sync mkdir; do print -r -- \"cmd:$c=${${$(whence -w $c)}##*: }\"; done; \
                  zmodload -e zsh/stat && print statmod=1 || print statmod=0; print -r -- builtins=${(j: :)${(ok)builtins}}; \
                  print -r -- path:rm=$(whence -p rm); zmodload -e flazsh && print loaded=1";
    let got = pairs(&fx.run(&[], script));
    assert_eq!(got["loaded"], "1");
    for command in [
        "rm", "mv", "stat", "ln", "chmod", "chown", "chgrp", "rmdir", "sync",
    ] {
        assert_eq!(
            got[&format!("cmd:{command}")],
            "command",
            "{command} must stay external: {got:?}"
        );
    }
    assert_eq!(
        got["cmd:mkdir"], "builtin",
        "init.zsh loads only zsh/files b:mkdir"
    );
    assert_eq!(got["statmod"], "0", "zsh/stat must not be loaded");
    // Every builtin beyond the legacy shell's is accounted for: mkdir, the
    // flazsh module and the zsh/system + zsh/datetime helpers init.zsh loads.
    let legacy = pairs(&fx.run_legacy(
        "print -r -- builtins=${(j: :)${(ok)builtins}}; print -r -- path:rm=$(whence -p rm)",
    ));
    // The same system rm as the legacy shell's; a merged-/usr Linux finds it in /usr/bin first.
    assert_eq!(got["path:rm"], legacy["path:rm"]);
    assert!(got["path:rm"].ends_with("/bin/rm"), "{got:?}");
    let ours: Vec<&str> = got["builtins"].split(' ').collect();
    let theirs: Vec<&str> = legacy["builtins"].split(' ').collect();
    let expected = [
        "flazsh", "mkdir", "strftime", "syserror", "sysopen", "sysread", "sysseek", "syswrite",
        "zsystem",
    ];
    let extra: Vec<&&str> = ours.iter().filter(|b| !theirs.contains(b)).collect();
    assert!(
        extra.iter().all(|b| expected.contains(b)),
        "unexpected extra builtins {extra:?}"
    );
    let lost: Vec<&&str> = theirs.iter().filter(|b| !ours.contains(b)).collect();
    assert!(lost.is_empty(), "builtins lost versus legacy: {lost:?}");
}

#[test]
#[ignore = "requires built flazsh.so; real PTY, temp daemon started after the shell"]
fn daemon_down_at_start_prompts_runs_commands_and_reconnects_without_restart() {
    let fx = Fixture::new("daemon-down");
    assert!(!fx.socket.exists());
    let mut shell = Pty::start(&fx, &fx.socket, &[]);
    // Fallback prompt `%~ %# ` rendered (cwd is ~/work) and nothing literal.
    let painted = String::from_utf8_lossy(&shell.output).into_owned();
    assert!(
        painted.contains("~/work % "),
        "fallback prompt not painted: {:?}",
        shell.tail()
    );
    assert!(
        !painted.contains("${_FLAZSH"),
        "literal prompt painted: {:?}",
        shell.tail()
    );
    let (status, out) = shell.exec("print -r -- sum=$((6*7)); (exit 3)");
    assert_eq!(
        (status, out.trim()),
        (3, "sum=42"),
        "shell unusable without daemon"
    );
    let (status, out) = shell.exec("print -r -- connected=${_FLAZSH_CONNECTED:-0} pid=$$");
    assert_eq!(status, 0);
    assert!(out.contains("connected=0"), "{out}");
    let shell_pid = out.split("pid=").nth(1).unwrap().trim().to_owned();
    // Start the daemon later; the same shell must pick it up.
    let _daemon = fx.spawn_daemon();
    let deadline = Instant::now() + DEADLINE;
    let reconnected = loop {
        let (_, out) = shell
            .exec("print -r -- connected=${_FLAZSH_CONNECTED:-0} len=${#_FLAZSH_PROMPT} pid=$$");
        if out.contains("connected=1") && !out.contains("len=0") {
            break out;
        }
        assert!(
            Instant::now() < deadline,
            "shell never reconnected to the late daemon: {out:?}; tail {:?}; daemon log {:?}",
            shell.tail(),
            fs::read_to_string(fx.dir.join("daemon.log")).unwrap_or_default()
        );
    };
    assert!(
        reconnected.contains(&format!("pid={shell_pid}")),
        "shell was restarted"
    );
    let (status, out) = shell.exec("flazsh status");
    assert_eq!(status, 0, "flazsh status failed: {out}");
}

// ------------------------------------------------------------ fork counting

/// One fork == one process the shell creates. Method (no root needed): xtrace
/// the whole session to a file with PS4 carrying the real pid. A fork is either
/// (a) a distinct pid other than the interactive shell's (command substitution,
/// pipeline component, background job) or (b) a traced simple command in the
/// shell's own pid whose command word resolves to an external command, which
/// zsh runs by fork+exec. Words are classified by `whence -w` in the same shell.
/// Windows are delimited by `: @@MARKn` markers from a trailing precmd hook:
/// window 0 = startup (all rc files, init, first precmd), window 1 = one full
/// prompt cycle (typed command `:`, preexec, command, precmd, prompt hooks).
/// Limit: forks made inside the C module or its helpers are invisible to
/// xtrace; the lingering-children assertion covers helpers that outlive the
/// window.
struct Trace {
    startup_forks: usize,
    prompt_forks: usize,
    externals: Vec<String>,
}

fn count_forks(
    window: &[&str],
    main_pid: &str,
    external: &dyn Fn(&str) -> bool,
) -> (usize, Vec<String>) {
    let mut pids = std::collections::BTreeSet::new();
    let mut externals = vec![];
    for line in window {
        let Some(rest) = line.strip_prefix("@@X pid=") else {
            continue;
        };
        let Some((pid, rest)) = rest.split_once(' ') else {
            continue;
        };
        if pid != main_pid {
            pids.insert(pid.to_owned());
            continue;
        }
        let command = rest.split_once("> ").map(|(_, c)| c).unwrap_or("");
        let word = command.split_whitespace().next().unwrap_or("");
        if !word.is_empty() && external(word) {
            externals.push(word.to_owned());
        }
    }
    (pids.len() + externals.len(), externals)
}

fn measure_forks(fx: &Fixture, socket: &Path) -> Trace {
    let trace = fx.dir.join("xtrace.log");
    fs::write(
        fx.home.join(".zshenv"),
        format!(
            "zmodload zsh/system\nsetopt promptsubst\nPS4='@@X pid=${{sysparams[pid]}} %N:%i> '\nexec 2>>{}\nsetopt xtrace\n",
            quote(&trace)
        ),
    )
    .unwrap();
    let mut shell = Pty::start(fx, socket, &[]);
    shell.merge_stderr = false;
    // A prompt cycle with only the builtin `:` typed; its own markers bound it.
    let cycle = shell.exec(":");
    assert_eq!(cycle.0, 0);
    // Instrument self-check: a command with a known fork cost (comsub, external
    // command, pipeline) must be visible to the counter in the next window.
    let control = shell.exec("print -r -- ${$(print hi)}; /usr/bin/true; print x | cat");
    assert_eq!(control.0, 0, "{}", control.1);
    // Resolve every command word seen in the shell's own pid.
    let log = fs::read_to_string(&trace).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    let marker = |n: usize| {
        lines
            .iter()
            .position(|l| l.ends_with(&format!("> : @@MARK{n}")))
    };
    let (first, second, third) = (
        marker(1).expect("no MARK1 in trace"),
        marker(2).expect("no MARK2 in trace"),
        marker(3).expect("no MARK3 in trace"),
    );
    let main = shell.pid().to_string();
    // zsh runs under sandbox-exec -> arch -> zsh via exec: pid is stable. The
    // trace's first line carries the interactive shell's pid.
    let main_pid = lines
        .iter()
        .find_map(|l| {
            l.strip_prefix("@@X pid=")?
                .split_once(' ')
                .map(|(p, _)| p.to_owned())
        })
        .expect("empty trace");
    assert_eq!(
        main_pid, main,
        "traced pid is not the spawned shell (exec chain changed?)"
    );
    let mut words = std::collections::BTreeSet::new();
    for line in &lines {
        if let Some(rest) = line.strip_prefix(&format!("@@X pid={main_pid} ")) {
            if let Some((_, command)) = rest.split_once("> ") {
                if let Some(word) = command.split_whitespace().next() {
                    words.insert(word.to_owned());
                }
            }
        }
    }
    let list = words
        .iter()
        .map(|w| quote(Path::new(w)))
        .collect::<Vec<_>>()
        .join(" ");
    let (status, out) = shell.exec(&format!(
        "for w in {list}; do print -r -- \"$w=${{$(whence -w -- $w 2>/dev/null)##*: }}\"; done"
    ));
    assert_eq!(status, 0, "{out}");
    let kinds: BTreeMap<&str, &str> = out.lines().filter_map(|l| l.rsplit_once('=')).collect();
    let external = |word: &str| kinds.get(word).copied() == Some("command");
    let (startup_forks, mut externals) = count_forks(&lines[..first], &main_pid, &external);
    let (prompt_forks, more) = count_forks(&lines[first..second], &main_pid, &external);
    externals.extend(more);
    let (control_forks, _) = count_forks(&lines[second..third], &main_pid, &external);
    assert!(
        control_forks >= 3,
        "fork counter is blind: control command counted {control_forks} (<3)"
    );
    // Nothing flazsh-owned may linger as a child of the shell.
    let children = Command::new("/usr/bin/pgrep")
        .args(["-P", &main])
        .output()
        .unwrap();
    let lingering = String::from_utf8_lossy(&children.stdout).lines().count();
    assert_eq!(
        lingering,
        0,
        "children linger after startup: {}",
        String::from_utf8_lossy(&children.stdout)
    );
    Trace {
        startup_forks,
        prompt_forks,
        externals,
    }
}

#[test]
#[ignore = "requires built flazsh.so; real PTY, xtrace pid accounting"]
fn startup_and_prompt_fork_counts_stay_under_ceiling() {
    // Zero forks, with and without a daemon, so one new `$(...)` or external on
    // the startup or prompt path trips it (xtrace-visible forks).
    const STARTUP_CEILING: usize = 0;
    const PROMPT_CEILING: usize = 0;
    for daemon in [true, false] {
        let fx = Fixture::new(if daemon { "forks-up" } else { "forks-down" });
        let _daemon = daemon.then(|| fx.spawn_daemon());
        let socket = if daemon {
            fx.socket.clone()
        } else {
            fx.no_daemon_socket()
        };
        let trace = measure_forks(&fx, &socket);
        eprintln!(
            "FORKS daemon={daemon} startup={} prompt_cycle={} externals={:?}",
            trace.startup_forks, trace.prompt_forks, trace.externals
        );
        assert_eq!(
            trace.startup_forks, STARTUP_CEILING,
            "daemon={daemon} startup forks: {:?}",
            trace.externals
        );
        assert_eq!(
            trace.prompt_forks, PROMPT_CEILING,
            "daemon={daemon} prompt forks: {:?}",
            trace.externals
        );
    }
}

// ------------------------------------------------- allocator re-exec guard
//
// `flazsh-module/allocator.zsh` re-executes an interactive shell once with
// MallocSpaceEfficient=1. These shells need only zsh and the guard (a private
// HOME and ZDOTDIR), not the module or a daemon. Evidence of the allocator is
// vmmap: the space-efficient allocator has no MALLOC_NANO region.

/// The exact line the live `~/.zshenv` needs (also quoted in allocator.zsh).
const GUARD_LINE: &str = "[[ -o interactive && -r $HOME/.local/share/flazsh/runtime/allocator.zsh ]] && builtin source $HOME/.local/share/flazsh/runtime/allocator.zsh";

// Ubuntu's /etc/zsh/zshrc runs compinit, which stops at a question when it finds insecure directories.
const GUARD_ZSHENV: &str = r#"skip_global_compinit=1
print -r -- "zshenv pid=$$ mse=${MallocSpaceEfficient:-unset}" >> $COUNTER
[[ -z $BASELINE ]] && GUARD_LINE
"#;

const GUARD_ZSHRC: &str = r#"unset HISTFILE; PROMPT='%# '
_probe() {
  { print -r -- "pid=$$ argv0=$ZSH_ARGZERO shlvl=$SHLVL flags=$- mse=${MallocSpaceEfficient:-unset}"
    local k; for k in ${(ok)options}; do [[ $k == local* ]] || print -r -- "opt:$k=$options[$k]"; done } >| $STATE
  print -r -- ready >| $READY
}
precmd_functions+=(_probe)
"#;

struct GuardShell {
    dir: PathBuf,
    child: Child,
    master: Option<File>,
}

impl Drop for GuardShell {
    fn drop(&mut self) {
        let _ = self.child.kill();
        drop(self.master.take());
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[derive(Default)]
struct Launch<'a> {
    argv0: Option<&'a str>,
    args: &'a [&'a str],
    env: &'a [(&'a str, &'a str)],
    baseline: bool,
    /// stdin from /dev/null instead of the terminal.
    stdin_null: bool,
}

impl GuardShell {
    fn start(name: &str, launch: &Launch) -> Self {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = support::scratch_root().join(format!(
            "alloc-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let runtime = dir.join("home/.local/share/flazsh/runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::create_dir_all(dir.join("zd")).unwrap();
        fs::copy(
            root().join("flazsh-module/allocator.zsh"),
            runtime.join("allocator.zsh"),
        )
        .unwrap();
        fs::write(
            dir.join("zd/.zshenv"),
            GUARD_ZSHENV.replace("GUARD_LINE", GUARD_LINE),
        )
        .unwrap();
        fs::write(dir.join("zd/.zshrc"), GUARD_ZSHRC).unwrap();
        fs::write(dir.join("script.zsh"), "exit 0\n").unwrap();
        let dir = dir.canonicalize().unwrap();

        let (mut master, mut slave) = (-1, -1);
        // SAFETY: master and slave are valid out-pointers to c_ints; the termios pointer may be null and the winsize pointer is null or live.
        assert_eq!(
            // SAFETY: master and slave are valid out-pointers to c_ints; the termios pointer may be null and the winsize pointer is null or live.
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        for descriptor in [master, slave] {
            // SAFETY: fd is an open descriptor owned by this test; F_SETFD takes an integer flag, no pointer.
            unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        // SAFETY: the fd was just returned by openpty and has no other owner, so File takes sole ownership.
        let slave = unsafe { File::from_raw_fd(slave) };
        let mut command = Command::new("/bin/zsh");
        if let Some(argv0) = launch.argv0 {
            command.arg0(argv0);
        }
        command
            .args(launch.args)
            .current_dir(&dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", dir.join("home"))
            .env("ZDOTDIR", dir.join("zd"))
            .env("TERM", "xterm-256color")
            .env("COUNTER", dir.join("counter"))
            .env("STATE", dir.join("state"))
            .env("READY", dir.join("ready"))
            .stdin(if launch.stdin_null {
                Stdio::null()
            } else {
                Stdio::from(slave.try_clone().unwrap())
            })
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        if launch.baseline {
            command.env("BASELINE", "1");
        }
        for (name, value) in launch.env {
            command.env(name, value);
        }
        // SAFETY: the pre_exec closure calls only async-signal-safe functions (setsid, ioctl) and allocates nothing.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(1, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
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
            dir,
        }
    }

    /// Keep the terminal drained and answer cursor queries until `done`.
    fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + DEADLINE;
        while !done(self) {
            let mut poll = libc::pollfd {
                fd: self.master.as_ref().unwrap().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: the pointer is to one live, initialised pollfd and nfds is 1.
            if unsafe { libc::poll(&mut poll, 1, 20) } > 0 {
                let mut bytes = [0u8; 4096];
                let _ = self.master.as_mut().unwrap().read(&mut bytes);
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
        }
    }

    fn ready(&mut self) {
        self.wait("first prompt", |s| s.dir.join("ready").exists());
    }

    /// Startup ran and the shell is past any re-exec point. Some of these shells
    /// (stdin from /dev/null) never exit on their own, so settle, then drop kills it.
    fn finish(&mut self) {
        self.wait("startup", |s| s.dir.join("counter").exists());
        std::thread::sleep(Duration::from_millis(700));
    }

    /// One counter line per .zshenv run: how many times startup ran.
    fn runs(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("counter"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn state(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("state"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// True when vmmap shows the nano zone (the default allocator). vmmap under load can fail or
    /// print nothing for a live process; an empty answer read as "no nano zone" made the baseline
    /// check flaky (F33) and would also pass the lean-allocator check by accident. So only a
    /// complete summary (the REGION TYPE table) counts, retried until the deadline.
    fn has_nano_zone(&self) -> bool {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let out = Command::new("/usr/bin/vmmap")
                .args(["-summary", &self.child.id().to_string()])
                .output()
                .unwrap();
            let summary = String::from_utf8_lossy(&out.stdout);
            if summary.contains("REGION TYPE") {
                // Older macOS names the region MALLOC_NANO; current releases print "Malloc Nano metadata".
                return summary.contains("MALLOC_NANO") || summary.contains("Malloc Nano");
            }
            assert!(
                Instant::now() < deadline,
                "vmmap gave no summary for pid {}: {}",
                self.child.id(),
                String::from_utf8_lossy(&out.stderr)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn type_line(&mut self, line: &str) {
        self.master
            .as_mut()
            .unwrap()
            .write_all(format!("{line}\r").as_bytes())
            .unwrap();
    }
}

/// `state` minus the pid, the one value that legitimately differs per run.
fn same_shape(state: &[String]) -> Vec<String> {
    state
        .iter()
        .map(|line| {
            line.split_whitespace()
                .filter(|word| !word.starts_with("pid="))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "the allocator guard is macOS-only (MallocNanoZone re-exec, vmmap)"
)]
fn guard_reproduces_each_invocation_exactly_and_runs_on_the_lean_allocator() {
    let cases: [(&str, Option<&str>, &[&str]); 4] = [
        ("login-flag", None, &["-l"]),
        ("login-argv0", Some("-zsh"), &[]),
        ("interactive", None, &["-i"]),
        // An extra option is not the plain-start state: the guard must skip,
        // and the shell must keep the option.
        ("extra-option", None, &["-i", "-o", "nobeep"]),
    ];
    for (name, argv0, args) in cases {
        let base = Launch {
            argv0,
            args,
            baseline: true,
            ..Launch::default()
        };
        let mut plain = GuardShell::start(&format!("{name}-base"), &base);
        plain.ready();
        let mut guarded = GuardShell::start(
            &format!("{name}-guard"),
            &Launch {
                baseline: false,
                ..base
            },
        );
        guarded.ready();
        assert_eq!(
            same_shape(&plain.state()),
            same_shape(&guarded.state()),
            "{name}: argv0, login status or option state differ"
        );
        assert!(plain.has_nano_zone(), "{name}: baseline should be default");
        let runs = guarded.runs();
        if name == "extra-option" {
            assert_eq!(runs.len(), 1, "{name}: must not re-exec: {runs:?}");
            assert!(guarded.has_nano_zone());
            continue;
        }
        assert_eq!(runs.len(), 2, "{name}: re-exec once: {runs:?}");
        assert!(runs[0].ends_with("mse=unset"), "{name}: {runs:?}");
        assert!(runs[1].ends_with("mse=1"), "{name}: {runs:?}");
        let pid = guarded.child.id();
        assert!(
            runs.iter().all(|run| run.contains(&format!("pid={pid} "))),
            "{name}: the pid must not change: {runs:?} vs {pid}"
        );
        assert!(
            !guarded.has_nano_zone(),
            "{name}: shell should be on the space-efficient allocator"
        );
        let state = guarded.state();
        assert!(
            state[0].contains("mse=unset"),
            "{name}: variable left in the shell: {}",
            state[0]
        );
    }
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "the allocator guard is macOS-only (MallocNanoZone re-exec, vmmap)"
)]
fn guard_skips_when_the_invocation_is_not_a_plain_interactive_start() {
    let mut cases: Vec<(&str, Launch)> = vec![
        (
            "command-string",
            Launch {
                args: &["-i", "-c", "exit 0"],
                ..Launch::default()
            },
        ),
        (
            "script-argument",
            Launch {
                args: &["-i", "script.zsh"],
                ..Launch::default()
            },
        ),
        (
            "positional-argument",
            Launch {
                args: &["-i", "-s", "one"],
                stdin_null: true,
                ..Launch::default()
            },
        ),
        (
            "stdin-not-a-terminal",
            Launch {
                args: &["-i"],
                stdin_null: true,
                ..Launch::default()
            },
        ),
    ];
    cases.push((
        "variable-already-set",
        Launch {
            args: &["-i"],
            env: &[("MallocSpaceEfficient", "1")],
            ..Launch::default()
        },
    ));
    for (name, launch) in &cases {
        let mut shell = GuardShell::start(name, launch);
        if *name == "variable-already-set" {
            shell.ready();
            // Launched lean: it stays lean, and the variable is gone for children.
            assert!(!shell.has_nano_zone(), "{name}");
            assert!(shell.state()[0].contains("mse=unset"), "{name}");
        } else {
            shell.finish();
        }
        let runs = shell.runs();
        assert_eq!(runs.len(), 1, "{name}: must not re-exec: {runs:?}");
    }
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "the allocator guard is macOS-only (MallocNanoZone re-exec, vmmap)"
)]
fn children_of_the_final_shell_do_not_inherit_the_variable() {
    let mut shell = GuardShell::start(
        "child-env",
        &Launch {
            args: &["-l"],
            ..Launch::default()
        },
    );
    shell.ready();
    assert_eq!(shell.runs().len(), 2);
    let out = shell.dir.join("child-env");
    // Write then rename, so the file appears only once `env` has finished.
    let partial = shell.dir.join("child-env.partial");
    shell.type_line(&format!(
        "/usr/bin/env >| '{}' && mv '{}' '{}'",
        partial.display(),
        partial.display(),
        out.display()
    ));
    shell.wait("child output", |_| out.exists());
    let env = fs::read_to_string(&out).unwrap();
    assert!(env.contains("HOME="), "child ran: {env}");
    assert!(
        !env.contains("MallocSpaceEfficient") && !env.contains("FLAZSH_LEAN_TRIED"),
        "leaked: {env}"
    );
}

#[test]
fn marker_alone_stops_a_reexec_loop_and_reaches_no_child() {
    // The allocator variable is absent (something stripped it); the marker must
    // still prevent any exec, and neither variable may reach a child.
    let mut shell = GuardShell::start(
        "marker",
        &Launch {
            args: &["-l"],
            env: &[("FLAZSH_LEAN_TRIED", "1")],
            ..Launch::default()
        },
    );
    shell.ready();
    assert_eq!(shell.runs().len(), 1, "{:?}", shell.runs());
    let out = shell.dir.join("child-env");
    // Write then rename, so the file appears only once `env` has finished.
    let partial = shell.dir.join("child-env.partial");
    shell.type_line(&format!(
        "/usr/bin/env >| '{}' && mv '{}' '{}'",
        partial.display(),
        partial.display(),
        out.display()
    ));
    shell.wait("child output", |_| out.exists());
    let env = fs::read_to_string(&out).unwrap();
    assert!(env.contains("HOME="), "child ran: {env}");
    assert!(
        !env.contains("MallocSpaceEfficient") && !env.contains("FLAZSH_LEAN_TRIED"),
        "{env}"
    );
}
