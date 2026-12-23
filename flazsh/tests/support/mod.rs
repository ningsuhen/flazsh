//! Shared by the integration suites: where they keep scratch directories, how they know a daemon
//! is accepting, and how they send Ctrl-C to a shell.
// Each test binary compiles this module on its own, and each suite uses only some of it;
// what a suite does not call would otherwise be dead code in that binary.
#![allow(dead_code)]

use std::{
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Where a suite keeps its scratch directories: `<checkout>/.tmp`, or `$HOME/.tmp`
/// when the checkout is too deep for the unix sockets inside (104 bytes on macOS,
/// 108 on Linux, which a CI runner's workspace already reaches).
pub fn scratch_root() -> PathBuf {
    let local = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join(".tmp");
    // The longest tail a suite adds is "/native-utility-<pid>-<n>/flazsh-<uid>.sock".
    if local.as_os_str().len() <= 50 {
        local
    } else {
        PathBuf::from(std::env::var_os("HOME").unwrap()).join(".tmp")
    }
}

/// The daemon creates its socket file inside `bind()`, before `listen()`, so the file's existence
/// does not mean anything is accepting: a client that connects in that gap is refused, and the
/// errno that says why is the one a file check never reports. Wait for a listener instead.
///
/// The bound stays the caller's. This changes what is waited for, not how long: raising a bound
/// needs a measurement, and a suite that has never missed one has no measurement to offer.
pub fn wait_for_listener(socket: &Path, bound: Duration) {
    let deadline = Instant::now() + bound;
    loop {
        match UnixStream::connect(socket) {
            Ok(_) => return,
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "daemon never listened: {error:?}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// A shell on a PTY, as far as the Ctrl-C helpers need one.
pub trait Terminal {
    fn keys(&mut self, bytes: &[u8]);
    /// Everything read from the PTY so far.
    fn seen(&self) -> &[u8];
    /// Reads what has arrived, waiting briefly.
    fn read_more(&mut self);
}

/// How long a new line may take before Ctrl-C counts as held. A held one never comes by itself;
/// on a host at load 200 every one that was not held came within 3 s.
const INTERRUPT_BOUND: Duration = Duration::from_secs(10);

/// zsh writes this when the editor starts a line, and not when it repaints one.
const NEW_LINE: &[u8] = b"\x1b[?2004h";

fn new_line(terminal: &mut impl Terminal, from: usize) -> bool {
    let deadline = Instant::now() + INTERRUPT_BOUND;
    while Instant::now() < deadline {
        terminal.read_more();
        if terminal.seen()[from..]
            .windows(NEW_LINE.len())
            .any(|part| part == NEW_LINE)
        {
            return true;
        }
    }
    false
}

/// Ctrl-C where zle runs no reply handler: it must give a new line with no further key.
pub fn interrupt_idle(terminal: &mut impl Terminal) {
    let from = terminal.seen().len();
    terminal.keys(&[3]);
    assert!(new_line(terminal, from), "Ctrl-C alone gave no new line");
}

/// Ctrl-C that may land in a reply handler. Stock zsh then holds it: no new line until one more
/// key, which it eats. Only that is tolerated. A caller that goes on to read the line checks it
/// is empty, which a key that was not eaten would break.
pub fn interrupt_line(terminal: &mut impl Terminal) {
    let from = terminal.seen().len();
    terminal.keys(&[3]);
    if !new_line(terminal, from) {
        eprintln!("Ctrl-C was held; sending one more key");
        terminal.keys(b" ");
        assert!(
            new_line(terminal, from),
            "no new line after Ctrl-C and one more key"
        );
    }
}
