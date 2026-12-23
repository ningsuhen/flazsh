//! Fresh compiled-profile runtime acceptance; opt-in, isolated controlling PTY.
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
/// How long a capture may take before the test fails. Long, for a loaded host.
const DEADLINE: Duration = Duration::from_secs(20);
struct Shell {
    child: Child,
    master: Option<File>,
    output: Vec<u8>,
    stage: &'static str,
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
impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.child.kill();
        drop(self.master.take());
        let _ = self.child.wait();
    }
}
impl Shell {
    fn start(directory: &Path, socket: &Path) -> Self {
        Self::with_startup(directory, socket, false)
    }
    fn cold_start(directory: &Path, socket: &Path) -> Self {
        Self::with_startup(directory, socket, true)
    }
    fn with_startup(directory: &Path, socket: &Path, cold: bool) -> Self {
        let policy = directory.join("read-only-home.sb");
        let literal = |path: &Path| {
            path.to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
        };
        fs::write(&policy,format!("(version 1)\n(allow default)\n(deny file-write* (subpath \"{}\"))\n(allow file-write* (subpath \"{}\"))\n(deny process-exec (literal \"/usr/bin/ssh-agent\") (literal \"/usr/bin/ssh-add\"))\n",literal(&PathBuf::from(std::env::var_os("HOME").unwrap())),literal(directory))).unwrap();
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 32,
            // This suite checks every prompt segment; nested worktree paths
            // must not trigger the intentionally compact narrow layout.
            ws_col: 240,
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
        // macOS: sandboxed arm64 zsh, real HOME read-only. Linux has neither tool: HOME
        // becomes the fixture directory instead.
        let mut command = if cfg!(target_os = "macos") {
            let mut sandboxed = Command::new("/usr/bin/sandbox-exec");
            sandboxed
                .arg("-f")
                .arg(policy)
                .args(["/usr/bin/arch", "-arm64", "/bin/zsh"]);
            sandboxed
        } else {
            let mut plain = Command::new("/bin/zsh");
            plain.env("HOME", directory);
            plain
        };
        command.arg("-d");
        if cold {
            command.arg("-i").env("ZDOTDIR", directory.join("zdot"));
        } else {
            command.args(["-f", "-i"]);
        }
        command
            .current_dir(directory.join("work"))
            .env("TERM", "xterm-256color")
            .env("TMPDIR", directory)
            .env("FLAZSH_LOCK", (directory).join("daemon.lock"))
            .env("FLAZSH_SOCKET", socket)
            .env("HISTFILE", directory.join("shell-history"))
            .env("XDG_CACHE_HOME", directory.join("cache"))
            .env("XDG_STATE_HOME", directory.join("state"))
            .env("FZF_TMUX", "0")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("CLAUDECODE")
            .env_remove("DIRENV_DIFF")
            .env_remove("DIRENV_FILE")
            .env_remove("DIRENV_DIR")
            .env_remove("DIRENV_WATCHES")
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
            output: vec![],
            stage: "startup",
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
            let mut bytes = [0u8; 16384];
            if let Ok(length) = self.master.as_mut().unwrap().read(&mut bytes) {
                self.output.extend_from_slice(&bytes[..length]);
                // fzf's local height mode asks the terminal for cursor position.
                // A raw PTY has no emulator to answer the standard CPR query.
                if bytes[..length].windows(4).any(|part| part == b"\x1b[6n") {
                    self.send(b"\x1b[20;1R");
                }
            }
        }
    }
    fn wait(&mut self, needle: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            self.read();
            if self
                .output
                .windows(needle.len())
                .any(|bytes| bytes == needle)
            {
                return;
            }
        }
        panic!(
            "missing {:?}; terminal tail {:?}",
            String::from_utf8_lossy(needle),
            String::from_utf8_lossy(&self.output[self.output.len().saturating_sub(3000)..])
        );
    }
    fn capture(&mut self, directory: &Path) -> View {
        let marker = directory.join("capture.done");
        let _ = fs::remove_file(&marker);
        self.send(&[29]);
        let mut sent = Instant::now();
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            self.read();
            // A probe sent during precmd/canonical-mode transition can be flushed
            // before ZLE owns input. Retry the fixture widget, never the command, and rarely:
            // queued ^] bytes keep terminal input pending, and daemon replies then go unread.
            if sent.elapsed() > Duration::from_secs(1) {
                self.send(&[29]);
                sent = Instant::now();
            }
            if marker.exists() {
                return View {
                    buffer: fs::read_to_string(directory.join("buffer")).unwrap(),
                    ghost: fs::read_to_string(directory.join("ghost")).unwrap(),
                    cursor: fs::read_to_string(directory.join("cursor"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap(),
                    keymap: fs::read_to_string(directory.join("keymap")).unwrap(),
                    status: fs::read_to_string(directory.join("exit-status"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap(),
                    native_suffix: fs::read_to_string(directory.join("native-suffix")).unwrap(),
                    prompt_generation: fs::read_to_string(directory.join("prompt-generation"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap(),
                    right_prompt: fs::read_to_string(directory.join("right-prompt")).unwrap(),
                    directory: fs::read_to_string(directory.join("cwd")).unwrap(),
                    prompt: fs::read_to_string(directory.join("prompt")).unwrap(),
                    main_map: fs::read_to_string(directory.join("main-map")).unwrap(),
                    revisions: fs::read_to_string(directory.join("revisions")).unwrap(),
                    duration: fs::read_to_string(directory.join("duration"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap(),
                };
            }
        }
        panic!(
            "capture absent at {}; terminal tail {:?}",
            self.stage,
            String::from_utf8_lossy(&self.output[self.output.len().saturating_sub(2500)..])
        );
    }
    fn expect(&mut self, directory: &Path, check: impl Fn(&View) -> bool) -> View {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let view = self.capture(directory);
            if check(&view) {
                return view;
            }
            assert!(
                Instant::now() < deadline,
                "editor mismatch at {}: {view:?}; terminal tail {:?}",
                self.stage,
                String::from_utf8_lossy(&self.output[self.output.len().saturating_sub(2500)..])
            );
        }
    }
    fn cancel_line(&mut self, directory: &Path) {
        self.send(&[3]);
        self.expect(directory, |view| view.buffer.is_empty());
    }
    fn cold_capture(&mut self, directory: &Path) -> Vec<String> {
        let marker = directory.join("cold-capture.done");
        let _ = fs::remove_file(&marker);
        self.send(&[29]);
        let mut sent = Instant::now();
        let deadline = Instant::now() + DEADLINE;
        while !marker.exists() {
            self.read();
            if sent.elapsed() > Duration::from_secs(1) {
                self.send(&[29]);
                sent = Instant::now();
            }
            assert!(
                Instant::now() < deadline,
                "cold editor capture missing: {:?}",
                String::from_utf8_lossy(&self.output)
            );
        }
        fs::read_to_string(directory.join("cold-view"))
            .unwrap()
            .split('\0')
            .map(str::to_owned)
            .collect()
    }
}
#[derive(Debug)]
struct View {
    buffer: String,
    ghost: String,
    cursor: usize,
    keymap: String,
    status: i32,
    duration: u64,
    native_suffix: String,
    prompt_generation: u64,
    right_prompt: String,
    directory: String,
    prompt: String,
    main_map: String,
    revisions: String,
}
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}
/// Compiled profile from `flazsh-build` (FLAZSH_TEST_COMPILED_PROFILE or
/// `.tmp/real-config/store/current/init.zsh`). Building one needs a trusted
/// user zshrc, so tests skip loudly when it is absent.
fn compiled_profile() -> Option<PathBuf> {
    let profile = std::env::var_os("FLAZSH_TEST_COMPILED_PROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| root().join(".tmp/real-config/store/current/init.zsh"));
    match profile.canonicalize() {
        Ok(path) if path.is_file() => Some(path),
        _ => {
            eprintln!(
                "SKIPPED: no compiled profile at {}; build one with `flazsh-build TRUSTED_ZSHRC STORE` and set FLAZSH_TEST_COMPILED_PROFILE",
                profile.display()
            );
            None
        }
    }
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned()
}

#[test]
#[ignore = "requires built native module and FLAZSH_TEST_COMPILED_PROFILE; private cold-start ZDOTDIR PTY"]
fn compiled_profile_cold_start_initializes_completion_before_first_editor() {
    let root = root();
    let Some(profile) = compiled_profile() else {
        return;
    };
    let directory = support::scratch_root().join(format!("runtime-cold-{}", std::process::id()));
    for name in ["work", "zdot", "cache", "state", "data", "config/lib"] {
        fs::create_dir_all(directory.join(name)).unwrap();
    }
    fs::write(
        directory.join("work/cold-completion-target.txt"),
        "private fixture\n",
    )
    .unwrap();
    let database = directory.join("history.db");
    let mut history = History::open(&database).unwrap();
    let mut events = Vec::new();
    for repeat in 0..20 {
        let sequence = repeat * 2 + 1;
        events.push(Event {
            session: "cold-fixture".into(),
            sequence,
            kind: EventKind::Begin {
                command: b"clear".to_vec(),
                host: b"fixture".to_vec(),
                directory: directory
                    .join("work")
                    .as_os_str()
                    .as_encoded_bytes()
                    .to_vec(),
                started: 1_700_000_000_000,
            },
        });
        events.push(Event {
            session: "cold-fixture".into(),
            sequence: sequence + 1,
            kind: EventKind::End {
                begin_sequence: sequence,
                exit_status: 0,
                finished: 1_700_000_001_000,
            },
        });
    }
    history.commit(&events).unwrap();
    drop(history);
    let original = fs::read(&database).unwrap();
    // SAFETY: getuid has no preconditions and cannot fail.
    let socket = directory.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
    let daemon = Process(
        Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .current_dir(directory.join("work"))
            .env("TMPDIR", &directory)
            .env("FLAZSH_LOCK", directory.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &database)
            .env("FLAZSH_HISTORY_MODE", "read-only")
            .env("FLAZSH_DIRENV", "")
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                File::create(directory.join("daemon.log")).unwrap(),
            ))
            .spawn()
            .unwrap(),
    );
    support::wait_for_listener(&socket, Duration::from_secs(5));
    // Private .zshrc runs before the first ever precmd/ZLE, rather than being
    // sourced into an editor which already initialized system completion.
    fs::write(
        directory.join("zdot/.zshenv"),
        "unsetopt GLOBAL_RCS\nSAVEHIST=0\n",
    )
    .unwrap();
    fs::write(directory.join("zdot/.zshrc"),format!(r#"
builtin source {profile} || exit 81
HISTFILE={history};SAVEHIST=0;HISTDB_FILE={database}
export DIRENV_CONFIG={config} XDG_DATA_HOME={data} XDG_CACHE_HOME={cache} XDG_STATE_HOME={state} DIRENV_BASH=/bin/bash
FLAZSH_HISTORY_ENABLED=0;FLAZSH_ENV_ENABLED=0;FLAZSH_CTL={ctl}
source {adapter} || exit 82
_cold_first_editor() {{
  if [[ ! -e {first} ]];then
    local -i command_completion=0
    if [[ ${{(t)_comps}} == association* ]] && [[ -v '_comps[-command-]' ]];then command_completion=1;fi
    print -r -- "${{+functions[compdef]}} $command_completion ${{+nameddirs[autocomplete]}}" >| {first}
    bindkey -M main '^R' >| {history_binding}
    bindkey -M main '^@' >| {accept_binding}
    print -r -- COLD_FIRST_EDITOR
  fi
}}
_cold_capture() {{ if [[ -e {done} ]] || (( PENDING ));then return 0;fi;printf '%s\0%s\0%s\0%s\0%s\0%s' "$BUFFER" "$POSTDISPLAY" "$_FLAZSH_PROMPT_READY" "$_FLAZSH_PROMPT" "$CURSOR" "${{_FLAZSH_SUGGESTION:-}}" >| {view};print -r -- done >| {done}; }}
_cold_preexec() {{ [[ -z $1 ]] || print -r -- executed >> {executed}; }}
autoload -Uz add-zle-hook-widget
autoload -Uz add-zsh-hook
add-zsh-hook precmd _cold_first_editor
add-zsh-hook preexec _cold_preexec
zle -N _cold_capture
for _cold_map in emacs viins vicmd;do bindkey -M $_cold_map '^]' _cold_capture;done
unset _cold_map
"#,
        profile=quote(&profile), history=quote(&directory.join("shell-history")), database=quote(&database),
        config=quote(&directory.join("config")), data=quote(&directory.join("data")),
        cache=quote(&directory.join("cache")), state=quote(&directory.join("state")),
        ctl=quote(&root.join("target/debug/flazsh-ctl")), adapter=quote(&root.join("flazsh-module/init.zsh")),
        first=quote(&directory.join("first-editor")),view=quote(&directory.join("cold-view")),done=quote(&directory.join("cold-capture.done")),
        history_binding=quote(&directory.join("cold-history-binding")),accept_binding=quote(&directory.join("cold-accept-binding")),executed=quote(&directory.join("cold-executed"))
    )).unwrap();
    let mut shell = Shell::cold_start(&directory, &socket);
    shell.wait(b"COLD_FIRST_EDITOR");
    assert_eq!(
        fs::read_to_string(directory.join("first-editor")).unwrap(),
        "1 1 1\n",
        "cold primary editor needs real compdef, command completion and autocomplete named directory"
    );
    assert!(!String::from_utf8_lossy(&shell.output).contains("command not found: compdef"));
    assert!(
        fs::read_to_string(directory.join("cold-history-binding"))
            .unwrap()
            .ends_with(" _flazsh_history_picker\n"),
        "actual cold main-map Ctrl-R must select the native picker"
    );
    assert!(
        fs::read_to_string(directory.join("cold-accept-binding"))
            .unwrap()
            .ends_with(" _flazsh_suggest_accept\n"),
        "actual cold main-map accept must select the native widget"
    );
    let wait_view = |shell: &mut Shell, check: &dyn Fn(&[String]) -> bool| {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let view = shell.cold_capture(&directory);
            if check(&view) {
                return view;
            }
            assert!(
                Instant::now() < deadline,
                "cold view mismatch: {view:?}; {:?}",
                String::from_utf8_lossy(&shell.output)
            );
        }
    };
    shell.send(b"cl");
    wait_view(&mut shell, &|view| {
        view[0] == "cl"
            && view[1] == "ear"
            && view[2].parse::<u64>().unwrap_or(0) > 0
            && !view[3].is_empty()
            && view[1] == view[5]
    });
    shell.output.clear();
    shell.send(&[18]);
    shell.wait(b"F1 Session   F2 Directory   F3 All history");
    assert!(!String::from_utf8_lossy(&shell.output).contains("Directory local history"));
    shell.send(b"\x1b");
    // Do not turn lone Esc into an unknown sequence with a probe keystroke.
    shell.wait(b"\x1b[?1000l");
    wait_view(&mut shell, &|view| view[0] == "cl" && view[4] == "2");
    shell.output.clear();
    shell.send(&[18]);
    shell.wait(b"F1 Session   F2 Directory   F3 All history");
    shell.wait(b"clear");
    shell.send(b"\r");
    shell.wait(b"\x1b[?1000l");
    wait_view(&mut shell, &|view| view[0] == "clear" && view[4] == "5");
    assert!(
        !directory.join("cold-executed").exists(),
        "native history selection must edit, never execute"
    );
    shell.send(&[3]);
    wait_view(&mut shell, &|view| view[0].is_empty());
    shell.send(b"cl");
    wait_view(&mut shell, &|view| {
        view[0] == "cl" && view[1] == "ear" && view[5] == "ear"
    });
    shell.send(&[0]);
    wait_view(&mut shell, &|view| view[0] == "clear");
    shell.send(&[3]);
    wait_view(&mut shell, &|view| view[0].is_empty());
    shell.send(b"cat cold-completion-t\t");
    wait_view(&mut shell, &|view| {
        view[0].contains("cold-completion-target.txt")
    });
    assert!(!String::from_utf8_lossy(&shell.output).contains("command not found: compdef"));
    drop(shell);
    drop(daemon);
    assert_eq!(
        fs::read(&database).unwrap(),
        original,
        "read-only cold fixture database changed"
    );
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn runtime_adapter_does_nothing_to_noninteractive_shells() {
    let output = Command::new("/bin/zsh")
        .args(["-d", "-f", "-c"])
        .arg(format!(
            "PROMPT=unchanged; source {}; [[ $PROMPT == unchanged && ! -v _FLAZSH_RUNTIME_PID ]]",
            quote(&root().join("flazsh-module/init.zsh"))
        ))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires built native module; isolated readonly HOME and disconnected private socket"]
fn native_opt_in_hook_order_preserves_history_ledger_and_environment() {
    let directory =
        support::scratch_root().join(format!("runtime-hook-order-{}", std::process::id()));
    fs::create_dir_all(directory.join("work")).unwrap();
    fs::create_dir_all(directory.join("alternate")).unwrap();
    // The direnv backstop runs the legacy hook on cd only where an .envrc applies.
    fs::write(directory.join("alternate/.envrc"), "").unwrap();
    let init = directory.join("hook-order.zsh");
    fs::write(&init, format!(r#"FLAZSH_HISTORY_ENABLED=1
FLAZSH_ENV_ENABLED=1
typeset -ga _ADAPTER_CALLS=()
_adapter_unknown_chpwd() {{ _ADAPTER_CALLS+=(unknown); }}
_direnv_hook() {{ _ADAPTER_CALLS+=(legacy); }}
chpwd_functions=(_adapter_unknown_chpwd _direnv_hook)
source {adapter} || exit 81
[[ $_FLAZSH_UL_INSTALLED == 1 && ${{preexec_functions[(Ie)_flazsh_history_preexec]}} -lt ${{preexec_functions[(Ie)_flazsh_utility_preexec]}} && ${{precmd_functions[(Ie)_flazsh_utility_cancel]}} -gt 0 ]] || exit 82
[[ ${{chpwd_functions[(Ie)_flazsh_env_chpwd]}} == 0 && ${{(M)#chpwd_functions:#_flazsh_runtime_chpwd}} == 1 ]] || exit 83
flazsh() {{ _ADAPTER_CALLS+=($1); builtin flazsh "$@"; }}
builtin cd -- {alternate}
[[ "${{(j: :)_ADAPTER_CALLS}}" == 'unknown legacy prompt env-cancel env-prepare' ]] || {{ print -r -- "${{(j: :)_ADAPTER_CALLS}}"; exit 84; }}
[[ $_FLAZSH_ENV_EPOCH == 1 ]] || exit 85
print -r -- NATIVE_HOOK_ORDER_PASS
"#,
        adapter = quote(&root().join("flazsh-module/init.zsh")),
        alternate = quote(&directory.join("alternate")))).unwrap();
    let mut shell = Shell::start(&directory, &directory.join("no-daemon.sock"));
    shell.send(format!("source {}\r", quote(&init)).as_bytes());
    shell.wait(b"NATIVE_HOOK_ORDER_PASS\r\n");
}

#[test]
#[ignore = "requires trusted source profile; isolated read-only HOME PTY, no native module"]
fn source_profile_vi_escape_without_native_module() {
    let directory =
        support::scratch_root().join(format!("runtime-source-vi-{}", std::process::id()));
    for child in ["work", "cache", "data", "state"] {
        fs::create_dir_all(directory.join(child)).unwrap();
    }
    let init = directory.join("source-vi-init.zsh");
    fs::write(
        &init,
        format!(
            r#"HISTDB_RS_CLIENT=/usr/bin/true
# A user's ~/.zshrc may be the flazsh cutover wrapper, which loads the native
# module; the kill switch pins this test to the legacy (module-free) profile.
export FLAZSH_DISABLE=1
export XDG_CACHE_HOME={cache} XDG_STATE_HOME={state} XDG_DATA_HOME={data} ZDOTDIR={directory}
ZSH_COMPDUMP={dump}
source {profile} || exit 81
zmodload -e flazsh && exit 82
_adapter_vi_probe() {{ print -r -- "$KEYMAP $CURSOR $BUFFER" >| {result}; }}
zle -N _adapter_vi_probe
for _adapter_map in emacs viins vicmd; do bindkey -M $_adapter_map '^B' _adapter_vi_probe; done
bindkey -v
print -r -- SOURCE_VI_READY
"#,
            cache = quote(&directory.join("cache")),
            state = quote(&directory.join("state")),
            data = quote(&directory.join("data")),
            directory = quote(&directory),
            dump = quote(&directory.join(".zcompdump")),
            profile = quote(&root().join("flazsh-build/profile.zsh")),
            result = quote(&directory.join("result")),
        ),
    )
    .unwrap();
    let mut shell = Shell::start(&directory, &directory.join("unused.sock"));
    shell.send(format!("source {}\r", quote(&init)).as_bytes());
    shell.wait(b"\r\nSOURCE_VI_READY\r\n");
    shell.send("界面命".as_bytes());
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        shell.read();
    }
    shell.send(&[27]);
    let deadline = Instant::now() + Duration::from_millis(600);
    while Instant::now() < deadline {
        shell.read();
    }
    shell.send(b"h\x02");
    let deadline = Instant::now() + Duration::from_secs(3);
    while !directory.join("result").exists() && Instant::now() < deadline {
        shell.read();
    }
    assert_eq!(
        fs::read_to_string(directory.join("result")).unwrap(),
        "vicmd 1 界面命\n"
    );
}

#[test]
#[ignore = "requires actual compiled profile, built flazsh.so and flazsh-ctl; isolated read-only HOME PTY"]
fn compiled_profile_runtime_preserves_editor_widgets_and_native_prompt_updates() {
    let root = root();
    let Some(profile) = compiled_profile() else {
        return;
    };
    assert!(root.join("flazsh-module/flazsh.so").is_file());
    let ctl = root.join("target/debug/flazsh-ctl");
    assert!(ctl.is_file());
    let directory = support::scratch_root().join(format!("runtime-adapter-{}", std::process::id()));
    fs::create_dir_all(directory.join("work")).unwrap();
    fs::create_dir_all(directory.join("alternate-fixture")).unwrap();
    let venv = directory.join("work/.venv");
    assert!(Command::new(root.join(".venv/bin/python3.12"))
        .args(["-m", "venv", "--without-pip", "--copies"])
        .arg(&venv)
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["-c", "init.defaultBranch=main", "init", "--quiet"])
        .arg(directory.join("work"))
        .status()
        .unwrap()
        .success());
    fs::write(directory.join("work/.gitignore"), "*\n").unwrap();
    fs::create_dir_all(directory.join("config/lib")).unwrap();
    fs::create_dir_all(directory.join("data")).unwrap();
    fs::create_dir_all(directory.join("cache")).unwrap();
    fs::write(
        directory.join("work/.envrc"),
        "export FLAZSH_ADAPTER_MUST_STAY_BLOCKED=unsafe\n",
    )
    .unwrap();
    fs::write(directory.join("work/two words.txt"), "fixture\n").unwrap();
    fs::write(
        directory.join("work/completion-space name.txt"),
        "fixture\n",
    )
    .unwrap();
    let database = directory.join("history.db");
    let mut history = History::open(&database).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let exact = b"print -r -- picker-multiline-token\nsecond line\n\n";
    let commands: [&[u8]; 7] = [
        b"clear",
        b"echo alpha beta",
        "printf 'naïve π 🦀'".as_bytes(),
        "界面命令".as_bytes(),
        exact,
        b"scope northern",
        b"scope southern",
    ];
    let mut events = vec![];
    for (index, command) in commands.iter().enumerate() {
        for repeat in 0..20 {
            let sequence = (index * 40 + repeat * 2 + 1) as u64;
            events.push(Event {
                session: "adapter-fixture".into(),
                sequence,
                kind: EventKind::Begin {
                    command: command.to_vec(),
                    host: b"fixture".to_vec(),
                    directory: directory
                        .join(if *command == b"scope southern" {
                            "alternate-fixture"
                        } else {
                            "work"
                        })
                        .as_os_str()
                        .as_encoded_bytes()
                        .to_vec(),
                    started: now - 2000,
                },
            });
            events.push(Event {
                session: "adapter-fixture".into(),
                sequence: sequence + 1,
                kind: EventKind::End {
                    begin_sequence: sequence,
                    exit_status: 0,
                    finished: now - 1000,
                },
            });
        }
    }
    for batch in events.chunks(128) {
        history.commit(batch).unwrap();
    }
    drop(history);
    let before = fs::read(&database).unwrap();
    // SAFETY: getuid has no preconditions and cannot fail.
    let socket = directory.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
    let _daemon = Process(
        Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .current_dir(directory.join("work"))
            .env("TMPDIR", &directory)
            .env("FLAZSH_LOCK", directory.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &database)
            .env("FLAZSH_HISTORY_MODE", "read-only")
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                File::create(directory.join("daemon.log")).unwrap(),
            ))
            .spawn()
            .unwrap(),
    );
    support::wait_for_listener(&socket, Duration::from_secs(5));
    let init = directory.join("runtime-test-init.zsh");
    let setup = format!(
        r##"source {profile} || exit 81
HISTFILE={history}
SAVEHIST=0
export DIRENV_CONFIG={config} XDG_DATA_HOME={data} XDG_CACHE_HOME={cache} XDG_STATE_HOME={state} DIRENV_BASH=/bin/bash
FLAZSH_CTL={ctl}
FLAZSH_HISTORY_ENABLED=0
FLAZSH_ENV_ENABLED=0
HISTDB_SESSION=999
HISTDB_FD=9000
_FLAZSH_SESSION=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
_FLAZSH_HISTORY_SEQUENCE=400
_adapter_unknown_precmd() {{ print -r -- called >> {unknown}; }}
_adapter_unknown_preexec() {{ return 0; }}
_adapter_unknown_chpwd() {{ print -r -- "$PWD" >| {unknown_chpwd}; }}
autoload +X _direnv_hook
functions[_adapter_original_direnv]=$functions[_direnv_hook]
_direnv_hook() {{ _adapter_original_direnv "$@"; typeset -g _ADAPTER_ENV_PWD=$PWD; }}
precmd_functions+=(_adapter_unknown_precmd)
preexec_functions+=(_adapter_unknown_preexec)
chpwd_functions+=(_adapter_unknown_chpwd)
alias adapter-fixture='print alias-preserved'
builtin alias -L > {aliases_before}
bindkey -M emacs '^T' > {ctrl_t_before}
bindkey -M emacs '^I' > {tab_before}
bindkey -M vicmd h > {vi_before}
source {adapter} || exit 82
source {adapter} || exit 83
[[ $GPG_TTY == $TTY && $_FLAZSH_HISTORY_ACTIVE == 0 && $_FLAZSH_HISTORY_SEQUENCE == 0 ]] || exit 84
[[ ! -v HISTDB_SESSION && ! -v HISTDB_FD && $_FLAZSH_SESSION != aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ]] || exit 85
[[ $_FLAZSH_RUNTIME_ENV_PROVIDER == legacy-direnv && ! -v FLAZSH_ADAPTER_MUST_STAY_BLOCKED ]] || exit 86
[[ ${{precmd_functions[(Ie)_adapter_unknown_precmd]}} -gt 0 && ${{preexec_functions[(Ie)_adapter_unknown_preexec]}} -gt 0 ]] || exit 87
[[ ${{(M)#precmd_functions:#_flazsh_runtime_precmd}} == 1 ]] || exit 88
[[ ${{chpwd_functions[(Ie)_adapter_unknown_chpwd]}} -gt 0 && ${{(M)#chpwd_functions:#_flazsh_runtime_chpwd}} == 1 ]] || exit 89
flazsh() {{ if [[ $1 == prompt ]]; then print -r -- "${{_ADAPTER_ENV_PWD:-}}|$PWD" >| {prompt_order}; fi; builtin flazsh "$@"; }}
builtin alias -L > {aliases_after}
bindkey -M emacs '^T' > {ctrl_t_after}
bindkey -M emacs '^I' > {tab_after}
bindkey -M vicmd h > {vi_after}
_adapter_capture() {{ if [[ -e {done} ]] || (( PENDING ));then return 0;fi;print -rn -- "$PWD" >| {cwd}; print -rn -- "$_FLAZSH_PROMPT" >| {prompt}; bindkey -lL main >| {main_map}; print -rn -- "$BUFFER" >| {buffer}; print -rn -- "$POSTDISPLAY" >| {ghost}; print -r -- "$CURSOR" >| {cursor}; print -rn -- "$KEYMAP" >| {keymap}; print -r -- "$_FLAZSH_EXIT_STATUS" >| {status}; print -r -- "$_FLAZSH_DURATION_MS" >| {duration}; print -rn -- "${{_FLAZSH_SUGGESTION:-}}" >| {native_suffix}; print -r -- "${{_FLAZSH_PROMPT_READY:-0}}" >| {prompt_generation}; print -rn -- "${{_FLAZSH_RPROMPT:-}}" >| {right_prompt}; print -r -- "${{_FLAZSH_PROMPT_REVISION:-0}} ${{_FLAZSH_SUGGEST_REVISION:-0}}" >| {revisions}; print -r -- done >| {done}; }}
_adapter_pulse() {{ flazsh prompt 17; }}
_adapter_clear_display() {{ POSTDISPLAY=; zle -R; }}
_adapter_vi_probe() {{ print -r -- "$KEYMAP|$CURSOR|$BUFFER|$POSTDISPLAY" >| {vi_probe}; }}
_adapter_cd() {{ if [[ $PWD == {work} ]]; then builtin cd -- {alternate}; else builtin cd -- {work}; fi; }}
zle -N _adapter_capture
zle -N _adapter_pulse
zle -N _adapter_clear_display
zle -N _adapter_vi_probe
zle -N _adapter_cd
for _adapter_map in emacs viins vicmd; do bindkey -M $_adapter_map '^X^O' _adapter_cd; bindkey -M $_adapter_map '^B' _adapter_vi_probe; bindkey -M $_adapter_map '^]' _adapter_capture; bindkey -M $_adapter_map '^X^P' _adapter_pulse; bindkey -M $_adapter_map '^X^D' _adapter_clear_display; done
unset _adapter_map
bindkey -e
FZF_TMUX=0
FZF_TMUX_OPTS=''
FZF_CTRL_T_COMMAND="printf '%s\n' 'two words.txt'"
FZF_CTRL_T_OPTS=''
print -r -- ADAPTER_READY
"##,
        profile = quote(&profile),
        history = quote(&directory.join("shell-history")),
        config = quote(&directory.join("config")),
        data = quote(&directory.join("data")),
        cache = quote(&directory.join("cache")),
        state = quote(&directory.join("state")),
        ctl = quote(&ctl),
        unknown = quote(&directory.join("unknown-hook")),
        unknown_chpwd = quote(&directory.join("unknown-chpwd")),
        prompt_order = quote(&directory.join("prompt-order")),
        work = quote(&directory.join("work")),
        alternate = quote(&directory.join("alternate-fixture")),
        aliases_before = quote(&directory.join("aliases.before")),
        ctrl_t_before = quote(&directory.join("ctrl-t.before")),
        tab_before = quote(&directory.join("tab.before")),
        vi_before = quote(&directory.join("vi.before")),
        adapter = quote(&root.join("flazsh-module/init.zsh")),
        aliases_after = quote(&directory.join("aliases.after")),
        ctrl_t_after = quote(&directory.join("ctrl-t.after")),
        tab_after = quote(&directory.join("tab.after")),
        vi_after = quote(&directory.join("vi.after")),
        buffer = quote(&directory.join("buffer")),
        ghost = quote(&directory.join("ghost")),
        cursor = quote(&directory.join("cursor")),
        keymap = quote(&directory.join("keymap")),
        status = quote(&directory.join("exit-status")),
        duration = quote(&directory.join("duration")),
        native_suffix = quote(&directory.join("native-suffix")),
        prompt_generation = quote(&directory.join("prompt-generation")),
        right_prompt = quote(&directory.join("right-prompt")),
        cwd = quote(&directory.join("cwd")),
        prompt = quote(&directory.join("prompt")),
        main_map = quote(&directory.join("main-map")),
        vi_probe = quote(&directory.join("vi-probe")),
        revisions = quote(&directory.join("revisions")),
        done = quote(&directory.join("capture.done"))
    );
    fs::write(&init, setup).unwrap();
    let mut shell = Shell::start(&directory, &socket);
    shell.send(format!("source {}\r", quote(&init)).as_bytes());
    shell.wait(b"\r\nADAPTER_READY\r\n");
    for pair in ["aliases", "ctrl-t", "tab", "vi"] {
        assert_eq!(
            fs::read(directory.join(format!("{pair}.before"))).unwrap(),
            fs::read(directory.join(format!("{pair}.after"))).unwrap(),
            "{pair} changed"
        );
    }
    shell.stage = "native ghost/full acceptance";
    shell.send(b"cl");
    shell.expect(&directory, |view| {
        view.buffer == "cl" && view.ghost == "ear" && view.native_suffix == "ear"
    });
    shell.send(&[24, 4]);
    shell.expect(&directory, |view| {
        view.buffer == "cl" && view.ghost == "ear" && view.native_suffix == "ear"
    });
    shell.send(b"\x1b[F");
    shell.expect(&directory, |view| {
        view.buffer == "clear" && view.cursor == 5
    });
    shell.cancel_line(&directory);
    shell.stage = "partial word acceptance";
    shell.send(b"ec");
    shell.expect(&directory, |view| {
        view.buffer == "ec" && view.ghost == "ho alpha beta"
    });
    shell.send(b"\x1bf");
    shell.expect(&directory, |view| {
        (view.buffer == "echo" || view.buffer == "echo ")
            && format!("{}{}", view.buffer, view.ghost) == "echo alpha beta"
    });
    shell.send(b"\x1b[F");
    shell.expect(&directory, |view| view.buffer == "echo alpha beta");
    shell.cancel_line(&directory);
    shell.stage = "unicode cursor";
    let unicode = "printf 'naïve π 🦀'";
    shell.send(unicode.as_bytes());
    shell.send(b"\x1b[D\x1b[D");
    shell.expect(&directory, |view| {
        view.buffer == unicode && view.cursor == unicode.chars().count() - 2
    });
    shell.cancel_line(&directory);
    shell.stage = "false status/error prompt";
    shell.send(b"false\r");
    shell.expect(&directory, |view| {
        view.buffer.is_empty() && view.status == 1 && view.right_prompt.contains("✘ 1 ")
    });
    shell.stage = "command timing";
    shell.send(b"sleep 0.05\r");
    shell.expect(&directory, |view| {
        view.buffer.is_empty() && view.status == 0 && view.duration >= 30
    });
    shell.stage = "synchronous prompt stays frozen until next prompt";
    shell.send(b"keep sync buffer");
    let stable = shell.expect(&directory, |view| view.buffer == "keep sync buffer");
    let quiet = Instant::now() + Duration::from_millis(120);
    while Instant::now() < quiet {
        shell.read();
    }
    shell.expect(&directory, |view| {
        view.buffer == stable.buffer
            && view.cursor == stable.cursor
            && view.keymap == stable.keymap
            && view.prompt == stable.prompt
            && view.right_prompt == stable.right_prompt
            && view.prompt_generation == stable.prompt_generation
    });
    shell.cancel_line(&directory);
    shell.expect(&directory, |view| {
        view.buffer.is_empty() && view.prompt_generation > stable.prompt_generation
    });
    shell.stage = "real venv activation keeps prompt templates and final venv segment";
    shell.send(format!(
        "typeset -g _fixture_prompt_before=$PROMPT _fixture_rprompt_before=$RPROMPT; source {}; [[ $PROMPT == \"$_fixture_prompt_before\" && $RPROMPT == \"$_fixture_rprompt_before\" && $VIRTUAL_ENV_DISABLE_PROMPT == 1 && $VIRTUAL_ENV == {} ]] && print -r -- VENV_''GUARD_READY\r",
        quote(&venv.join("bin/activate")),quote(&venv)).as_bytes());
    shell.wait(b"VENV_GUARD_READY\r\n");
    let activated = shell.expect(&directory, |view| {
        view.buffer.is_empty() && view.prompt.contains("◉ venv ✔")
    });
    let last_segment = activated.prompt.split_once("◉ venv ✔").unwrap().1;
    assert!(
        !last_segment.contains("%K{"),
        "venv must remain the last colored segment"
    );
    assert!(
        !activated.prompt.starts_with("(.venv)"),
        "activation must not prepend another venv prompt"
    );
    shell.stage = "native history exact selection";
    shell.send(b"picker-multiline-token\x12");
    shell.wait(b"\x1b[?1000h");
    shell.wait(b"matches");
    shell.send(b"\r");
    shell.expect(&directory, |view| {
        view.buffer.as_bytes() == exact
            && view.cursor == std::str::from_utf8(exact).unwrap().chars().count()
    });
    shell.cancel_line(&directory);
    shell.output.clear();
    shell.stage = "native history cancel";
    shell.send(b"keep canceled buffer\x12");
    shell.wait(b"\x1b[?1000h");
    shell.send(&[27]);
    // Do not turn a lone Escape into an unknown sequence with a probe widget.
    shell.wait(b"\x1b[?1000l");
    shell.expect(&directory, |view| view.buffer == "keep canceled buffer");
    shell.cancel_line(&directory);
    shell.stage = "Ctrl-T space quoting";
    shell.send(b"cat ");
    shell.expect(&directory, |view| view.buffer == "cat ");
    shell.send(&[20]);
    shell.wait(b"two words.txt");
    shell.send(b"\r");
    shell.expect(&directory, |view| {
        view.buffer.starts_with("cat ")
            && (view.buffer.contains("two\\ words.txt") || view.buffer.contains("'two words.txt'"))
    });
    shell.cancel_line(&directory);
    shell.stage = "Tab completion";
    shell.send(b"cat completion");
    shell.send(&[9]);
    shell.expect(&directory, |view| {
        view.buffer.contains("completion-space\\ name.txt")
            || view.buffer.contains("'completion-space name.txt'")
    });
    shell.cancel_line(&directory);
    shell.stage = "directory change inside ZLE refreshes prompt and context";
    shell.send(b"sco");
    let before_cd = shell.expect(&directory, |view| {
        view.buffer == "sco" && view.ghost == "pe northern"
    });
    shell.send(&[24, 15]);
    let alternate = directory.join("alternate-fixture");
    let changed = shell.expect(&directory, |view| {
        view.buffer == before_cd.buffer
            && view.cursor == before_cd.cursor
            && view.keymap == before_cd.keymap
            && view.prompt_generation > before_cd.prompt_generation
            && view.directory == alternate.to_string_lossy()
            && view.prompt.contains("alternate-fixture")
            && view.ghost == "pe southern"
    });
    assert_eq!(
        fs::read_to_string(directory.join("unknown-chpwd"))
            .unwrap()
            .trim(),
        alternate.to_str().unwrap()
    );
    assert_eq!(
        fs::read_to_string(directory.join("prompt-order"))
            .unwrap()
            .trim(),
        format!("{}|{}", alternate.display(), alternate.display())
    );
    // Rapid directory generations cannot let an older reply repaint this line.
    shell.send(&[24, 15, 24, 15]);
    shell.expect(&directory, |view| {
        view.buffer == changed.buffer
            && view.cursor == changed.cursor
            && view.keymap == changed.keymap
            && view.directory == changed.directory
            && view.prompt_generation > changed.prompt_generation
            && view.ghost == "pe southern"
    });
    shell.send(&[24, 15]);
    shell.expect(&directory, |view| {
        view.directory == directory.join("work").to_string_lossy() && view.ghost == "pe northern"
    });
    shell.cancel_line(&directory);
    shell.stage = "vi keymaps and unicode acceptance";
    let key_timeout = std::env::var("FLAZSH_TEST_KEYTIMEOUT")
        .map(|value| value.parse::<u16>().expect("KEYTIMEOUT must be numeric"))
        .unwrap_or(40);
    let escape_quiet_ms = std::env::var("FLAZSH_TEST_ESCAPE_QUIET_MS")
        .map(|value| {
            value
                .parse::<u16>()
                .expect("Escape quiet time must be numeric")
        })
        .unwrap_or(500);
    let previous_generation = shell.capture(&directory).prompt_generation;
    shell.send(
        format!("bindkey -v; KEYTIMEOUT={key_timeout}; print -r -- VI_''SWITCH_READY\r").as_bytes(),
    );
    shell.wait(b"VI_SWITCH_READY\r\n");
    shell.expect(&directory, |view| {
        view.buffer.is_empty()
            && view.prompt_generation > previous_generation
            && view.main_map.trim() == "bindkey -A viins main"
    });
    shell.send("界面命".as_bytes());
    let before_escape = shell.expect(&directory, |view| view.ghost == "令");
    eprintln!(
        "before Escape prompt/suggest revisions {}",
        before_escape.revisions.trim()
    );
    shell.send(&[27]);
    // Let zsh resolve a standalone Escape before sending another key.
    let escape_deadline = Instant::now() + Duration::from_millis(escape_quiet_ms.into());
    while Instant::now() < escape_deadline {
        shell.read();
    }
    shell.send(b"h");
    shell.send(&[2]);
    let vi_probe = directory.join("vi-probe");
    let deadline = Instant::now() + Duration::from_millis(500);
    while !vi_probe.exists() && Instant::now() < deadline {
        shell.read();
    }
    assert_eq!(fs::read_to_string(&vi_probe).unwrap(), "vicmd|1|界面命|\n");
    shell.stage = "vi insert ghost before acceptance";
    shell.send(b"A");
    shell.expect(&directory, |view| {
        view.buffer == "界面命"
            && view.cursor == 3
            && matches!(view.keymap.as_str(), "main" | "viins")
            && view.ghost == "令"
    });
    shell.stage = "vi full unicode acceptance";
    shell.send(b"\x1b[F");
    shell.expect(&directory, |view| {
        view.buffer == "界面命令" && view.cursor == 4
    });
    shell.cancel_line(&directory);
    assert!(
        fs::read_to_string(directory.join("unknown-hook"))
            .unwrap()
            .lines()
            .count()
            >= 4
    );
    drop(shell);
    assert_eq!(
        fs::read(&database).unwrap(),
        before,
        "read-only fixture mutated"
    );
}

#[test]
#[ignore = "focused private PTY diagnostic; actual compiled profile and built module required"]
fn fresh_native_vi_feature_isolation() {
    let Some(profile) = compiled_profile() else {
        return;
    };
    let directory =
        support::scratch_root().join(format!("runtime-vi-modes-{}", std::process::id()));
    for child in ["work", "cache", "data", "state", "config"] {
        fs::create_dir_all(directory.join(child)).unwrap();
    }
    let database = directory.join("history.db");
    let mut history = History::open(&database).unwrap();
    for (index, command) in ["abcdefgh", "界面命令"].iter().enumerate() {
        for repeat in 0..20 {
            let sequence = (index * 40 + repeat * 2 + 1) as u64;
            history
                .commit(&[
                    Event {
                        session: "vi-fixture".into(),
                        sequence,
                        kind: EventKind::Begin {
                            command: command.as_bytes().to_vec(),
                            host: b"fixture".to_vec(),
                            directory: directory
                                .join("work")
                                .as_os_str()
                                .as_encoded_bytes()
                                .to_vec(),
                            started: 1_700_000_000_000,
                        },
                    },
                    Event {
                        session: "vi-fixture".into(),
                        sequence: sequence + 1,
                        kind: EventKind::End {
                            begin_sequence: sequence,
                            exit_status: 0,
                            finished: 1_700_000_001_000,
                        },
                    },
                ])
                .unwrap();
        }
    }
    drop(history);
    let before = fs::read(&database).unwrap();
    // SAFETY: getuid has no preconditions and cannot fail.
    let socket = directory.join(format!("flazsh-{}.sock", unsafe { libc::getuid() }));
    let _daemon = Process(
        Command::new(env!("CARGO_BIN_EXE_flazsh"))
            .current_dir(directory.join("work"))
            .env("TMPDIR", &directory)
            .env("FLAZSH_LOCK", directory.join("daemon.lock"))
            .env("FLAZSH_HISTORY_DB", &database)
            .env("FLAZSH_HISTORY_MODE", "read-only")
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                File::create(directory.join("daemon.log")).unwrap(),
            ))
            .spawn()
            .unwrap(),
    );
    support::wait_for_listener(&socket, Duration::from_secs(3));
    fs::write(directory.join("work/two words.txt"), "fixture").unwrap();
    fs::write(directory.join("work/completion-space name.txt"), "fixture").unwrap();
    let prior = std::env::var("FLAZSH_TEST_VI_PRIOR").unwrap_or_default();
    assert!(["", "dynamic", "ctrl-r", "ctrl-t", "tab"].contains(&prior.as_str()));
    let mut failures = Vec::new();
    for (mode, disable) in [
        ("full", ""),
        (
            "no-suggest",
            "_FLAZSH_SUGGEST_ACTIVE=0; add-zle-hook-widget -d line-pre-redraw _flazsh_suggest_redraw",
        ),
        (
            "inactive",
            "_FLAZSH_SUGGEST_ACTIVE=0; _FLAZSH_PROMPT_ACTIVE=0; add-zle-hook-widget -d line-pre-redraw _flazsh_suggest_redraw",
        ),
    ] {
        if !prior.is_empty() && mode != "full" {
            continue;
        }
        for prefix in ["abcdef", "界面命"] {
            if !prior.is_empty() && prefix == "abcdef" {
                continue;
            }
            let result = directory.join("vi-result");
            let _ = fs::remove_file(&result);
            let init = directory.join("vi-init.zsh");
            fs::write(&init, format!(r#"source {profile} || exit 81
export DIRENV_CONFIG={config} XDG_CACHE_HOME={cache} XDG_STATE_HOME={state} XDG_DATA_HOME={data}
FLAZSH_HISTORY_ENABLED=0
FLAZSH_ENV_ENABLED=0
source {adapter} || exit 82
{disable}
KEYTIMEOUT=40
FLAZSH_CTL={ctl}
FZF_TMUX=0
FZF_TMUX_OPTS=''
FZF_CTRL_T_COMMAND="printf '%s\n' 'two words.txt'"
FZF_CTRL_T_OPTS=''
_adapter_vi_probe() {{ print -r -- "$KEYMAP|$CURSOR|$BUFFER|$POSTDISPLAY|${{_FLAZSH_PROMPT_REVISION:-0}}|${{_FLAZSH_SUGGEST_REVISION:-0}}" >| {result}; }}
zle -N _adapter_vi_probe
for _adapter_map in emacs viins vicmd; do bindkey -M $_adapter_map '^B' _adapter_vi_probe; done
bindkey {initial_map}
print -r -- FRESH_VI_READY
"#,
                profile = quote(&profile), config = quote(&directory.join("config")),
                cache = quote(&directory.join("cache")), state = quote(&directory.join("state")),
                data = quote(&directory.join("data")), adapter = quote(&root().join("flazsh-module/init.zsh")),
                ctl = quote(&root().join("target/debug/flazsh-ctl")),
                initial_map = if prior.is_empty() { "-v" } else { "-e" },
                result = quote(&result))).unwrap();
            let started = Instant::now();
            let mut shell = Shell::start(&directory, &socket);
            shell.send(format!("source {}\r", quote(&init)).as_bytes());
            shell.wait(b"\r\nFRESH_VI_READY\r\n");
            if !prior.is_empty() {
                // The source command's marker precedes its first precmd/ZLE.
                // Require an actual widget reply before sending a picker key.
                let deadline = Instant::now() + Duration::from_millis(500);
                while !result.exists() && Instant::now() < deadline {
                    shell.send(&[2]);
                    let until = Instant::now() + Duration::from_millis(50);
                    while Instant::now() < until {
                        shell.read();
                    }
                }
                assert!(result.exists(), "initial ZLE widget not ready");
                fs::remove_file(&result).unwrap();
                match prior.as_str() {
                    "ctrl-r" => {
                        shell.send(&[18]);
                        shell.wait(b"\x1b[?1000h");
                        shell.send(&[27]);
                        shell.wait(b"\x1b[?1000l");
                    }
                    "ctrl-t" => {
                        shell.send(b"cat \x14");
                        shell.wait(b"two words.txt");
                        shell.send(b"\r");
                    }
                    "tab" => {
                        shell.send(b"cat completion\t");
                    }
                    "dynamic" => {}
                    _ => unreachable!(),
                }
                if prior == "ctrl-t" || prior == "tab" {
                    let expected = if prior == "ctrl-t" {
                        "two\\ words.txt"
                    } else {
                        "completion-space\\ name.txt"
                    };
                    let deadline = Instant::now() + Duration::from_millis(700);
                    let mut observed = String::new();
                    while !observed.contains(expected) && Instant::now() < deadline {
                        shell.send(&[2]);
                        let until = Instant::now() + Duration::from_millis(50);
                        while Instant::now() < until {
                            shell.read();
                        }
                        observed = fs::read_to_string(&result).unwrap_or_default();
                    }
                    assert!(
                        observed.contains(expected),
                        "{prior} prior selection absent: {observed:?}"
                    );
                    fs::remove_file(&result).unwrap();
                }
                if prior != "dynamic" {
                    // Replies for the prompt or the picked value can be arriving.
                    support::interrupt_line(&mut shell);
                }
                let deadline = Instant::now() + Duration::from_millis(500);
                while Instant::now() < deadline {
                    shell.read();
                }
                shell.send(b"bindkey -v; print -r -- FRESH_''SWITCH_DONE\r");
                shell.wait(b"FRESH_SWITCH_DONE\r\n");
                let deadline = Instant::now() + Duration::from_millis(100);
                while Instant::now() < deadline {
                    shell.read();
                }
            }
            shell.send(prefix.as_bytes());
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                shell.read();
            }
            shell.send(&[2]);
            let deadline = Instant::now() + Duration::from_millis(300);
            while !result.exists() && Instant::now() < deadline {
                shell.read();
            }
            let initial = fs::read_to_string(&result).unwrap();
            fs::remove_file(&result).unwrap();
            shell.send(&[27]);
            let deadline = Instant::now() + Duration::from_millis(600);
            while Instant::now() < deadline {
                shell.read();
            }
            shell.send(b"h\x02");
            let deadline = Instant::now() + Duration::from_millis(500);
            while !result.exists() && Instant::now() < deadline {
                shell.read();
            }
            let observed = fs::read_to_string(&result).unwrap_or_else(|_| "NO PROBE".into());
            if observed == "NO PROBE" {
                eprintln!(
                    "terminal tail {:?}",
                    String::from_utf8_lossy(
                        &shell.output[shell.output.len().saturating_sub(1500)..]
                    )
                );
            }
            let expected_cursor = prefix.chars().count() - 2;
            let okay = observed.starts_with(&format!("vicmd|{expected_cursor}|{prefix}|"));
            eprintln!(
                "{mode} prior={prior:?} {prefix:?}: initial={initial:?} after={observed:?} elapsed={:?} pass={okay}",
                started.elapsed()
            );
            if !okay {
                failures.push(format!("{mode} {prefix:?}: {observed:?}"));
            }
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    }
    assert_eq!(fs::read(database).unwrap(), before);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
