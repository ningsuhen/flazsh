//! One-shot prompt protocol acceptance with delayed, reordered private mock replies.
mod support;

use flazsh::framing::{encode, Frame, Parser};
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
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}
fn send(
    stream: &mut UnixStream,
    frame: &Frame,
    op: &str,
    text: &str,
    generation: u64,
    reqid: u64,
) -> io::Result<()> {
    let mut fields = frame.fields[..4].to_vec();
    fields[3] = generation.to_string().into_bytes();
    fields.extend([
        b"0".to_vec(),
        text.as_bytes().to_vec(),
        b"0".to_vec(),
        format!("RIGHT-{generation}").into_bytes(),
    ]);
    let mut bytes = Vec::new();
    encode(
        &mut bytes,
        reqid,
        op,
        &fields.iter().map(Vec::as_slice).collect::<Vec<_>>(),
    );
    stream.write_all(&bytes)
}
struct Mock {
    socket: PathBuf,
    requests: Arc<Mutex<Vec<Frame>>>,
    cancelled: Arc<Mutex<Vec<Frame>>>,
    inject: mpsc::Sender<u64>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Mock {
    fn start(directory: &Path) -> Self {
        let socket = directory.join("mock.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::<Frame>::new()));
        let cancelled = Arc::new(Mutex::new(Vec::<Frame>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<u64>();
        let (log, cancels, stopped) = (
            Arc::clone(&requests),
            Arc::clone(&cancelled),
            Arc::clone(&stop),
        );
        let worker = thread::spawn(move || {
            let mut stream = loop {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(error) => panic!("mock accept: {error}"),
                }
            };
            stream
                .set_write_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut parser = Parser::new(8192);
            while !stopped.load(Ordering::Relaxed) {
                while let Ok(current) = rx.try_recv() {
                    let frames = log.lock().unwrap().clone();
                    for frame in frames.iter().rev() {
                        let generation = frame.field_str(3).unwrap().parse::<u64>().unwrap();
                        send(
                            &mut stream,
                            frame,
                            "PROMPT_RESULT",
                            &format!("LATE-{generation}"),
                            generation,
                            frame.reqid,
                        )
                        .unwrap();
                        send(
                            &mut stream,
                            frame,
                            "PROMPT_UPDATE",
                            "FORBIDDEN-UPDATE",
                            generation,
                            frame.reqid,
                        )
                        .unwrap();
                    }
                    let frame = frames
                        .iter()
                        .find(|frame| frame.field_str(3).unwrap() == current.to_string())
                        .unwrap();
                    let mut bytes = Vec::new();
                    let fields = frame.fields[..4]
                        .iter()
                        .map(Vec::as_slice)
                        .collect::<Vec<_>>();
                    encode(&mut bytes, 0, "PONG", &fields);
                    stream.write_all(&bytes).unwrap();
                }
                let mut descriptor = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: the pointer is to one live, initialised pollfd and nfds is 1.
                if unsafe { libc::poll(&mut descriptor, 1, 5) } <= 0 {
                    continue;
                }
                let mut bytes = [0; 16384];
                let count = match stream.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(count) => count,
                    Err(_) => break,
                };
                let mut frames = Vec::new();
                parser
                    .feed(&bytes[..count], |frame| frames.push(frame.clone()))
                    .unwrap();
                for frame in frames {
                    if frame.op == "HELLO" {
                        let mut fields = frame.fields[..4].to_vec();
                        fields.extend([
                            b"mock".to_vec(),
                            b"transport,prompt".to_vec(),
                            b"0".to_vec(),
                        ]);
                        let mut bytes = Vec::new();
                        encode(
                            &mut bytes,
                            frame.reqid,
                            "HELLO_ACK",
                            &fields.iter().map(Vec::as_slice).collect::<Vec<_>>(),
                        );
                        stream.write_all(&bytes).unwrap();
                    } else if frame.op == "PROMPT_CONTEXT" {
                        let generation = frame.field_str(3).unwrap().parse::<u64>().unwrap();
                        let ordinal = {
                            let mut requests = log.lock().unwrap();
                            requests.push(frame.clone());
                            requests.len()
                        };
                        if ordinal == 2 {
                            continue;
                        }
                        send(
                            &mut stream,
                            &frame,
                            "PROMPT_RESULT",
                            "WRONG-REQID",
                            generation,
                            frame.reqid + 100,
                        )
                        .unwrap();
                        send(
                            &mut stream,
                            &frame,
                            "PROMPT_RESULT",
                            "WRONG-GENERATION",
                            generation.saturating_sub(1),
                            frame.reqid,
                        )
                        .unwrap();
                        send(
                            &mut stream,
                            &frame,
                            "PROMPT_RESULT",
                            &format!("SYNC-{generation}> "),
                            generation,
                            frame.reqid,
                        )
                        .unwrap();
                        send(
                            &mut stream,
                            &frame,
                            "PROMPT_RESULT",
                            "DUPLICATE-AFTER-COMMIT",
                            generation,
                            frame.reqid,
                        )
                        .unwrap();
                        send(
                            &mut stream,
                            &frame,
                            "PROMPT_UPDATE",
                            "UPDATE-AFTER-COMMIT",
                            generation,
                            frame.reqid,
                        )
                        .unwrap();
                    } else if frame.op == "PROMPT_CANCEL" {
                        cancels.lock().unwrap().push(frame);
                    }
                }
            }
        });
        Self {
            socket,
            requests,
            cancelled,
            inject: tx,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for Mock {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!(
                "mock generations {:?}",
                self.requests
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|frame| frame.field_str(3).unwrap().to_owned())
                    .collect::<Vec<_>>()
            );
        }
        self.stop.store(true, Ordering::Relaxed);
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
struct View {
    buffer: String,
    cursor: usize,
    keymap: String,
    prompt: String,
    right: String,
    revision: u64,
    ready: u64,
    stale: u64,
    resets: u64,
    redraws: u64,
    last_op: String,
}
/// How long the shell may take to answer before the test fails. Long, for a loaded host.
const DEADLINE: Duration = Duration::from_secs(20);
struct Shell {
    child: Child,
    master: File,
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
        let mut command = if cfg!(target_os = "macos") {
            let mut arm64 = Command::new("/usr/bin/arch");
            arm64.args(["-arm64", "/bin/zsh"]);
            arm64
        } else {
            Command::new("/bin/zsh")
        };
        command
            .args(["-d", "-i"])
            .current_dir(directory)
            .env_clear()
            .env("HOME", directory)
            .env("ZDOTDIR", directory.join("zdot"))
            .env("PATH", "/usr/bin:/bin")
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
            master: unsafe { File::from_raw_fd(master) },
            output: Vec::new(),
            stage: "initial",
        }
    }
    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
    }
    fn read(&mut self) {
        let mut descriptor = libc::pollfd {
            fd: self.master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the pointer is to one live, initialised pollfd and nfds is 1.
        if unsafe { libc::poll(&mut descriptor, 1, 10) } > 0 {
            let mut bytes = [0; 8192];
            if let Ok(count) = self.master.read(&mut bytes) {
                self.output.extend_from_slice(&bytes[..count]);
            }
        }
    }
    fn view(&mut self, directory: &Path) -> View {
        let marker = directory.join("capture.done");
        let _ = fs::remove_file(&marker);
        // Resend rarely: queued ^] bytes keep terminal input pending, and late daemon replies then
        // go unread. The widget answers only the last queued one, and renames a finished file into
        // place because a resend can overlap the read.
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
                "capture missing: {:?}",
                String::from_utf8_lossy(&self.output)
            );
        }
        let text = fs::read_to_string(directory.join("view")).unwrap();
        let fields = text.split('\0').collect::<Vec<_>>();
        View {
            buffer: fields[0].into(),
            cursor: fields[1].parse().unwrap(),
            keymap: fields[2].into(),
            prompt: fields[3].into(),
            right: fields[4].into(),
            revision: fields[5].parse().unwrap(),
            ready: fields[6].parse().unwrap(),
            stale: fields[7].parse().unwrap(),
            resets: fields[8].parse().unwrap(),
            redraws: fields[9].parse().unwrap(),
            last_op: fields[10].into(),
        }
    }
    fn expect(&mut self, directory: &Path, check: impl Fn(&View) -> bool) -> View {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let view = self.view(directory);
            if check(&view) {
                return view;
            }
            assert!(
                Instant::now() < deadline,
                "unexpected sync prompt at {}: {view:?}",
                self.stage
            );
        }
    }
}

#[test]
#[ignore = "requires built native module; private delayed one-shot protocol mock"]
fn late_out_of_order_replies_never_repaint_a_frozen_prompt_or_editing_line() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned();
    let module_directory = std::env::var_os("FLAZSH_TEST_MODULE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("flazsh-module"));
    let directory =
        support::scratch_root().join(format!("native-sync-prompt-{}", std::process::id()));
    fs::create_dir_all(directory.join("zdot")).unwrap();
    fs::write(
        directory.join("zdot/.zshenv"),
        "unsetopt GLOBAL_RCS\nSAVEHIST=0\n",
    )
    .unwrap();
    fs::write(directory.join("zdot/.zshrc"),format!(r#"
unset HISTFILE;SAVEHIST=0;bindkey -e
module_path=({} $module_path)
zmodload flazsh || exit 80
zmodload -F zsh/files b:zf_mv || exit 81
typeset -gi _FLAZSH_PROMPT_ACTIVE=1 _FLAZSH_SUGGEST_ACTIVE=0 _fixture_resets=0 _fixture_redraws=0
typeset -gi _FLAZSH_PROMPT_REVISION=0 _FLAZSH_PROMPT_READY=0 _FLAZSH_PROMPT_STALE=0
zle() {{ [[ $1 != reset-prompt ]] || (( ++_fixture_resets ));[[ $1 != -R ]] || (( ++_fixture_redraws ));builtin zle "$@"; }}
_fixture_precmd() {{ local previous=$?;flazsh prompt "$previous";return 0; }}
precmd_functions=(_fixture_precmd)
PROMPT='$_FLAZSH_PROMPT';RPROMPT='$_FLAZSH_RPROMPT';setopt promptsubst
_fixture_capture() {{ (( PENDING )) && return 0;printf '%s\0%s\0%s\0%s\0%s\0%s\0%s\0%s\0%s\0%s\0%s' "$BUFFER" "$CURSOR" "$KEYMAP" "$_FLAZSH_PROMPT" "$_FLAZSH_RPROMPT" "$_FLAZSH_PROMPT_REVISION" "$_FLAZSH_PROMPT_READY" "$_FLAZSH_PROMPT_STALE" "$_fixture_resets" "$_fixture_redraws" "$_FLAZSH_LAST_OP" >| view.tmp;zf_mv -f view.tmp view;print -r -- done >| capture.done; }}
zle -N _fixture_capture;bindkey '^]' _fixture_capture
"#,quote(&module_directory))).unwrap();
    let mock = Mock::start(&directory);
    let mut shell = Shell::start(&directory, &mock.socket);
    let first = shell.expect(&directory, |view| view.ready > 0);
    assert_eq!(first.prompt, format!("SYNC-{}> ", first.ready));
    assert_eq!((first.resets, first.redraws), (0, 0));
    let started = Instant::now();
    shell.stage = "timeout fallback";
    shell.send(b"\r");
    let fallback = shell.expect(&directory, |view| view.ready == 0 && view.stale == 1);
    assert!(
        started.elapsed() >= Duration::from_millis(35)
            && started.elapsed() < Duration::from_secs(4),
        "prompt wait must be bounded near50ms"
    );
    assert_eq!(fallback.prompt, "%~ %# ");
    assert!(fallback.right.is_empty());
    let timeout_generation = mock.requests.lock().unwrap()[1]
        .field_str(3)
        .unwrap()
        .parse::<u64>()
        .unwrap();
    shell.send(b"keep timeout buffer\x02");
    shell.stage = "typed timeout buffer";
    let frozen = shell.expect(&directory, |view| {
        view.buffer == "keep timeout buffer" && view.cursor == 18
    });
    mock.inject.send(timeout_generation).unwrap();
    shell.stage = "timeout late frame delivery";
    // The mock sends the late frames, then PONG, on one stream: PONG proves them handled.
    let mut after = shell.expect(&directory, |view| view.last_op == "PONG");
    after.last_op = frozen.last_op.clone();
    assert_eq!(
        after, frozen,
        "late timeout result/update must not change prompt, editor or redraw counters"
    );
    // The mock has sent its last frame: no handler can be running, so Ctrl-C alone must do.
    support::interrupt_idle(&mut shell);
    shell.stage = "post-cancel fresh prompt";
    shell.expect(&directory, |view| {
        view.ready > timeout_generation && view.buffer.is_empty()
    });
    shell.send(b"\r\r\r");
    shell.stage = "rapid enter flood";
    let latest = shell.expect(&directory, |view| {
        let requests = mock.requests.lock().unwrap();
        requests.len() == 6
            && view.ready.to_string() == requests.last().unwrap().field_str(3).unwrap()
    });
    assert_eq!(latest.prompt, format!("SYNC-{}> ", latest.ready));
    assert_eq!(latest.right, format!("RIGHT-{}", latest.ready));
    shell.send(b"flood buffer\x02");
    let frozen = shell.expect(&directory, |view| {
        view.buffer == "flood buffer" && view.cursor == 11
    });
    mock.inject.send(latest.ready).unwrap();
    // The mock sends the late frames, then PONG, on one stream: PONG proves them handled.
    let mut after = shell.expect(&directory, |view| view.last_op == "PONG");
    after.last_op = frozen.last_op.clone();
    assert_eq!(
        after, frozen,
        "out-of-order flood, duplicate results and updates must leave the latest prompt frozen"
    );
    assert_eq!(
        (after.resets, after.redraws),
        (0, 0),
        "FD handling must not repaint for prompt/control replies"
    );
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    assert!(requests.iter().all(|frame| frame.fields.len() == 12
        && frame.field_str(11) == Some("sync")
        && frame.field_str(1) == Some("0")));
    drop(requests);
    assert!(mock
        .cancelled
        .lock()
        .unwrap()
        .iter()
        .any(|frame| frame.fields.len() == 4
            && frame.field_str(3) == Some(timeout_generation.to_string().as_str())));
    drop(shell);
    drop(mock);
    fs::remove_dir_all(directory).unwrap();
}
