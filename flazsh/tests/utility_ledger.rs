//! Real zsh ledger with a count-only mocked native transport; no daemon or home IO.
mod support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};
#[derive(Debug)]
struct Episode {
    accepted: u64,
    retained: u64,
    actions: u64,
    corrections: u64,
    executed: Option<u64>,
}
#[derive(Debug)]
struct Result {
    eligible: usize,
    episodes: Vec<Episode>,
    output: String,
}
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}
fn run(body: &str) -> Result {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned();
    let directory = support::scratch_root().join(format!(
        "utility-ledger-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&directory).unwrap();
    let events = directory.join("events");
    fs::write(&events, "").unwrap();
    let script = directory.join("ledger.zsh");
    fs::write(&script,format!(r#"
zmodload zsh/zle
typeset -gi FLAZSH_HISTORY_ENABLED=1 _FLAZSH_HISTORY_ACTIVE=1 _FLAZSH_UTILITY_SUPPORTED=1 _FLAZSH_HISTORY_EXECUTING=9
typeset -g _FLAZSH_CAPS=hist KEYMAP=main BUFFER= POSTDISPLAY= _FLAZSH_SUGGESTION=
typeset -gi CURSOR=0 _FLAZSH_CANDIDATE_ID=1 _FLAZSH_POLICY_VERSION=1 _FLAZSH_CATALOG_GENERATION=1 _FLAZSH_CONTEXT_GENERATION=1
typeset -a _HISTDB_RS_BORING=('^private' '^ ')
flazsh() {{ if [[ $1 == utility-* ]]; then printf '%s\t' "$@" >> {}; printf '\n' >> {}; fi; return 0; }}
source {} || exit 80
typeset -g _MODULE_DIR=${{functions_source[_flazsh_utility_paint]:h}}
preexec_functions=();precmd_functions=()
paint() {{ POSTDISPLAY=$1;_FLAZSH_SUGGESTION=$1;CURSOR=${{#BUFFER}};_flazsh_utility_paint; }}
accept() {{ local -i start=${{#BUFFER}};BUFFER+=$1;CURSOR=${{#BUFFER}};POSTDISPLAY=;_flazsh_utility_accept $start ${{#BUFFER}}; }}
check() {{ if ! eval "$1"; then print -u2 -- "assertion: $1";exit 81;fi }}
{}
"#,quote(&events),quote(&events),quote(&root.join("flazsh-module/utility.zsh")),body)).unwrap();
    let result = Command::new("/bin/zsh")
        .args(["-d", "-f"])
        .arg(&script)
        .current_dir(&directory)
        .env_clear()
        .env("HOME", &directory)
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "en_US.UTF-8")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "ledger shell: {}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let text = fs::read_to_string(&events).unwrap();
    let (mut eligible, mut episodes) = (0, Vec::new());
    for line in text.lines() {
        let mut fields: Vec<_> = line.split('\t').collect();
        assert_eq!(fields.pop(), Some(""));
        match fields[0] {
            "utility-eligible" => {
                assert_eq!(fields.len(), 1);
                eligible += 1;
            }
            "utility-episode" => {
                assert_eq!(fields.len(), 14);
                assert!(
                    fields[1..13].iter().all(|field| !field.is_empty()
                        && field.bytes().all(|byte| byte.is_ascii_digit())),
                    "only counts may leave ledger: {fields:?}"
                );
                let executed = if fields[13].is_empty() {
                    None
                } else {
                    Some(fields[13].parse().unwrap())
                };
                episodes.push(Episode {
                    accepted: fields[9].parse().unwrap(),
                    retained: fields[10].parse().unwrap(),
                    actions: fields[11].parse().unwrap(),
                    corrections: fields[12].parse().unwrap(),
                    executed,
                });
            }
            other => panic!("unexpected transport: {other}"),
        }
    }
    let output = String::from_utf8(result.stdout).unwrap();
    fs::remove_dir_all(directory).unwrap();
    Result {
        eligible,
        episodes,
        output,
    }
}

#[test]
fn repaint_full_accept_and_abstention_denominator() {
    let result = run(r#"
BUFFER=ec;paint 'ho hi';_flazsh_utility_paint
_FLAZSH_CONTEXT_GENERATION=2;_flazsh_utility_paint
check '(( _FLAZSH_UL_COUNT==1 ))'
accept 'ho hi'
check '[[ ! -s events ]]'
_flazsh_utility_line_finish;_flazsh_utility_preexec 'echo hi'
BUFFER=manual;_flazsh_utility_line_finish;_flazsh_utility_preexec manual
"#);
    assert_eq!(result.eligible, 2);
    assert_eq!(result.episodes.len(), 1);
    let episode = &result.episodes[0];
    assert_eq!(
        (
            episode.accepted,
            episode.retained,
            episode.actions,
            episode.corrections,
            episode.executed
        ),
        (5, 5, 1, 0, Some(9))
    );
}

#[test]
fn actual_full_and_partial_widgets_register_character_spans_without_transport() {
    let result = run(r#"
source "$_MODULE_DIR/suggestions.zsh"
preexec_functions=()
zle() { [[ $1 != .forward-word ]] || (( CURSOR=8 ));return 0; }
BUFFER='echo ';POSTDISPLAY='abc xyz';_FLAZSH_SUGGESTION=$POSTDISPLAY;CURSOR=5
_flazsh_suggest_highlight
check '[[ ${region_highlight[-1]} == *fg=245* ]]'
_flazsh_suggest_word
check '[[ $BUFFER == "echo abc" && $POSTDISPLAY == " xyz" ]]'
_FLAZSH_SUGGESTION=$POSTDISPLAY
_flazsh_suggest_accept
check '[[ $BUFFER == "echo abc xyz" && ! -s events ]]'
_flazsh_utility_line_finish;_flazsh_utility_preexec "$BUFFER"
"#);
    assert_eq!(result.episodes.len(), 1);
    let e = &result.episodes[0];
    assert_eq!(
        (e.accepted, e.retained, e.actions, e.corrections),
        (7, 7, 2, 0)
    );
}

#[test]
fn partial_accept_manual_gap_and_candidate_change_preserve_both_episodes() {
    let result = run(r#"
BUFFER='echo ';paint 'abc xyz';accept abc
paint ' xyz';check '(( _FLAZSH_UL_COUNT==1 ))'
BUFFER+=' MANUAL ';_flazsh_utility_edit
_FLAZSH_CANDIDATE_ID=2;paint tail;accept tail
check '[[ ! -s events ]]'
_flazsh_utility_line_finish;_flazsh_utility_preexec "$BUFFER"
"#);
    assert_eq!(result.eligible, 1);
    assert_eq!(result.episodes.len(), 2);
    assert_eq!(
        result
            .episodes
            .iter()
            .map(|e| (e.accepted, e.retained, e.actions, e.corrections))
            .collect::<Vec<_>>(),
        vec![(3, 3, 1, 0), (4, 4, 1, 0)]
    );
}

#[test]
fn repeated_correction_and_reaccept_can_have_negative_savings() {
    let result = run(r#"
BUFFER=a;paint b;accept b
BUFFER=a;_flazsh_utility_edit;paint b;accept b
BUFFER=a;_flazsh_utility_edit;paint b;accept b
_flazsh_utility_line_finish;_flazsh_utility_preexec ab
"#);
    assert_eq!(result.episodes.len(), 1);
    let e = &result.episodes[0];
    assert_eq!(
        (e.accepted, e.retained, e.actions, e.corrections),
        (1, 1, 3, 2)
    );
    assert_eq!(
        e.retained as i64 - e.actions as i64 - e.corrections as i64,
        -4
    );
}

#[test]
fn manual_gap_inside_same_candidate_and_edits_outside_spans_are_not_credited() {
    let result = run(r#"
BUFFER='echo ';paint abcd;accept a
BUFFER+=b;_flazsh_utility_edit;paint cd;accept cd
BUFFER='echo aBcd';_flazsh_utility_edit
_flazsh_utility_line_finish;_flazsh_utility_preexec "$BUFFER"
"#);
    assert_eq!(result.episodes.len(), 1);
    let e = &result.episodes[0];
    assert_eq!(
        (e.accepted, e.retained, e.actions, e.corrections),
        (3, 3, 2, 0)
    );
}

#[test]
fn replacing_accepted_middle_preserves_only_unchanged_pieces() {
    let result = run(r#"
BUFFER=e;paint abcdef;accept abcdef
BUFFER=eabXef;_flazsh_utility_edit
_flazsh_utility_line_finish;_flazsh_utility_preexec "$BUFFER"
"#);
    let e = &result.episodes[0];
    assert_eq!(
        (e.accepted, e.retained, e.actions, e.corrections),
        (6, 4, 1, 1)
    );
}

#[test]
fn cancellation_has_no_success_credit_and_private_readonly_are_skipped() {
    let result = run(r#"
BUFFER=a;paint bc;accept bc;BUFFER=;_flazsh_utility_line_finish;_flazsh_utility_cancel
BUFFER=private;paint ' secret';_flazsh_utility_line_finish;_FLAZSH_HISTORY_EXECUTING=0;_flazsh_utility_preexec "$BUFFER"
_FLAZSH_CAPS=prompt;_FLAZSH_HISTORY_EXECUTING=9;BUFFER=a;paint bc;_flazsh_utility_line_finish;_flazsh_utility_preexec abc
_FLAZSH_CAPS=hist;FLAZSH_HISTORY_ENABLED=0;BUFFER=a;paint bc;_flazsh_utility_preexec abc
"#);
    assert_eq!(result.eligible, 0);
    assert_eq!(result.episodes.len(), 1);
    let e = &result.episodes[0];
    assert_eq!((e.accepted, e.retained, e.executed), (2, 0, None));
}

#[test]
fn ctrl_c_skips_line_finish_but_continuation_does_not_cancel() {
    let result = run(r#"
BUFFER=a;paint bc;accept bc
CONTEXT=cont;_flazsh_utility_line_init;check '[[ ! -s events ]]'
CONTEXT=vared;_flazsh_utility_line_init;check '[[ ! -s events ]]'
CONTEXT=start;ZLE_LINE_ABORTED=$BUFFER;BUFFER=;_flazsh_utility_line_init
check '(( _FLAZSH_UL_COUNT==0 ))'
"#);
    assert_eq!(result.eligible, 0);
    assert_eq!(result.episodes.len(), 1);
    assert_eq!(result.episodes[0].retained, 0);
    assert_eq!(result.episodes[0].executed, None);
}

#[test]
fn aborted_private_current_text_overrides_older_visible_public_buffer() {
    let result = run(r#"
BUFFER=a;paint bc;accept bc
ZLE_LINE_ABORTED='private changed before redraw';BUFFER=;CONTEXT=start;_flazsh_utility_line_init
"#);
    assert_eq!(result.eligible, 0);
    assert!(result.episodes.is_empty());
}

#[test]
fn shell_pattern_characters_are_literal_in_retention_comparison() {
    let result = run(r#"
BUFFER=e;paint '[*]';accept '[*]';_flazsh_utility_line_finish;_flazsh_utility_preexec 'e[?]'
"#);
    assert_eq!(result.episodes[0].retained, 1);
}

#[test]
fn repaint_after_shorter_manual_prefix_keeps_original_impression_credit_bound() {
    let result = run(r#"
BUFFER=ab;paint c;BUFFER=a;_flazsh_utility_edit;paint bc;accept bc
_flazsh_utility_line_finish;_flazsh_utility_preexec abc
"#);
    assert_eq!(result.episodes.len(), 1);
    assert_eq!(
        (result.episodes[0].accepted, result.episodes[0].retained),
        (1, 1)
    );
}

#[test]
fn unicode_is_counted_as_characters_and_unpainted_or_menu_ghosts_are_ignored() {
    let result = run(r#"
BUFFER=界;CURSOR=0;POSTDISPLAY=面命令;_FLAZSH_SUGGESTION=$POSTDISPLAY;_flazsh_utility_paint
check '(( _FLAZSH_UL_COUNT==0 ))'
CURSOR=1;KEYMAP=menuselect;_flazsh_utility_paint;check '(( _FLAZSH_UL_COUNT==0 ))'
KEYMAP=main;_FLAZSH_SUGGESTION=other;_flazsh_utility_paint;check '(( _FLAZSH_UL_COUNT==0 ))'
paint 面命令;accept 面命令;_flazsh_utility_line_finish;_flazsh_utility_preexec 界面命令
"#);
    assert_eq!(result.episodes.len(), 1);
    let e = &result.episodes[0];
    assert_eq!((e.accepted, e.retained, e.actions), (3, 3, 1));
}

#[test]
fn eight_accepted_episodes_survive_a_ninth_unknown_paint() {
    let result = run(r#"
BUFFER=e
for i in {1..8};do _FLAZSH_CANDIDATE_ID=$i;paint "$i";accept "$i";done
_FLAZSH_CANDIDATE_ID=9;paint 9
check '(( _FLAZSH_UL_COUNT==8 && _FLAZSH_UL_DROPPED==1 ))'
BUFFER+=9;_flazsh_utility_edit;_flazsh_utility_line_finish;_flazsh_utility_preexec "$BUFFER"
"#);
    assert_eq!(result.eligible, 1);
    assert_eq!(result.episodes.len(), 8);
    assert!(result
        .episodes
        .iter()
        .all(|e| e.retained == 1 && e.actions == 1 && e.corrections == 0));
}

#[test]
fn span_overflow_drops_unknown_credit_instead_of_guessing() {
    let result = run(r#"
BUFFER=a;paint "${(l:256::x:)}";accept "${(l:256::x:)}"
for (( i=256;i>=129;i-- ));do BUFFER="${BUFFER[1,i]}y${BUFFER[i+1,-1]}";_flazsh_utility_edit;done
check '(( _FLAZSH_UL_DROPPED>0 && ${#_FLAZSH_UL_SPAN_EP}<=128 ))'
_flazsh_utility_line_finish;_flazsh_utility_preexec "$BUFFER"
"#);
    assert_eq!(result.eligible, 1);
    assert!(result.episodes.is_empty());
}

#[test]
fn execution_lcp_and_union_overlap_never_duplicate_credit() {
    let result = run(r#"
BUFFER=e;paint cho;accept cho
# Simulate uncertain overlapping attribution; ownership must be a union.
_FLAZSH_UL_SPAN_EP+=(1);_FLAZSH_UL_SPAN_START+=(1);_FLAZSH_UL_SPAN_END+=(4)
_flazsh_utility_line_finish;_flazsh_utility_preexec ecHo
print -r -- "$(( ${#_FLAZSH_UL_LAST} ))"
"#);
    assert_eq!(result.episodes.len(), 1);
    assert_eq!(result.episodes[0].retained, 1);
    assert_eq!(result.output, "0\n");
}

#[cfg(unix)]
mod native {
    use super::quote;
    use flazsh_history::{feedback::Metrics, Event, EventKind, History};
    use flazsh_service::{Mode, Request, Response, Service};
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
        process: Process,
        master: File,
        output: Vec<u8>,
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
                .env_clear()
                .env("HOME", directory)
                .env("PATH", "/usr/bin:/bin")
                .env("TERM", "xterm-256color")
                .env("FLAZSH_SOCKET", socket)
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .stderr(Stdio::from(slave));
            // SAFETY: the pre_exec closure calls only async-signal-safe functions (setsid, ioctl) and allocates nothing.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            // SAFETY: the fd was just returned by openpty and has no other owner, so File takes sole ownership.
            Self {
                process: Process(command.spawn().unwrap()),
                // SAFETY: the fd was just returned by openpty and has no other owner, so File takes sole ownership.
                master: unsafe { File::from_raw_fd(master) },
                output: Vec::new(),
            }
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
            let end = Instant::now() + Duration::from_secs(8);
            while !condition(self) {
                self.read();
                assert!(
                    Instant::now() < end,
                    "{label}, child={:?}: {}",
                    self.process.0.try_wait(),
                    String::from_utf8_lossy(&self.output)
                );
            }
        }
        fn snapshot(&mut self, directory: &Path) -> (String, String, u64) {
            let path = directory.join("snapshot");
            let _ = fs::remove_file(&path);
            self.send(&[2]);
            // The redirect creates the file before it holds anything.
            let mut text = String::new();
            self.wait("ledger snapshot", |_| {
                text = fs::read_to_string(&path).unwrap_or_default();
                text.ends_with('\n')
            });
            let mut fields = text.trim_end().split('\0');
            (
                fields.next().unwrap().to_owned(),
                fields.next().unwrap().to_owned(),
                fields.next().unwrap().parse().unwrap(),
            )
        }
    }
    impl super::support::Terminal for Shell {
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
    fn metrics(reader: &Service) -> Metrics {
        let Response::Metrics(metrics) = reader
            .try_request(Request::Metrics)
            .unwrap()
            .blocking_recv()
            .unwrap()
            .unwrap()
        else {
            panic!("metrics")
        };
        metrics
    }
    #[test]
    #[ignore = "requires built native module and isolated native daemon PTY"]
    fn native_actual_paint_accept_preexec_privacy_and_ctrl_c_counts() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_owned();
        let directory =
            super::support::scratch_root().join(format!("native-ledger-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let database = directory.join("fixture.db");
        let mut history = History::open(&database).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let text = "printf utility-fixture";
        let mut events = Vec::new();
        for i in 0..20 {
            let sequence = i * 2 + 1;
            events.push(Event {
                session: "ledger-fixture".into(),
                sequence,
                kind: EventKind::Begin {
                    command: text.as_bytes().to_vec(),
                    host: b"fixture".to_vec(),
                    directory: directory.as_os_str().as_encoded_bytes().to_vec(),
                    started: now - 20_000 + i as i64 * 1000,
                },
            });
            events.push(Event {
                session: "ledger-fixture".into(),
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
                .env("FLAZSH_HISTORY_DB", &database)
                .env("FLAZSH_HISTORY_MODE", "read-write")
                .env("FLAZSH_DIRENV", "")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        super::support::wait_for_listener(&socket, Duration::from_secs(5));
        let (reader, ready) = Service::start(&database, Mode::ReadOnly).unwrap();
        ready.blocking_recv().unwrap().unwrap();
        let init = directory.join("init.zsh");
        fs::write(&init,format!(r#"
unset HISTFILE;SAVEHIST=0;HISTSIZE=100;bindkey -e;PROMPT='LEDGER> ';RPROMPT=
module_path=({} $module_path);zmodload flazsh || exit 80
source {}
FLAZSH_HISTORY_ENABLED=1;source {};source {}
_ledger_prompt() {{ flazsh prompt 0 }}
precmd_functions=(_flazsh_history_precmd _ledger_prompt _flazsh_utility_cancel)
_ledger_snapshot() {{ printf '%s\0%s\0%s\n' "$BUFFER" "$POSTDISPLAY" "$_FLAZSH_UL_COUNT" >| snapshot; }}
zle -N _ledger_snapshot;bindkey '^B' _ledger_snapshot
print -r -- NATIVE_LEDGER_READY
"#,quote(&root.join("flazsh-module")),quote(&root.join("flazsh-module/suggestions.zsh")),quote(&root.join("flazsh-module/history-events.zsh")),quote(&root.join("flazsh-module/utility.zsh")))).unwrap();
        let mut shell = Shell::start(&directory, &socket);
        shell.send(format!("source {}\r", quote(&init)).as_bytes());
        shell.wait("ledger editor active", |s| {
            let Some(start) = s
                .output
                .windows(21)
                .position(|b| b == b"\r\nNATIVE_LEDGER_READY")
            else {
                return false;
            };
            s.output[start + 21..]
                .windows(8)
                .any(|b| b == b"\x1b[?2004h")
        });
        shell.send(b"pri");
        shell.wait("actual native painted impression", |s| {
            let view = s.snapshot(&directory);
            view.0 == "pri" && view.1 == text[3..] && view.2 == 1
        });
        shell.send(b"\0");
        shell.wait("native accepted span", |s| s.snapshot(&directory).0 == text);
        shell.send(b"\r");
        shell.wait("executed utility counts", |_| {
            metrics(&reader).useful_executed_accepts == 1
        });
        let first = metrics(&reader);
        assert_eq!(
            (
                first.eligible_commands,
                first.shown_episodes,
                first.estimated_saved_keys
            ),
            (1, 1, text.chars().count() as i64 - 4)
        );
        shell.send(b"print -r -- manual >/dev/null\r");
        shell.wait("no suggestion denominator", |_| {
            metrics(&reader).eligible_commands == 2
        });
        shell.send(b" print -r -- private >/dev/null\r");
        shell.wait("private command finished", |s| {
            s.snapshot(&directory).0.is_empty()
        });
        assert_eq!(metrics(&reader).eligible_commands, 2);
        shell.send(b"pri");
        shell.wait("second actual impression", |s| {
            let view = s.snapshot(&directory);
            view.0 == "pri" && view.1 == text[3..] && view.2 == 1
        });
        shell.send(b"\0");
        shell.wait("cancel accepted buffer", |s| {
            s.snapshot(&directory).0 == text
        });
        // The accept is still being reported, so replies can be arriving.
        super::support::interrupt_line(&mut shell);
        assert!(
            shell.snapshot(&directory).0.is_empty(),
            "Ctrl-C left the line"
        );
        shell.wait("cancelled episode", |_| {
            metrics(&reader).cancelled_episodes == 1
        });
        let final_counts = metrics(&reader);
        assert_eq!(
            (
                final_counts.eligible_commands,
                final_counts.shown_episodes,
                final_counts.useful_executed_accepts,
                final_counts.estimated_saved_keys
            ),
            (2, 2, 1, first.estimated_saved_keys)
        );
        drop(shell);
        drop(reader);
        drop(daemon);
        fs::remove_dir_all(directory).unwrap();
    }
}
