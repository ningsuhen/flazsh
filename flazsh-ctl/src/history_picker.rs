//! One local-pane picker process; exact commands leave stdout only after selection.
use super::{prefix, Client};
use flazsh::framing::Frame;
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io,
    os::{fd::AsRawFd, unix::ffi::OsStrExt},
    time::{Duration, Instant},
};
use tokio::{io::unix::AsyncFd, sync::mpsc};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
const PAGE_SIZE: usize = 20;
const MAX_QUERY: usize = 4096;
const ESCAPE_WAIT: Duration = Duration::from_millis(12);
/// Rows of the inline picker, as fzf `--height=40%` with a floor that keeps
/// the list and the "Last run" details readable.
const HEIGHT_PERCENT: usize = 40;
const MIN_HEIGHT: usize = 6;
/// Pages accumulate as the list scrolls; this bounds memory and daemon work.
const MAX_ROWS: usize = 2000;
/// Non-list rows: title rule, query/count, scopes, hint rule.
const CHROME_ROWS: usize = 4;
/// Index of the query row; the terminal cursor sits on it.
const QUERY_ROW: usize = 1;

fn picker_height(terminal_rows: usize) -> usize {
    (terminal_rows * HEIGHT_PERCENT / 100)
        .max(MIN_HEIGHT)
        .min(terminal_rows.saturating_sub(1))
        .max(1)
}
fn list_rows(height: usize) -> usize {
    height.saturating_sub(CHROME_ROWS).max(1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Session,
    Directory,
    Global,
}
impl Scope {
    fn label(self) -> &'static str {
        match self {
            Self::Session => "Session",
            Self::Directory => "Directory",
            Self::Global => "All history",
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
enum Key {
    Text(String),
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    WordBackspace,
    Clear,
    Up,
    Down,
    PageUp,
    PageDown,
    Scope(Scope),
    Enter,
    Cancel,
}
#[derive(Default)]
struct Decoder {
    pending: Vec<u8>,
    escape_at: Option<Instant>,
    paste: bool,
}
impl Decoder {
    fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.pending.extend_from_slice(bytes);
        let mut keys = Vec::new();
        while !self.pending.is_empty() {
            if self.paste {
                if self.pending.starts_with(b"\x1b[201~") {
                    self.pending.drain(..6);
                    self.paste = false;
                    continue;
                }
                if b"\x1b[201~".starts_with(&self.pending) {
                    break;
                }
                let length = char_length(self.pending[0]);
                if self.pending.len() < length {
                    break;
                }
                let text = String::from_utf8_lossy(&self.pending[..length])
                    .chars()
                    .map(|character| {
                        if character.is_control() {
                            ' '
                        } else {
                            character
                        }
                    })
                    .collect();
                keys.push(Key::Text(text));
                self.pending.drain(..length);
                continue;
            }
            if self.pending[0] == 27 {
                self.escape_at.get_or_insert_with(Instant::now);
                if self.pending.starts_with(b"\x1b[<") {
                    // SGR mouse report: ESC [ < button ; column ; row (M|m).
                    let Some(end) = self
                        .pending
                        .iter()
                        .position(|byte| matches!(byte, b'M' | b'm'))
                    else {
                        if self.pending.len() > 32 {
                            self.pending.drain(..3);
                            self.escape_at = None;
                            continue;
                        }
                        break;
                    };
                    let button = self.pending[3..end]
                        .split(|byte| *byte == b';')
                        .next()
                        .and_then(|field| std::str::from_utf8(field).ok())
                        .and_then(|field| field.parse::<u16>().ok());
                    // Wheel notches move the selection; clicks are ignored.
                    match button {
                        Some(64) => keys.push(Key::Up),
                        Some(65) => keys.push(Key::Down),
                        _ => {}
                    }
                    self.pending.drain(..=end);
                    self.escape_at = None;
                    continue;
                }
                // zle leaves the keypad in application mode (smkx), so arrows
                // arrive as SS3 (ESC O A) as often as CSI (ESC [ A).
                let sequences: &[(&[u8], Option<Key>)] = &[
                    (b"\x1b[A", Some(Key::Up)),
                    (b"\x1b[B", Some(Key::Down)),
                    (b"\x1b[C", Some(Key::Right)),
                    (b"\x1b[D", Some(Key::Left)),
                    (b"\x1bOA", Some(Key::Up)),
                    (b"\x1bOB", Some(Key::Down)),
                    (b"\x1bOC", Some(Key::Right)),
                    (b"\x1bOD", Some(Key::Left)),
                    (b"\x1b[1~", Some(Key::Home)),
                    (b"\x1b[4~", Some(Key::End)),
                    (b"\x1b[5~", Some(Key::PageUp)),
                    (b"\x1b[6~", Some(Key::PageDown)),
                    (b"\x1b[3~", Some(Key::Delete)),
                    (b"\x1b[H", Some(Key::Home)),
                    (b"\x1b[F", Some(Key::End)),
                    (b"\x1bOH", Some(Key::Home)),
                    (b"\x1bOF", Some(Key::End)),
                    (b"\x1bOP", Some(Key::Scope(Scope::Session))),
                    (b"\x1bOQ", Some(Key::Scope(Scope::Directory))),
                    (b"\x1bOR", Some(Key::Scope(Scope::Global))),
                    (b"\x1b[11~", Some(Key::Scope(Scope::Session))),
                    (b"\x1b[12~", Some(Key::Scope(Scope::Directory))),
                    (b"\x1b[13~", Some(Key::Scope(Scope::Global))),
                    (b"\x1b[200~", None),
                ];
                let mut matched = false;
                for (sequence, key) in sequences {
                    if self.pending.starts_with(sequence) {
                        self.pending.drain(..sequence.len());
                        self.escape_at = None;
                        matched = true;
                        if let Some(key) = key {
                            keys.push(clone_key(key));
                        } else {
                            self.paste = true;
                        }
                        break;
                    }
                }
                if matched {
                    continue;
                }
                if sequences
                    .iter()
                    .any(|(sequence, _)| sequence.starts_with(&self.pending))
                {
                    break;
                }
                // Unknown escape sequences are discarded, never rendered/executed.
                if self.pending.len() > 1 {
                    self.pending.remove(0);
                    while self.pending.first().is_some_and(|byte| {
                        byte.is_ascii() && !byte.is_ascii_alphanumeric() && *byte != b'~'
                    }) {
                        self.pending.remove(0);
                    }
                    if !self.pending.is_empty() {
                        self.pending.remove(0);
                    }
                    self.escape_at = None;
                    continue;
                }
                break;
            }
            let first = self.pending[0];
            let key = match first {
                3 | 4 => Some(Key::Cancel),
                10 | 13 => Some(Key::Enter),
                8 | 127 => Some(Key::Backspace),
                1 => Some(Key::Home),
                5 => Some(Key::End),
                21 => Some(Key::Clear),
                23 => Some(Key::WordBackspace),
                14 => Some(Key::Down),
                16 => Some(Key::Up),
                0..=31 => None,
                _ => {
                    let length = char_length(first);
                    if self.pending.len() < length {
                        break;
                    }
                    let text = String::from_utf8_lossy(&self.pending[..length]).into_owned();
                    self.pending.drain(..length);
                    keys.push(Key::Text(text));
                    continue;
                }
            };
            self.pending.remove(0);
            if let Some(key) = key {
                keys.push(key);
            }
        }
        if self.pending.len() > 8192 {
            self.pending.clear();
            self.paste = false;
            self.escape_at = None;
        }
        keys
    }
    /// When a lone ESC stops waiting for the rest of a possible sequence. The
    /// picker is local-pane only, so a sequence's bytes arrive together.
    fn deadline(&self) -> Option<Instant> {
        self.escape_at.map(|at| at + ESCAPE_WAIT)
    }
    fn timeout(&mut self) -> Option<Key> {
        if self.escape_at.is_some_and(|at| at.elapsed() >= ESCAPE_WAIT) {
            self.pending.clear();
            self.escape_at = None;
            Some(Key::Cancel)
        } else {
            None
        }
    }
}
fn clone_key(key: &Key) -> Key {
    match key {
        Key::Up => Key::Up,
        Key::Down => Key::Down,
        Key::Left => Key::Left,
        Key::Right => Key::Right,
        Key::PageUp => Key::PageUp,
        Key::PageDown => Key::PageDown,
        Key::Home => Key::Home,
        Key::End => Key::End,
        Key::Delete => Key::Delete,
        Key::Scope(scope) => Key::Scope(*scope),
        _ => unreachable!(),
    }
}
fn char_length(first: u8) -> usize {
    match first {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    }
}

/// The picker draws inline, under the prompt line, like fzf `--height`: it
/// reserves rows below the cursor, anchors there with DECSC, and on exit
/// erases its rows and puts the cursor back where zle left it. Mouse reports
/// turn wheel notches into selection moves instead of scrolling the terminal.
const START: &[u8] = b"\x1b[?25l\x1b[?1000h\x1b[?1006h";
const END: &[u8] = b"\x1b[0m\x1b[?1006l\x1b[?1000l\x1b[?25h";
struct Terminal {
    fd: AsyncFd<File>,
    original: libc::termios,
    flags: i32,
    foreground: Option<libc::pid_t>,
    /// Rows reserved below the anchor; 0 until `reserve`.
    reserved: usize,
}
impl Terminal {
    fn open() -> io::Result<Self> {
        // macOS kqueue rejects the /dev/tty alias. Resolve the inherited terminal
        // to its actual device; stdout may be a command-substitution pipe.
        for descriptor in [libc::STDIN_FILENO, libc::STDERR_FILENO, libc::STDOUT_FILENO] {
            let mut name = [0u8; 1024];
            // SAFETY: `name` is a writable buffer of the given length; `ttyname_r` writes a NUL-terminated name and failure on a non-tty fd is handled.
            if unsafe { libc::ttyname_r(descriptor, name.as_mut_ptr().cast(), name.len()) } != 0 {
                continue;
            }
            let length = name
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(name.len());
            let path = std::ffi::OsStr::from_bytes(&name[..length]);
            if path == std::ffi::OsStr::new("/dev/tty") {
                continue;
            }
            if let Ok(file) = OpenOptions::new().read(true).write(true).open(path) {
                return Self::from_file(file);
            }
        }
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map_err(|error| {
                io::Error::new(error.kind(), format!("no terminal to draw on ({error})"))
            })?;
        Self::from_file(tty)
    }
    fn from_file(file: File) -> io::Result<Self> {
        let raw = file.as_raw_fd();
        // SAFETY: zeroed `termios` is valid plain C data (integers); the libc call only overwrites it.
        let mut original = unsafe { std::mem::zeroed() };
        // SAFETY: `raw` is the open fd owned by `file`; `original` is a valid out-param.
        if unsafe { libc::tcgetattr(raw, &mut original) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is the open fd owned by `file`; F_GETFL takes no pointer.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: File owns this stable descriptor; no method replaces it while registered.
        let fd = unsafe { AsyncFd::register(file) }?;
        let mut terminal = Self {
            fd,
            original,
            flags,
            foreground: None,
            reserved: 0,
        };
        // SAFETY: `raw` is the open fd owned by `terminal.fd`; `tcgetpgrp` has no pointer arguments.
        let foreground = unsafe { libc::tcgetpgrp(raw) };
        // SAFETY: `getpgrp` has no preconditions.
        let group = unsafe { libc::getpgrp() };
        if foreground > 0 && foreground != group {
            terminal.foreground = Some(foreground);
            foreground_group(raw, group)?;
        }
        let mut raw_mode = terminal.original;
        // SAFETY: `raw_mode` is a valid, exclusively borrowed termios.
        unsafe { libc::cfmakeraw(&mut raw_mode) };
        // SAFETY: `raw` is an open tty fd and `raw_mode` is an initialized termios read only.
        if unsafe { libc::tcsetattr(raw, libc::TCSANOW, &raw_mode) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is an open fd; F_SETFL takes an int and no pointer.
        if unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // Bracketed paste and the keypad mode stay as zle set them.
        terminal.write_immediate(START)?;
        Ok(terminal)
    }
    /// Make `rows` rows exist below the cursor line, scrolling the screen when
    /// the prompt sits near the bottom, then anchor on the prompt line. Raw
    /// mode has no output processing, so LF keeps the cursor's column.
    fn reserve(&mut self, rows: usize) -> io::Result<()> {
        let mut bytes = vec![b'\n'; rows];
        bytes.extend_from_slice(format!("\x1b[{rows}A\x1b7").as_bytes());
        self.write_immediate(&bytes)?;
        self.reserved = rows;
        Ok(())
    }
    fn size(&self) -> (usize, usize) {
        // SAFETY: zeroed `winsize` is valid plain C data (integers); the libc call only overwrites it.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: the fd is open for the lifetime of `self`; TIOCGWINSZ writes only into the `winsize` out-param.
        if unsafe { libc::ioctl(self.fd.as_raw_fd(), libc::TIOCGWINSZ, &mut size) } == 0
            && size.ws_col > 0
            && size.ws_row > 0
        {
            (usize::from(size.ws_col), usize::from(size.ws_row))
        } else {
            (80, 24)
        }
    }
    fn write_immediate(&mut self, bytes: &[u8]) -> io::Result<()> {
        // SAFETY: the fd is open and `bytes` is a valid readable slice of the given length.
        let written =
            unsafe { libc::write(self.fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
        if written == bytes.len() as isize {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    async fn read(&self) -> io::Result<Vec<u8>> {
        loop {
            let mut ready = self.fd.readable().await?;
            match ready.try_io(|fd| {
                let mut bytes = vec![0u8; 4096];
                // SAFETY: `bytes` is a live writable buffer of exactly the length passed; the fd is open.
                let length =
                    unsafe { libc::read(fd.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
                if length < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    bytes.truncate(length as usize);
                    Ok(bytes)
                }
            }) {
                Ok(result) => return result,
                Err(_) => continue,
            }
        }
    }
    async fn draw(&self, text: &str) -> io::Result<()> {
        let mut remaining = text.as_bytes();
        while !remaining.is_empty() {
            let mut ready = self.fd.writable().await?;
            match ready.try_io(|fd| {
                // SAFETY: `remaining` is a valid readable slice of the given length; the fd is open.
                let length = unsafe {
                    libc::write(fd.as_raw_fd(), remaining.as_ptr().cast(), remaining.len())
                };
                if length < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(length as usize)
                }
            }) {
                Ok(Ok(0)) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(Ok(length)) => remaining = &remaining[length..],
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(error)) => return Err(error),
                Err(_) => continue,
            }
        }
        Ok(())
    }
}
fn foreground_group(descriptor: libc::c_int, group: libc::pid_t) -> io::Result<()> {
    // Process substitutions may start the picker in a background group. Block
    // only SIGTTOU while taking/restoring the foreground terminal lease.
    // SAFETY: zeroed `sigset_t` is valid plain C data (integers); the libc call only overwrites it.
    let mut blocked: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: zeroed `sigset_t` is valid plain C data (integers); the libc call only overwrites it.
    let mut previous = unsafe { std::mem::zeroed() };
    // SAFETY: `blocked` is a valid sigset_t out-param; sigemptyset/sigaddset only mutate it.
    unsafe {
        libc::sigemptyset(&mut blocked);
        libc::sigaddset(&mut blocked, libc::SIGTTOU);
    }
    // SAFETY: `blocked` is initialized and `previous` is a valid out-param.
    let error = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut previous) };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error));
    }
    // SAFETY: `descriptor` is an open tty fd; SIGTTOU is blocked so the call cannot stop this process.
    let changed = unsafe { libc::tcsetpgrp(descriptor, group) };
    let error = io::Error::last_os_error();
    // SAFETY: `previous` was filled by the earlier `pthread_sigmask`; a null old-set is allowed.
    unsafe {
        libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
    }
    if changed < 0 {
        Err(error)
    } else {
        Ok(())
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let raw = self.fd.as_raw_fd();
        let mut end = Vec::new();
        if self.reserved > 0 {
            // Erase every reserved row, then return to the prompt line's cursor.
            end.extend_from_slice(b"\x1b8\x1b[1B\r\x1b[J\x1b8");
        }
        end.extend_from_slice(END);
        // SAFETY: `raw` is still open (owned by `self.fd`); `end` and `self.original` are valid and read only.
        unsafe {
            libc::fcntl(raw, libc::F_SETFL, self.flags);
            libc::write(raw, end.as_ptr().cast(), end.len());
            libc::tcsetattr(raw, libc::TCSANOW, &self.original);
        }
        if let Some(group) = self.foreground {
            let _ = foreground_group(raw, group);
        }
    }
}

#[derive(Debug, Clone)]
struct Preview {
    timestamp: String,
    status: String,
    duration: String,
    host: String,
    directory: String,
}
struct State {
    query: String,
    cursor: usize,
    scope: Scope,
    revision: u64,
    rows: Vec<Vec<u8>>,
    selected: usize,
    /// First list row on screen; moves only when the selection hits an edge.
    offset: usize,
    has_next: bool,
    loading: bool,
    status: String,
    preview: Option<Preview>,
    query_due: Option<Instant>,
    preview_due: Option<Instant>,
    /// Rows still belong to an older query; shown until the new page lands,
    /// but not selectable.
    stale: bool,
    /// Preview already fetched per command, so revisiting a row is instant.
    previews: HashMap<Vec<u8>, Option<Preview>>,
    loading_since: Option<Instant>,
    /// Whether "Searching…" is shown; fast searches never flash it.
    slow: bool,
}
impl State {
    fn new(query: String) -> Self {
        let cursor = query.len();
        Self {
            query,
            cursor,
            scope: Scope::Directory,
            revision: 1,
            rows: vec![],
            selected: 0,
            offset: 0,
            has_next: false,
            loading: true,
            status: String::new(),
            preview: None,
            query_due: Some(Instant::now()),
            preview_due: None,
            stale: false,
            previews: HashMap::new(),
            loading_since: Some(Instant::now()),
            slow: false,
        }
    }
    fn changed(&mut self) {
        self.revision = self.revision.saturating_add(1);
        self.has_next = false;
        self.stale = !self.rows.is_empty();
        self.begin_loading();
        // Superseded queries are dropped by the worker, so no debounce is needed.
        self.query_due = Some(Instant::now());
        self.preview_due = None;
    }
    fn begin_loading(&mut self) {
        if !self.loading {
            self.loading_since = Some(Instant::now());
            self.slow = false;
        }
        self.loading = true;
    }
    fn finish_loading(&mut self) {
        self.loading = false;
        self.loading_since = None;
        self.slow = false;
    }
    fn selected(&self) -> Option<&[u8]> {
        self.rows.get(self.selected).map(Vec::as_slice)
    }
    fn edit(&mut self, key: Key) -> Option<Key> {
        match key {
            Key::Text(text) => {
                if self.query.len() + text.len() <= MAX_QUERY {
                    self.query.insert_str(self.cursor, &text);
                    self.cursor += text.len();
                    self.changed();
                }
            }
            Key::Backspace => {
                if self.cursor > 0 {
                    let start = self.query[..self.cursor].char_indices().last().unwrap().0;
                    self.query.drain(start..self.cursor);
                    self.cursor = start;
                    self.changed();
                }
            }
            Key::Delete => {
                if self.cursor < self.query.len() {
                    let end =
                        self.cursor + self.query[self.cursor..].chars().next().unwrap().len_utf8();
                    self.query.drain(self.cursor..end);
                    self.changed();
                }
            }
            Key::Left => {
                if self.cursor > 0 {
                    self.cursor = self.query[..self.cursor].char_indices().last().unwrap().0;
                }
            }
            Key::Right => {
                if self.cursor < self.query.len() {
                    self.cursor += self.query[self.cursor..].chars().next().unwrap().len_utf8();
                }
            }
            Key::Home => self.cursor = 0,
            Key::End => self.cursor = self.query.len(),
            Key::Clear => {
                self.query.clear();
                self.cursor = 0;
                self.changed();
            }
            Key::WordBackspace => {
                let mut start = self.cursor;
                while start > 0 && self.query[..start].chars().last().unwrap().is_whitespace() {
                    start = self.query[..start].char_indices().last().unwrap().0;
                }
                while start > 0 && !self.query[..start].chars().last().unwrap().is_whitespace() {
                    start = self.query[..start].char_indices().last().unwrap().0;
                }
                if start != self.cursor {
                    self.query.drain(start..self.cursor);
                    self.cursor = start;
                    self.changed();
                }
            }
            Key::Scope(scope) => {
                if self.scope != scope {
                    self.scope = scope;
                    self.changed();
                }
            }
            other => return Some(other),
        }
        None
    }
    /// Match count for the status row; `+` while more pages exist.
    fn count(&self) -> String {
        match (self.rows.len(), self.has_next) {
            (0, true) => "Searching...".into(),
            (0, false) => "0 matches".into(),
            (1, false) => "1 match".into(),
            (rows, more) => format!("{rows}{} matches", if more { "+" } else { "" }),
        }
    }
    /// Scroll the `rows`-tall list window just enough to show the selection.
    fn follow(&mut self, rows: usize) {
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset + rows {
            self.offset = self.selected + 1 - rows;
        }
        self.offset = self.offset.min(self.rows.len().saturating_sub(rows));
    }
    /// Fetch the next page before the selection reaches the end of the list,
    /// so scrolling never waits on the daemon.
    fn wants_more(&self, rows: usize) -> bool {
        self.has_next
            && !self.loading
            && !self.stale
            && self.rows.len() < MAX_ROWS
            && self.rows.len() <= self.selected + 2 * rows
    }
    fn select(&mut self, index: usize) {
        self.selected = index.min(self.rows.len().saturating_sub(1));
        self.preview = self
            .selected()
            .and_then(|row| self.previews.get(row).cloned())
            .flatten();
        let cached = self
            .selected()
            .is_some_and(|row| self.previews.contains_key(row));
        self.preview_due = (!cached).then(Instant::now);
    }
}
/// One printable line: control characters (ESC, BEL and the rest) and bidi
/// overrides become placeholders, so recorded bytes never drive the terminal.
pub(crate) fn safe_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|character| match character {
            '\n' | '\r' | '\t' => ' ',
            value
                if value.is_control()
                    || matches!(value,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}') =>
            {
                '�'
            }
            other => other,
        })
        .collect()
}
fn clip(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.into();
    }
    if width == 0 {
        return String::new();
    }
    let mut result = String::new();
    let mut used = 0;
    for character in text.chars() {
        let cells = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + cells > width.saturating_sub(2.min(width)) {
            break;
        }
        result.push(character);
        used += cells;
    }
    result.push_str(if width == 1 { "." } else { ".." });
    result
}
/// Whole seconds as `42s`, `3m 5s` or `1h 1m`; anything else is shown as sent.
pub(crate) fn duration(seconds: &str) -> String {
    match seconds.parse::<u64>() {
        Ok(total) if total >= 3600 => format!("{}h {}m", total / 3600, total % 3600 / 60),
        Ok(total) if total >= 60 => format!("{}m {}s", total / 60, total % 60),
        Ok(total) => format!("{total}s"),
        Err(_) => seconds.to_owned(),
    }
}
/// At most `limit` lines of `width` cells; a command cut short ends in `..`.
fn wrapped(bytes: &[u8], width: usize, limit: usize) -> Vec<String> {
    if width == 0 || limit == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let text = String::from_utf8_lossy(bytes);
    let cut = |mut lines: Vec<String>| {
        if let Some(last) = lines.last_mut() {
            let dots = if width == 1 { "." } else { ".." };
            while UnicodeWidthStr::width(last.as_str()) + dots.len() > width && last.pop().is_some()
            {
            }
            last.push_str(dots);
        }
        lines
    };
    let mut logical_lines = text.split('\n').peekable();
    while let Some(logical) = logical_lines.next() {
        let clean = safe_line(logical.as_bytes());
        let mut line = String::new();
        let mut cells = 0;
        for character in clean.chars() {
            let size = UnicodeWidthChar::width(character).unwrap_or(0);
            if cells + size > width && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                cells = 0;
                if lines.len() >= limit {
                    return cut(lines);
                }
            }
            // A wide character cannot fit a one-cell preview. Never let it
            // wrap into the adjacent pane or a terminal row below this one.
            if size > width {
                line.push('�');
                cells += 1;
            } else {
                line.push(character);
                cells += size;
            }
        }
        lines.push(line);
        if lines.len() >= limit {
            return if logical_lines.peek().is_some() {
                cut(lines)
            } else {
                lines
            };
        }
    }
    lines
}
fn cell(text: &str, width: usize, style: &str) -> String {
    let text = clip(text, width);
    let padding = width.saturating_sub(UnicodeWidthStr::width(text.as_str()));
    format!("{style}{text}{}\x1b[0m", " ".repeat(padding))
}
/// One palette for every region, made only of attributes the terminal theme
/// defines: default foreground and background (never painted, so the picker
/// sits on the user's own background, light or dark), the theme's ANSI blue,
/// magenta, green and red, and faint for secondary text. Solarized, or any
/// other theme, therefore restyles the picker with no configuration.
#[derive(Clone, Copy)]
struct Palette {
    text: &'static str,
    accent: &'static str,
    muted: &'static str,
    matched: &'static str,
    border: &'static str,
    success: &'static str,
    failure: &'static str,
}
const PALETTE: Palette = Palette {
    text: "39",
    accent: "34",
    muted: "2",
    matched: "35",
    border: "2",
    success: "32",
    failure: "31",
};
impl Palette {
    /// SGR for a region; the selected row is bold rather than a painted band.
    fn style(self, foreground: &str, selected: bool) -> String {
        if selected {
            format!("\x1b[0;1;{foreground}m")
        } else {
            format!("\x1b[0;{foreground}m")
        }
    }
}

/// Highlight the first case-sensitive subsequence, matching the search service.
/// Never highlight stale results or partial matches. ANSI is added after clipping.
fn command_cell(text: &str, query: &str, width: usize, selected: bool, palette: Palette) -> String {
    let base = palette.style(palette.text, selected);
    let text_width = width.saturating_sub(2);
    let clipped = clip(text, text_width);
    let source_end = if UnicodeWidthStr::width(text) > text_width {
        clipped.len().saturating_sub(text_width.min(2))
    } else {
        clipped.len()
    };
    let mut wanted = query.chars().peekable();
    let mut matches = Vec::new();
    for (index, character) in text.char_indices() {
        if wanted.peek() == Some(&character) {
            matches.push(index);
            wanted.next();
        }
    }
    if wanted.peek().is_some() {
        matches.clear();
    }
    let mut out = format!(
        "{}{} {base}",
        palette.style(palette.accent, selected),
        if selected { ">" } else { " " }
    );
    for (index, character) in clipped.char_indices() {
        // The synthetic ellipsis must never be highlighted as source text.
        if index < source_end && matches.binary_search(&index).is_ok() {
            out.push_str(&format!(
                "{}\x1b[1m{character}{base}",
                palette.style(palette.matched, selected)
            ));
        } else {
            out.push(character);
        }
    }
    out.push_str(&" ".repeat(text_width.saturating_sub(UnicodeWidthStr::width(clipped.as_str()))));
    out.push_str("\x1b[0m");
    out
}

/// Screen content as one string per row, plus the 1-based query cursor column.
fn render_lines(state: &State, width: usize, height: usize) -> (Vec<String>, usize) {
    render_themed(state, width, height, PALETTE)
}
fn render_themed(
    state: &State,
    width: usize,
    height: usize,
    palette: Palette,
) -> (Vec<String>, usize) {
    let height = height.max(1);
    // Leave the last column untouched to avoid arming terminal autowrap.
    let frame_width = width.saturating_sub(1).max(1);
    if frame_width < 16 || height < 6 {
        let mut lines = vec![
            clip("History", frame_width),
            clip(
                &format!("> {}", safe_line(state.query.as_bytes())),
                frame_width,
            ),
            clip(state.scope.label(), frame_width),
        ];
        lines.extend(
            state
                .rows
                .iter()
                .skip(state.offset)
                .map(|row| clip(&safe_line(row), frame_width)),
        );
        lines.truncate(height);
        return (lines, frame_width);
    }
    let base = palette.style(palette.text, false);
    let muted = palette.style(palette.muted, false);
    let accent = format!("{}\x1b[1m", palette.style(palette.accent, false));
    let border = palette.style(palette.border, false);
    // A rounded box, like fzf's --border=rounded: content is laid out two
    // cells narrower and each row gets a side rule on either end.
    let outer = frame_width;
    let frame_width = outer - 2;
    let edge = |left: char, label: &str, style: &str, right: char| {
        let label = clip(label, frame_width);
        format!(
            "{border}{left}{style}{label}{border}{}{right}\x1b[0m",
            "─".repeat(frame_width - UnicodeWidthStr::width(label.as_str()))
        )
    };
    let mut lines = vec![edge('╭', " History ", &accent, '╮')];
    let count = if state.slow {
        "Searching..."
    } else {
        &state.status
    };
    // A match count stays short; an error message may take most of the row.
    let counted = state.slow || state.status == state.count();
    let count = clip(
        &safe_line(count.as_bytes()),
        if counted || frame_width < 30 {
            (frame_width / 3).min(24)
        } else {
            frame_width * 2 / 3
        },
    );
    let count_width = if count.is_empty() {
        0
    } else {
        UnicodeWidthStr::width(count.as_str()) + 2
    };
    let query_width = frame_width - 2 - count_width;
    let query = safe_line(state.query.as_bytes());
    let cursor_cells =
        UnicodeWidthStr::width(safe_line(&state.query.as_bytes()[..state.cursor]).as_str());
    let mut start = 0;
    let mut skipped = 0;
    for (index, character) in query.char_indices() {
        if cursor_cells.saturating_sub(skipped) < query_width {
            break;
        }
        skipped += UnicodeWidthChar::width(character).unwrap_or(0);
        start = index + character.len_utf8();
    }
    lines.push(format!(
        "{accent}>{base} {}{}",
        cell(&query[start..], query_width, &base),
        cell(&format!("  {count}"), count_width, &muted)
    ));
    let scopes = if frame_width >= 42 {
        [
            (Scope::Session, "F1 Session"),
            (Scope::Directory, "F2 Directory"),
            (Scope::Global, "F3 All"),
        ]
    } else {
        [
            (Scope::Session, "F1"),
            (Scope::Directory, "F2"),
            (Scope::Global, "F3"),
        ]
    };
    let mut scope_line = String::new();
    let mut remaining = frame_width;
    for (scope, label) in scopes {
        let label = if scope == state.scope {
            format!("[{label}]  ")
        } else {
            format!("{label}  ")
        };
        let size = UnicodeWidthStr::width(label.as_str()).min(remaining);
        scope_line.push_str(&cell(
            &label,
            size,
            if scope == state.scope {
                &accent
            } else {
                &muted
            },
        ));
        remaining -= size;
    }
    scope_line.push_str(&cell("", remaining, &base));
    lines.push(scope_line);

    let preview_width = if width >= 80 && height >= 9 {
        frame_width * 45 / 100
    } else {
        0
    };
    let list_width = frame_width
        - if preview_width > 0 {
            preview_width + 3
        } else {
            0
        };
    let list_height = list_rows(height);
    let mut details = vec![("Last run".to_owned(), palette.accent)];
    if let Some(preview) = &state.preview {
        let (status, color) = match preview.status.as_str() {
            "0" => ("OK 0".to_owned(), palette.success),
            "running" => ("RUNNING".to_owned(), palette.matched),
            code => (format!("ERR {code}"), palette.failure),
        };
        details.extend([
            (format!("Time: {}", preview.timestamp), palette.muted),
            (format!("{status}  {}", duration(&preview.duration)), color),
            (format!("Host: {}", preview.host), palette.muted),
            (format!("Directory: {}", preview.directory), palette.muted),
        ]);
    } else {
        let label = if state.selected().is_none() {
            "No selection"
        } else if state
            .selected()
            .is_some_and(|command| state.previews.contains_key(command))
        {
            "No run details"
        } else {
            "Loading details..."
        };
        details.push((label.to_owned(), palette.muted));
    }
    // At short heights, preserve the heading/status and at least one command row.
    details.truncate(list_height.saturating_sub(2).max(1));
    details.push(("Command:".into(), palette.muted));
    if let Some(command) = state.selected() {
        details.extend(
            wrapped(
                command,
                preview_width,
                list_height.saturating_sub(details.len()),
            )
            .into_iter()
            .map(|line| (line, palette.text)),
        );
    }
    let error =
        !state.loading && !state.stale && !state.status.is_empty() && state.status != state.count();
    for offset in 0..list_height {
        let index = state.offset + offset;
        let content = if offset == 0 && state.rows.is_empty() && !state.loading {
            let message = if error {
                "Could not load history"
            } else {
                match (state.scope, state.query.is_empty()) {
                    (Scope::Session, true) => "No history in this session yet — F3 shows all",
                    (Scope::Directory, true) => "No history in this directory yet — F3 shows all",
                    (Scope::Global, true) => "No history yet",
                    (Scope::Global, false) => "No matches — edit query",
                    (_, false) => "No matches — edit query, or F3 searches all",
                }
            };
            cell(
                message,
                list_width,
                &palette.style(
                    if error {
                        palette.failure
                    } else {
                        palette.muted
                    },
                    false,
                ),
            )
        } else {
            let text = state
                .rows
                .get(index)
                .map(|command| safe_line(command))
                .unwrap_or_default();
            command_cell(
                &text,
                if state.stale { "" } else { &query },
                list_width,
                index == state.selected && index < state.rows.len(),
                palette,
            )
        };
        if preview_width > 0 {
            let (detail, color) = details
                .get(offset)
                .map(|(text, color)| (text.as_str(), *color))
                .unwrap_or(("", palette.text));
            lines.push(format!(
                "{content}{border} │ {}",
                cell(
                    &safe_line(detail.as_bytes()),
                    preview_width,
                    &palette.style(color, false)
                )
            ));
        } else {
            lines.push(content);
        }
    }
    for line in lines.iter_mut().skip(1) {
        *line = format!("{border}│\x1b[0m{line}{border}│\x1b[0m");
    }
    lines.push(edge(
        '╰',
        if frame_width < 29 {
            " Enter | Esc "
        } else {
            " Enter insert | Esc cancel "
        },
        &muted,
        '╯',
    ));
    (
        lines,
        (4 + cursor_cells.saturating_sub(skipped)).min(3 + query_width),
    )
}
/// Rows already on screen; lets repaints send only what changed.
#[derive(Default)]
struct Screen {
    rows: Vec<String>,
    size: (usize, usize),
}
/// Cursor to the start of picker row `index`: back to the DECSC anchor on the
/// prompt line, then down. Relative moves never depend on where the prompt is.
fn row_at(index: usize) -> String {
    format!("\x1b8\x1b[{}B\r", index + 1)
}
impl Screen {
    /// Bytes that turn the picker rows into `lines`. Unchanged rows are not
    /// resent, and the update is bracketed in synchronized-output mode so
    /// terminals that support it never show a half-drawn frame.
    fn paint(&mut self, lines: Vec<String>, cursor: usize, size: (usize, usize)) -> String {
        let full = self.rows.is_empty() || self.size != size;
        let mut out = String::from("\x1b[?2026h\x1b[?25l");
        for (index, line) in lines.iter().enumerate() {
            if full || self.rows.get(index) != Some(line) {
                out.push_str(&format!("{}{}\x1b[K", row_at(index), line));
            }
        }
        // Blank rows the previous frame used and this one does not.
        let previous = if full {
            self.size.1.max(self.rows.len())
        } else {
            self.rows.len()
        };
        for index in lines.len()..previous.max(lines.len()) {
            out.push_str(&format!("{}\x1b[K", row_at(index)));
        }
        if lines.len() > QUERY_ROW {
            out.push_str(&row_at(QUERY_ROW));
            if cursor > 1 {
                out.push_str(&format!("\x1b[{}C", cursor - 1));
            }
            out.push_str("\x1b[?25h");
        }
        out.push_str("\x1b[?2026l");
        self.rows = lines;
        self.size = size;
        out
    }
}
#[cfg(test)]
fn render(state: &State, width: usize, height: usize) -> String {
    let (lines, cursor) = render_lines(state, width, height);
    Screen::default().paint(lines, cursor, (width, height))
}

struct SearchPage {
    token: u64,
    has_next: bool,
    commands: Vec<Vec<u8>>,
}
fn number(frame: &Frame, index: usize) -> anyhow::Result<u64> {
    frame
        .field_str(index)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid history field {index}"))
}
fn parse_page(frame: Frame) -> anyhow::Result<SearchPage> {
    anyhow::ensure!(frame.op == "SEARCH_RESULT", "history search unavailable");
    number(&frame, 4)?; // snapshot generation: validated, not shown
    let has_next = number(&frame, 5)? != 0;
    let count = number(&frame, 6)? as usize;
    let token = number(&frame, 7)?;
    anyhow::ensure!(
        count <= PAGE_SIZE && frame.fields.len() == 8 + count && token > 0,
        "invalid history page"
    );
    Ok(SearchPage {
        token,
        has_next,
        commands: frame.fields.into_iter().skip(8).collect(),
    })
}
fn timestamp(bytes: &[u8]) -> String {
    let Some(timestamp) = std::str::from_utf8(bytes)
        .ok()
        .and_then(|value| value.parse::<libc::time_t>().ok())
    else {
        return "time unknown".into();
    };
    // SAFETY: zeroed `tm` is valid plain C data (integers); the libc call only overwrites it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let mut buffer = [0u8; 64];
    // SAFETY: `timestamp` and `tm` are live locals; `localtime_r` only writes `tm`.
    if unsafe { libc::localtime_r(&timestamp, &mut tm) }.is_null() {
        return "time unknown".into();
    }
    // SAFETY: `buffer` is a live writable array of the length passed; the format is a NUL-terminated C literal and `tm` was filled by `localtime_r`.
    let length = unsafe {
        libc::strftime(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            c"%Y-%m-%d %H:%M".as_ptr(),
            &tm,
        )
    };
    String::from_utf8_lossy(&buffer[..length]).into_owned()
}
fn parse_preview(frame: Frame) -> anyhow::Result<Option<Preview>> {
    anyhow::ensure!(
        frame.op == "DETAIL_RESULT",
        "occurrence preview unavailable"
    );
    if number(&frame, 4)? == 0 {
        return Ok(None);
    }
    anyhow::ensure!(
        number(&frame, 4)? == 1 && frame.fields.len() == 13,
        "invalid occurrence preview"
    );
    Ok(Some(Preview {
        timestamp: timestamp(&frame.fields[6]),
        status: if frame.fields[7].is_empty() {
            "running".into()
        } else {
            safe_line(&frame.fields[7])
        },
        duration: if frame.fields[8].is_empty() {
            "?".into()
        } else {
            safe_line(&frame.fields[8])
        },
        host: safe_line(&frame.fields[10]),
        directory: safe_line(&frame.fields[11]),
    }))
}
/// The shell's logical directory, the path history rows store: `$PWD` when it names the
/// physical working directory (it keeps symlinks, e.g. macOS `/tmp` for `/private/tmp`),
/// else the physical path (a stale or relative `$PWD`).
fn logical_directory(pwd: Option<&std::path::Path>, physical: Option<&std::path::Path>) -> Vec<u8> {
    use std::os::unix::fs::MetadataExt;
    let same = |a: &std::path::Path, b: &std::path::Path| match (
        std::fs::metadata(a),
        std::fs::metadata(b),
    ) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    };
    let chosen = match (pwd, physical) {
        (Some(pwd), Some(physical)) if pwd.is_absolute() && same(pwd, physical) => Some(pwd),
        (_, physical) => physical,
    };
    chosen
        .map(|path| path.as_os_str().as_bytes().to_vec())
        .unwrap_or_default()
}
#[derive(Clone)]
struct PickerContext {
    directory: Vec<u8>,
    session: Option<Vec<u8>>,
}
impl PickerContext {
    fn current() -> Self {
        Self {
            directory: logical_directory(
                std::env::var_os("PWD").as_deref().map(std::path::Path::new),
                std::env::current_dir().ok().as_deref(),
            ),
            session: std::env::var_os("FLAZSH_PICKER_SESSION")
                .filter(|value| !value.is_empty())
                .map(|value| value.as_bytes().to_vec()),
        }
    }
    fn scope(&self, scope: Scope) -> anyhow::Result<(&'static str, Vec<u8>, Vec<u8>)> {
        Ok(match scope {
            Scope::Global => ("global", vec![], vec![]),
            Scope::Directory => ("directory", self.directory.clone(), vec![]),
            Scope::Session => {
                if let Some(session) = &self.session {
                    ("session", session.clone(), vec![])
                } else {
                    anyhow::bail!(
                        "Session scope unavailable: shell session identity was not supplied"
                    );
                }
            }
        })
    }
}
enum Work {
    Search {
        revision: u64,
        scope: Scope,
        query: String,
    },
    /// The next page of the active search; pages accumulate in the list.
    Page {
        revision: u64,
    },
    Preview {
        revision: u64,
        command: Vec<u8>,
    },
    Stop,
}
enum Update {
    Page {
        revision: u64,
        page: usize,
        data: SearchPage,
    },
    Preview {
        revision: u64,
        command: Vec<u8>,
        data: Option<Preview>,
    },
    Error {
        revision: u64,
        message: String,
    },
}
async fn request(
    client: &mut Client,
    operation: &str,
    extra: Vec<Vec<u8>>,
) -> anyhow::Result<Frame> {
    let mut fields = prefix();
    fields.extend(extra);
    let references: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    tokio::time::timeout(
        Duration::from_secs(2),
        client.roundtrip(operation, &references),
    )
    .await
    .map_err(|_| anyhow::anyhow!("History service timed out"))?
}
async fn worker(
    mut receiver: mpsc::Receiver<Work>,
    updates: mpsc::Sender<Update>,
    context: PickerContext,
) {
    let mut client = match Client::connect().await {
        Ok(client) => client,
        Err(error) => {
            let _ = updates
                .send(Update::Error {
                    revision: 0,
                    message: error.to_string(),
                })
                .await;
            return;
        }
    };
    let mut token: Option<u64> = None;
    let mut active_scope = None;
    let mut scope_token = 0u64;
    let mut active_revision = 0;
    let mut page_index = 0usize;
    // One slot per kind: a newer request of a kind replaces the queued one,
    // so the daemon never answers intermediate keystrokes, but a queued page
    // is never lost to a preview (or the reverse). A search supersedes both.
    // At most one request is outstanding on the socket.
    let (mut search, mut page, mut preview) = (None, None, None);
    loop {
        let idle = search.is_none() && page.is_none() && preview.is_none();
        let mut stop = false;
        let mut place = |work: Work| match work {
            Work::Stop => stop = true,
            Work::Search { .. } => {
                search = Some(work);
                page = None;
                preview = None;
            }
            Work::Page { .. } => page = Some(work),
            Work::Preview { .. } => preview = Some(work),
        };
        if idle {
            match receiver.recv().await {
                Some(work) => place(work),
                None => break,
            }
        }
        while let Ok(next) = receiver.try_recv() {
            place(next);
        }
        if stop {
            if let Some(token) = token {
                let _ = request(&mut client, "CANCEL", vec![token.to_string().into_bytes()]).await;
            }
            return;
        }
        let Some(work) = search
            .take()
            .or_else(|| page.take())
            .or_else(|| preview.take())
        else {
            continue;
        };
        let revision = match &work {
            Work::Search { revision, .. }
            | Work::Page { revision, .. }
            | Work::Preview { revision, .. } => *revision,
            Work::Stop => unreachable!(),
        };
        let result: anyhow::Result<Option<Update>> = async {
            match work {
                Work::Search {
                    revision,
                    scope,
                    query,
                } => {
                    if let Some(old) = token.take() {
                        let _ = request(&mut client, "CANCEL", vec![old.to_string().into_bytes()])
                            .await;
                    }
                    if active_scope != Some(scope) {
                        let (kind, value, host) = context.scope(scope)?;
                        if scope == Scope::Global {
                            scope_token = 0;
                        } else {
                            let ready = request(
                                &mut client,
                                "SEARCH_SCOPE",
                                vec![kind.as_bytes().to_vec(), value, host],
                            )
                            .await?;
                            anyhow::ensure!(
                                ready.op == "SCOPE_READY",
                                "{} scope unavailable",
                                scope.label()
                            );
                            scope_token = number(&ready, 4)?;
                        }
                        active_scope = Some(scope);
                    }
                    let page = parse_page(
                        request(
                            &mut client,
                            "SEARCH",
                            vec![
                                query.into_bytes(),
                                scope_token.to_string().into_bytes(),
                                PAGE_SIZE.to_string().into_bytes(),
                            ],
                        )
                        .await?,
                    )?;
                    token = Some(page.token);
                    active_revision = revision;
                    page_index = 0;
                    Ok(Some(Update::Page {
                        revision,
                        page: 0,
                        data: page,
                    }))
                }
                Work::Page { revision } => {
                    if revision != active_revision {
                        return Ok(None);
                    }
                    let Some(token) = token else { return Ok(None) };
                    let page = parse_page(
                        request(
                            &mut client,
                            "SEARCH_PAGE",
                            vec![
                                token.to_string().into_bytes(),
                                PAGE_SIZE.to_string().into_bytes(),
                            ],
                        )
                        .await?,
                    )?;
                    page_index = page_index.saturating_add(1);
                    Ok(Some(Update::Page {
                        revision,
                        page: page_index,
                        data: page,
                    }))
                }
                Work::Preview { revision, command } => {
                    if revision != active_revision {
                        return Ok(None);
                    }
                    let data = parse_preview(
                        request(
                            &mut client,
                            "OCCURRENCES",
                            vec![command.clone(), b"0".to_vec(), b"1".to_vec()],
                        )
                        .await?,
                    )?;
                    Ok(Some(Update::Preview {
                        revision,
                        command,
                        data,
                    }))
                }
                Work::Stop => unreachable!(),
            }
        }
        .await;
        let update = match result {
            Ok(Some(update)) => update,
            Ok(None) => continue,
            Err(error) => Update::Error {
                revision,
                message: error.to_string(),
            },
        };
        if updates.send(update).await.is_err() {
            return;
        }
    }
    if let Some(token) = token {
        let _ = request(&mut client, "CANCEL", vec![token.to_string().into_bytes()]).await;
    }
}

/// Root CLI seam: `history_picker::run(&args[1..]).await?`.
/// stdout is either empty (canceled) or one byte-exact command followed by NUL.
pub(super) async fn run(args: &[String]) -> anyhow::Result<()> {
    let query = match args {
        [] => String::new(),
        [flag, value] if flag == "--query" => value.clone(),
        _ => anyhow::bail!("usage: flazsh-ctl history-picker [--query text]"),
    };
    anyhow::ensure!(query.len() <= MAX_QUERY, "history query exceeds 4096 bytes");
    let mut terminal = Terminal::open()?;
    terminal.reserve(picker_height(terminal.size().1))?;
    let mut state = State::new(query);
    let mut decoder = Decoder::default();
    let (work_sender, work_receiver) = mpsc::channel(8);
    let (updates_sender, mut updates) = mpsc::channel(8);
    let task = tokio::spawn(worker(
        work_receiver,
        updates_sender,
        PickerContext::current(),
    ));
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The frame never outgrows the rows reserved under the prompt.
    let frame = |size: (usize, usize), reserved: usize| {
        (size.0.max(1), picker_height(size.1).min(reserved).max(1))
    };
    let mut dimensions = frame(terminal.size(), terminal.reserved);
    let mut repaint = true;
    let mut screen = Screen::default();
    let mut selected = None;
    // Keystrokes during a query refresh apply only to that query's results,
    // never the stale rows still on screen. Fast Enter must not be swallowed.
    let mut deferred_keys: Vec<(u64, Key)> = Vec::new();
    let mut updates_open = true;
    let outcome: anyhow::Result<()>=async {
        loop {
            // Requests leave the moment state asks for them, not on the next tick.
            if state.query_due.is_some() && work_sender.try_send(Work::Search {revision:state.revision,scope:state.scope,query:state.query.clone()}).is_ok() {state.query_due=None;}
            if !state.stale && state.preview_due.is_some() {
                if let Some(command)=state.selected() {if work_sender.try_send(Work::Preview {revision:state.revision,command:command.to_vec()}).is_ok() {state.preview_due=None;}} else {state.preview_due=None;}
            }
            let visible=list_rows(dimensions.1);
            if state.wants_more(visible) && work_sender.try_send(Work::Page {revision:state.revision}).is_ok() {state.begin_loading();}
            if repaint {state.follow(visible);let (lines,cursor)=render_lines(&state,dimensions.0,dimensions.1);terminal.draw(&screen.paint(lines,cursor,dimensions)).await?;repaint=false;}
            let mut keys=Vec::new();
            tokio::select! {
                bytes=terminal.read()=> {let bytes=bytes?;if bytes.is_empty() {break;}keys=decoder.feed(&bytes);},
                update=updates.recv(), if updates_open=> {
                    match update {
                        Some(Update::Page {revision,page,data}) if revision==state.revision=> {
                            state.finish_loading();state.has_next=data.has_next;
                            // Page 0 answers a new query; later pages extend the list in place.
                            if page==0 {state.stale=false;state.rows=data.commands;state.offset=0;state.select(0);}
                            else {let was_empty=state.rows.is_empty();state.rows.extend(data.commands);state.rows.truncate(MAX_ROWS);if was_empty {state.select(0);}}
                            keys.extend(deferred_keys.drain(..).filter_map(|(query_revision, key)| (query_revision == revision).then_some(key)));
                            state.status=state.count();
                            repaint=true;
                        },
                        Some(Update::Preview {revision,command,data}) if revision==state.revision && state.selected()==Some(command.as_slice())=>{if state.previews.len()>=512 {state.previews.clear();}state.previews.insert(command,data.clone());state.preview=data;repaint=true;},
                        Some(Update::Error {revision,message}) if revision==0 || revision==state.revision=>{state.finish_loading();state.stale=false;state.status=message;repaint=true;},
                        None=>{updates_open=false;state.finish_loading();state.stale=false;state.status="History connection closed. Esc cancels.".into();repaint=true;},
                        _=>{},
                    }
                },
                _=async {tokio::time::sleep_until(decoder.deadline().expect("guarded").into()).await}, if decoder.deadline().is_some()=> {
                    if let Some(key)=decoder.timeout() {keys.push(key);}
                },
                _=tick.tick()=> {
                    let size=frame(terminal.size(),terminal.reserved);if size!=dimensions {dimensions=size;repaint=true;}
                    if let Some(key)=decoder.timeout() {keys.push(key);}
                    // Background prefetch never flashes a status; a slow new query does.
                    if !state.slow && (state.stale || state.rows.is_empty()) && state.loading_since.is_some_and(|since|since.elapsed()>=Duration::from_millis(150)) {state.slow=true;repaint=true;}
                },
                signal=tokio::signal::ctrl_c()=>{signal?;break;},
            }
            for key in keys {
                let Some(key)=state.edit(key) else {deferred_keys.retain(|(revision, _)| *revision == state.revision);repaint=true;continue};
                match key {
                    Key::Cancel=>return Ok(()),
                    // Rows on screen may belong to the previous query, or the next
                    // page is still on its way: replay the key when the rows land.
                    Key::Enter|Key::Up|Key::Down|Key::PageUp|Key::PageDown if state.stale || (state.loading && state.rows.is_empty())=>{if deferred_keys.len() < 64 {deferred_keys.push((state.revision,key));}},
                    Key::Down|Key::PageDown if state.loading && state.selected+1>=state.rows.len()=>{if deferred_keys.len() < 64 {deferred_keys.push((state.revision,key));}},
                    Key::Enter=>{if let Some(command)=state.selected() {anyhow::ensure!(!command.contains(&0),"selected command contains NUL");selected=Some(command.to_vec());return Ok(());}},
                    Key::Up=>{state.select(state.selected.saturating_sub(1));repaint=true;},
                    Key::Down=>{state.select(state.selected+1);repaint=true;},
                    Key::PageUp=>{state.select(state.selected.saturating_sub(visible));repaint=true;},
                    Key::PageDown=>{state.select(state.selected+visible);repaint=true;},
                    _=>{},
                }
            }
        }
        Ok(())
    }.await;
    // Restore immediately, before waiting on optional daemon cleanup or stdout.
    drop(terminal);
    let _ = work_sender.try_send(Work::Stop);
    drop(work_sender);
    drop(updates);
    let mut task = task;
    if tokio::time::timeout(Duration::from_millis(150), &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
    outcome?;
    if let Some(command) = selected {
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&command)?;
        stdout.write_all(&[0])?;
        stdout.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd};
    #[test]
    fn history_picker_directory_scope_keeps_a_symlinked_pwd() {
        let root = std::env::temp_dir().join(format!("flazsh-picker-pwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let physical = std::fs::canonicalize(root.join("real")).unwrap();
        let bytes = |path: &std::path::Path| path.as_os_str().as_bytes().to_vec();
        // Reached through the symlink: the scope is the path the shell (and history) uses.
        let link = root.join("link");
        assert_eq!(
            logical_directory(Some(&link), Some(&physical)),
            bytes(&link)
        );
        // A stale, relative or missing PWD falls back to the physical directory.
        let other = root.join("other");
        assert_eq!(
            logical_directory(Some(&other), Some(&physical)),
            bytes(&physical)
        );
        let relative = std::path::Path::new("link");
        assert_eq!(
            logical_directory(Some(relative), Some(&physical)),
            bytes(&physical)
        );
        assert_eq!(logical_directory(None, Some(&physical)), bytes(&physical));
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn input_decodes_split_keys_unicode_and_literal_paste() {
        let mut decoder = Decoder::default();
        assert!(decoder.feed(b"\x1b[").is_empty());
        assert_eq!(decoder.feed(b"A"), vec![Key::Up]);
        assert!(decoder.feed(&[0xe7, 0x95]).is_empty());
        assert_eq!(decoder.feed(&[0x8c]), vec![Key::Text("界".into())]);
        assert!(decoder.feed(b"\x1b[200~").is_empty());
        let pasted = decoder.feed(b"hello\nworld\x1b[201~");
        assert!(pasted.iter().all(|key| matches!(key, Key::Text(_))));
        assert!(!decoder.paste);
        assert!(decoder.feed(b"\x1b").is_empty());
        decoder.escape_at = Some(Instant::now() - Duration::from_millis(40));
        assert_eq!(decoder.timeout(), Some(Key::Cancel));
        assert_eq!(decoder.feed(&[3]), vec![Key::Cancel]);
    }
    #[test]
    fn editing_keeps_utf8_boundaries_and_never_changes_command_bytes() {
        let mut state = State::new("a界🙂".into());
        state.edit(Key::Left);
        state.edit(Key::Backspace);
        assert_eq!(state.query, "a🙂");
        state.edit(Key::Delete);
        assert_eq!(state.query, "a");
        let command = b"printf '\xff'\n\ttrailing newline\n".to_vec();
        state.rows = vec![command.clone()];
        state.selected = 0;
        let screen = render(&state, 40, 20);
        assert!(screen.contains("Enter insert"));
        assert_eq!(state.selected(), Some(command.as_slice()));
        assert!(!safe_line(b"echo \x1b[31mred\x07\r\n").contains('\x1b'));
        assert!(UnicodeWidthStr::width(clip("界界abc", 4).as_str()) <= 4);
        assert!(UnicodeWidthStr::width(clip("e\u{301}abc", 3).as_str()) <= 3);
    }
    fn lines_of(screen: &str) -> usize {
        screen.matches("\x1b[K").count()
    }
    pub(super) fn visible(text: &str) -> String {
        let mut plain = String::new();
        let mut escape = false;
        for character in text.chars() {
            if character == '\x1b' {
                escape = true;
            } else if escape {
                if character.is_ascii_alphabetic() {
                    escape = false;
                }
            } else {
                plain.push(character);
            }
        }
        plain
    }
    #[test]
    fn theme_colors_rounded_frame_selection_and_matches_fit_every_size() {
        let mut state = State::new("界g".into());
        state.rows = vec!["界 git status".as_bytes().to_vec()];
        state.finish_loading();
        state.stale = false;
        state.status = state.count();
        {
            let palette = PALETTE;
            for width in [1, 16, 20, 40, 79, 80, 100] {
                for height in [1, 3, 6, 12] {
                    let (lines, cursor) = render_themed(&state, width, height, palette);
                    assert!(lines.len() <= height);
                    assert!((1..=width).contains(&cursor));
                    for line in &lines {
                        assert!(
                            UnicodeWidthStr::width(visible(line).as_str())
                                <= width.saturating_sub(1).max(1)
                        );
                        // The terminal's own background shows through: nothing is
                        // painted and nothing is reversed, on light or dark themes.
                        assert!(!line.contains("48;") && !line.contains("\x1b[7m"));
                        assert!(!line.contains("38;5;"), "only theme (ANSI) colors");
                    }
                    if width >= 17 && height >= 6 {
                        assert!(lines[3].contains("\x1b[0;1;39m"), "selected row is bold");
                        assert!(lines[3].contains("\x1b[1m界"));
                        assert!(visible(&lines[1]).starts_with("│>"));
                        let (top, bottom) = (visible(&lines[0]), visible(lines.last().unwrap()));
                        assert!(top.starts_with('╭') && top.ends_with('╮'), "{top}");
                        assert!(bottom.starts_with('╰') && bottom.ends_with('╯'), "{bottom}");
                        assert_eq!(
                            lines.iter().any(|line| visible(line).contains("Last run")),
                            width >= 80 && height >= 9
                        );
                        assert!(visible(lines.last().unwrap()).contains("Esc"));
                    }
                }
            }
        }
        state.scope = Scope::Global;
        let (lines, _) = render_themed(&state, 20, 6, PALETTE);
        assert!(visible(&lines[2]).contains("[F3]"));
    }
    #[test]
    fn match_emphasis_ignores_incomplete_stale_and_synthetic_text() {
        let palette = PALETTE;
        let matched = command_cell("git status", "gs", 20, true, palette);
        assert!(matched.contains("\x1b[1mg") && matched.contains("\x1b[1ms"));
        assert_eq!(visible(&matched), "> git status        ");
        for (text, query, width) in [("git status", "gz", 20), ("abc..def", ".", 7)] {
            assert!(!command_cell(text, query, width, false, palette).contains("\x1b[1m"));
        }
        let mut state = State::new("git".into());
        state.rows = vec![b"git status".to_vec()];
        state.stale = true;
        let (lines, _) = render_themed(&state, 100, 12, palette);
        assert!(!lines[3].contains("\x1b[1m"));
    }
    #[test]
    fn empty_loading_error_and_exit_status_have_textual_cues() {
        let palette = PALETTE;
        let mut state = State::new(String::new());
        state.finish_loading();
        state.stale = false;
        state.has_next = false;
        state.status = state.count();
        let text = |state: &State| {
            render_themed(state, 100, 12, palette)
                .0
                .iter()
                .map(|line| visible(line))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // An empty narrow scope names itself and the key that widens it.
        assert!(text(&state).contains("No history in this directory yet — F3 shows all"));
        state.scope = Scope::Session;
        assert!(text(&state).contains("No history in this session yet — F3 shows all"));
        state.query = "missing".into();
        assert!(text(&state).contains("No matches — edit query, or F3 searches all"));
        state.query.clear();
        state.scope = Scope::Global;
        assert!(text(&state).contains("No history yet"));
        state.query = "missing".into();
        assert!(text(&state).contains("No matches — edit query"));
        assert!(!text(&state).contains("F3 searches all"));
        state.slow = true;
        assert!(text(&state).contains("Searching..."));
        state.slow = false;
        // A status message is not clipped to a count's width.
        state.status = "History connection closed. Esc cancels.".into();
        assert!(text(&state).contains("History connection closed. Esc cancels."));
        state.status = "unavailable\x1b[2J".into();
        let rendered = render_themed(&state, 100, 12, palette).0.join("\n");
        assert!(rendered.contains("Could not load history"));
        assert!(!rendered.contains("\x1b[2J"));
        state.rows = vec![b"echo example".to_vec()];
        state.status = state.count();
        state.preview = Some(Preview {
            timestamp: "today".into(),
            status: "0".into(),
            duration: "1".into(),
            host: "fixture".into(),
            directory: "/project".into(),
        });
        for (status, label) in [("0", "OK 0"), ("1", "ERR 1"), ("running", "RUNNING")] {
            state.preview.as_mut().unwrap().status = status.into();
            assert!(text(&state).contains(label));
        }
        assert!(text(&state).contains("echo example"));
        assert!(text(&state).contains("RUNNING  1s"));
        state.preview.as_mut().unwrap().duration = "3700".into();
        assert!(text(&state).contains("RUNNING  1h 1m"));
    }
    #[test]
    fn durations_read_in_the_largest_two_units() {
        for (seconds, shown) in [
            ("0", "0s"),
            ("59", "59s"),
            ("60", "1m 0s"),
            ("185", "3m 5s"),
            ("3700", "1h 1m"),
            ("?", "?"),
        ] {
            assert_eq!(duration(seconds), shown);
        }
    }
    #[test]
    fn a_cut_preview_ends_in_an_ellipsis() {
        assert_eq!(wrapped(b"one\ntwo\nthree\nfour", 10, 2), ["one", "two.."]);
        assert_eq!(wrapped(b"one\ntwo", 10, 2), ["one", "two"]);
        assert_eq!(wrapped(b"abcdefghij", 4, 2), ["abcd", "ef.."]);
        assert_eq!(wrapped(b"abcdefgh", 4, 2), ["abcd", "efgh"]);
        for width in 1..6 {
            assert!(wrapped("界界界 long\nmore".as_bytes(), width, 1)
                .iter()
                .all(|line| UnicodeWidthStr::width(line.as_str()) <= width));
        }
    }
    #[test]
    fn picker_rows_fit_narrow_and_short_terminals() {
        let mut state = State::new("界🙂 long query".into());
        state.rows = vec!["界🙂 a long command".as_bytes().to_vec()];
        for width in [1, 2, 3, 20, 40, 80, 120] {
            for height in [1, 2, 3, 6, 12, 24] {
                let (lines, cursor) = render_lines(&state, width, height);
                assert!(lines.len() <= height);
                assert!((1..=width).contains(&cursor));
                for line in lines {
                    assert!(
                        UnicodeWidthStr::width(visible(&line).as_str()) <= width,
                        "overflow at {width}x{height}: {line:?}"
                    );
                }
            }
        }
    }
    #[test]
    fn full_height_frame_never_erases_its_last_row() {
        let mut screen = Screen::default();
        let output = screen.paint(vec!["first".into(), "last".into()], 1, (20, 2));
        // CUP beyond the viewport clamps to the last row, so ED here would
        // erase the row just painted (and corrupt small/resized pickers).
        assert!(!output.contains("\x1b[3;1H\x1b[J"));
    }
    #[test]
    fn bordered_picker_preserves_preview_and_full_row_selection() {
        let mut state = State::new("git".into());
        state.rows = vec![b"git status".to_vec()];
        state.preview = Some(Preview {
            timestamp: "2026-11-08 12:00".into(),
            status: "0".into(),
            duration: "1".into(),
            host: "fixture".into(),
            directory: "/project".into(),
        });
        let (lines, cursor) = render_lines(&state, 100, 24);
        assert_eq!(lines.len(), 24);
        assert_eq!(
            cursor, 7,
            "query starts after the side rule and the pointer"
        );
        let text = lines
            .iter()
            .map(|line| visible(line))
            .collect::<Vec<_>>()
            .join("\n");
        for label in [
            "╭ History ─",
            "╰ Enter insert | Esc cancel ─",
            "> git status",
            "Last run",
            "Time:",
            "Directory: /project",
            "Command:",
        ] {
            assert!(text.contains(label), "missing {label}: {text}");
        }
        assert!(
            lines[3].contains("\x1b[0;1;39m"),
            "selected row is bold, not painted"
        );
        assert!(wrapped(b"command", 0, 3).is_empty());
        assert!(wrapped(b"command", 3, 0).is_empty());
        assert!(wrapped("界界".as_bytes(), 1, 4)
            .iter()
            .all(|line| UnicodeWidthStr::width(line.as_str()) <= 1));
    }
    #[test]
    #[ignore = "requires tmux; verifies actual terminal cells in an isolated server"]
    fn picker_frames_render_without_wrap_or_border_damage_in_tmux() {
        use std::process::Command;
        let root =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.tmp/picker-render");
        std::fs::create_dir_all(&root).unwrap();
        let server = format!("flazsh-picker-render-{}", std::process::id());
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = Command::new("tmux")
                    .args(["-L", &self.0, "kill-server"])
                    .output();
            }
        }
        let _cleanup = Cleanup(server.clone());
        let mut state = State::new("界 git".into());
        state.rows = vec!["git status 界🙂".as_bytes().to_vec(), b"git log".to_vec()];
        for (width, height) in [(100, 24), (40, 12), (20, 6)] {
            let file = root.join(format!("{width}x{height}.ansi"));
            // Row 1 stands in for the prompt line the inline frame anchors to.
            std::fs::write(
                &file,
                format!("\x1b[H\x1b7{}", render(&state, width, height)),
            )
            .unwrap();
            let session = format!("view{width}");
            let command = format!(
                "/bin/cat '{}'; /bin/sleep 30",
                file.display().to_string().replace('\'', "'\\''")
            );
            let created = Command::new("tmux")
                .args([
                    "-L",
                    &server,
                    "-f",
                    "/dev/null",
                    "new-session",
                    "-d",
                    "-s",
                    &session,
                    "-x",
                    &width.to_string(),
                    "-y",
                    &(height + 1).to_string(),
                    &command,
                ])
                .output()
                .unwrap();
            assert!(
                created.status.success(),
                "{}",
                String::from_utf8_lossy(&created.stderr)
            );
            let mut captured = String::new();
            for _ in 0..100 {
                let output = Command::new("tmux")
                    .args(["-L", &server, "capture-pane", "-p", "-t", &session])
                    .output()
                    .unwrap();
                captured = String::from_utf8(output.stdout).unwrap();
                if captured.contains("Esc") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            std::fs::write(root.join(format!("{width}x{height}.txt")), &captured).unwrap();
            let rows: Vec<_> = captured.lines().skip(1).collect();
            assert_eq!(rows.len(), height, "{captured}");
            assert!(
                rows[0].starts_with("╭ History ") && rows[0].ends_with('╮'),
                "{captured}"
            );
            assert!(
                rows[height - 1].starts_with('╰') && rows[height - 1].ends_with('╯'),
                "{captured}"
            );
            assert!(rows[3].contains("> git status"), "{captured}");
            assert!(
                rows.iter().all(|row| UnicodeWidthStr::width(*row) < width),
                "{captured}"
            );
        }
    }
    #[test]
    fn repaint_sends_only_changed_rows_without_clearing_the_screen() {
        let mut state = State::new(String::new());
        state.rows = vec![b"git status".to_vec(), b"git log".to_vec(), b"ls".to_vec()];
        let mut screen = Screen::default();
        let (lines, cursor) = render_lines(&state, 80, 24);
        let total = lines.len();
        let first = screen.paint(lines, cursor, (80, 24));
        assert_eq!(lines_of(&first), total);
        assert!(first.starts_with("\x1b[?2026h") && first.ends_with("\x1b[?2026l"));
        assert!(!first.contains("\x1b[2J"));
        state.select(1);
        let (lines, cursor) = render_lines(&state, 80, 24);
        let second = screen.paint(lines, cursor, (80, 24));
        // Only the two rows whose highlight moved and the preview's command line.
        assert_eq!(lines_of(&second), 3, "{second:?}");
        assert!(second.contains("git status") && second.contains("git log"));
        assert!(!second.contains("\x1b[J"));
        let (lines, cursor) = render_lines(&state, 80, 24);
        let third = screen.paint(lines, cursor, (80, 24));
        assert_eq!(lines_of(&third), 0, "{third:?}");
        // A resize repaints everything and blanks the rows the frame gave up.
        let (lines, cursor) = render_lines(&state, 60, 20);
        let resized = screen.paint(lines.clone(), cursor, (60, 20));
        assert_eq!(lines_of(&resized), 24);
        // Inline frames move relative to the prompt-line anchor, never to
        // absolute screen rows, so they cannot overwrite the prompt.
        for frame in [&first, &second, &resized] {
            assert!(
                !frame.contains(";1H") && !frame.contains("\x1b[H"),
                "{frame:?}"
            );
        }
        assert!(
            resized.contains("\x1b8\x1b[2B\r"),
            "query row is the cursor row"
        );
    }
    #[test]
    fn arrows_decode_in_both_cursor_key_modes_and_wheel_moves_selection() {
        let mut decoder = Decoder::default();
        // zle runs with the keypad in application mode: arrows come as SS3.
        assert_eq!(decoder.feed(b"\x1bOA\x1bOB"), vec![Key::Up, Key::Down]);
        assert_eq!(decoder.feed(b"\x1b[A\x1b[B"), vec![Key::Up, Key::Down]);
        assert!(decoder.feed(b"\x1bO").is_empty(), "split SS3 waits");
        assert_eq!(decoder.feed(b"B"), vec![Key::Down]);
        // SGR mouse: wheel up/down move; clicks and releases are swallowed.
        assert_eq!(
            decoder.feed(b"\x1b[<64;10;5M\x1b[<65;10;5M\x1b[<0;3;4M\x1b[<0;3;4m"),
            vec![Key::Up, Key::Down]
        );
        assert!(decoder.feed(b"\x1b[<65;1").is_empty(), "split report waits");
        assert_eq!(decoder.feed(b"0;2M"), vec![Key::Down]);
        assert_eq!(decoder.feed(b"x"), vec![Key::Text("x".into())]);
    }
    #[test]
    fn list_window_scrolls_only_at_its_edges_and_prefetches_ahead() {
        let mut state = State::new(String::new());
        state.finish_loading();
        state.rows = (0..40)
            .map(|row| format!("command {row}").into_bytes())
            .collect();
        state.has_next = true;
        let rows = 5;
        for index in 0..12 {
            state.select(index);
            state.follow(rows);
        }
        assert_eq!(
            state.offset, 7,
            "selection rides the bottom edge going down"
        );
        state.select(10);
        state.follow(rows);
        assert_eq!(
            state.offset, 7,
            "moving up inside the window does not scroll"
        );
        state.select(6);
        state.follow(rows);
        assert_eq!(state.offset, 6, "top edge scrolls by one");
        assert!(!state.wants_more(rows), "40 rows cover 6 + 2 windows");
        state.select(31);
        assert!(state.wants_more(rows), "within two windows of the end");
        state.begin_loading();
        assert!(!state.wants_more(rows), "one page request at a time");
        state.finish_loading();
        state.has_next = false;
        assert!(!state.wants_more(rows));
        let (lines, _) = render_lines(&state, 80, rows + CHROME_ROWS);
        let text: String = lines.iter().map(|line| visible(line)).collect();
        assert!(text.contains("command 6") && !text.contains("command 5 "));
    }
    #[test]
    fn inline_height_is_forty_percent_with_a_floor_below_the_prompt() {
        assert_eq!(picker_height(50), 20);
        assert_eq!(picker_height(24), 9, "forty percent, with compact chrome");
        assert_eq!(picker_height(10), 6, "minimum usable frame");
        assert_eq!(picker_height(6), 5, "never covers the prompt line");
        assert_eq!(picker_height(1), 1);
        assert_eq!(list_rows(picker_height(50)), 16);
    }
    #[test]
    fn typing_dispatches_at_once_keeps_stale_rows_but_blocks_selection() {
        let mut state = State::new(String::new());
        state.rows = vec![b"git status".to_vec()];
        state.finish_loading();
        state.query_due = None;
        state.edit(Key::Text("g".into()));
        assert!(
            state.query_due.is_some_and(|due| due <= Instant::now()),
            "no debounce"
        );
        assert!(state.stale);
        assert_eq!(state.rows.len(), 1, "rows stay visible: no blank flash");
        assert!(
            !render(&state, 80, 24).contains("Searching"),
            "fast searches never flash a status"
        );
        state.slow = true;
        assert!(render(&state, 80, 24).contains("Searching"));
    }
    #[test]
    fn revisited_rows_reuse_cached_preview() {
        let mut state = State::new(String::new());
        state.rows = vec![b"a".to_vec(), b"b".to_vec()];
        state.select(0);
        assert!(state.preview_due.is_some());
        state.previews.insert(
            b"b".to_vec(),
            Some(Preview {
                timestamp: "t".into(),
                status: "0".into(),
                duration: "1".into(),
                host: "h".into(),
                directory: "/d".into(),
            }),
        );
        state.select(1);
        assert!(state.preview.is_some() && state.preview_due.is_none());
    }
    #[test]
    fn lone_escape_cancels_after_its_short_deadline() {
        let mut decoder = Decoder::default();
        assert!(decoder.feed(b"\x1b").is_empty());
        let deadline = decoder.deadline().unwrap();
        assert!(deadline - Instant::now() <= ESCAPE_WAIT);
        assert_eq!(decoder.timeout(), None);
        decoder.escape_at = Some(Instant::now() - ESCAPE_WAIT);
        assert_eq!(decoder.timeout(), Some(Key::Cancel));
    }
    #[test]
    fn stable_search_token_survives_exhausted_page() {
        let mut fields = prefix();
        fields.extend([
            b"9".to_vec(),
            b"0".to_vec(),
            b"1".to_vec(),
            b"77".to_vec(),
            b"exact\ncommand\n".to_vec(),
        ]);
        let page = parse_page(Frame {
            reqid: 1,
            op: "SEARCH_RESULT".into(),
            fields,
        })
        .unwrap();
        assert_eq!(page.token, 77);
        assert!(!page.has_next);
        assert_eq!(page.commands[0], b"exact\ncommand\n");
    }
    /// A failure bound, not a delay: both waits end as soon as the bytes arrive. Short bounds
    /// made the test flaky on a loaded host.
    const PTY_PATIENCE: Duration = Duration::from_secs(15);
    #[tokio::test]
    async fn real_pty_raw_input_and_drop_restore_terminal() {
        let mut master = -1;
        // SAFETY: out-pointers are valid locals; the null termios/winsize args are allowed by openpty; the fds it returns are owned below.
        let mut slave = -1;
        assert_eq!(
            // SAFETY: out-pointers are valid locals; the null termios/winsize args are allowed by openpty; the fds it returns are owned below.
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
        // SAFETY: the fd was just returned by `openpty` and is owned by nothing else, so `File` may take ownership.
        let master = unsafe { File::from_raw_fd(master) };
        // SAFETY: `slave` is open from `openpty`; `dup` yields a fresh fd that this `File` owns.
        let probe = unsafe { File::from_raw_fd(libc::dup(slave)) };
        // SAFETY: zeroed `termios` is valid plain C data (integers); the libc call only overwrites it.
        let mut before: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `probe` is an open tty fd and `before` is a valid out-param.
        assert_eq!(
            // SAFETY: `probe` is an open tty fd and `before` is a valid out-param.
            unsafe { libc::tcgetattr(probe.as_raw_fd(), &mut before) },
            0
        );
        // SAFETY: the fd was just returned by `openpty` and is owned by nothing else, so `File` may take ownership.
        let mut terminal = Terminal::from_file(unsafe { File::from_raw_fd(slave) }).unwrap();
        terminal.reserve(3).unwrap();
        // SAFETY: zeroed `termios` is valid plain C data (integers); the libc call only overwrites it.
        let mut raw: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `probe` is an open tty fd and `raw` is a valid out-param.
        assert_eq!(unsafe { libc::tcgetattr(probe.as_raw_fd(), &mut raw) }, 0);
        assert_eq!(raw.c_lflag & (libc::ICANON | libc::ECHO | libc::ISIG), 0);
        // SAFETY: `master` is open and the pointer/length describe a one-byte static literal.
        assert_eq!(
            // SAFETY: `master` is open and the pointer/length describe a one-byte static literal.
            unsafe { libc::write(master.as_raw_fd(), b"\x03".as_ptr().cast(), 1) },
            1
        );
        let input = tokio::time::timeout(PTY_PATIENCE, terminal.read())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Decoder::default().feed(&input), vec![Key::Cancel]);
        drop(terminal);
        // SAFETY: zeroed `termios` is valid plain C data (integers); the libc call only overwrites it.
        let mut after: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `probe` is an open tty fd and `after` is a valid out-param.
        assert_eq!(unsafe { libc::tcgetattr(probe.as_raw_fd(), &mut after) }, 0);
        assert_eq!(
            (
                after.c_iflag,
                after.c_oflag,
                after.c_cflag,
                after.c_lflag,
                after.c_cc
            ),
            (
                before.c_iflag,
                before.c_oflag,
                before.c_cflag,
                before.c_lflag,
                before.c_cc
            )
        );
        // The pty may deliver the slave's output in more than one read on some
        // kernels; accumulate until the drop sequence is present.
        // SAFETY: `master` is open; F_SETFL takes an int and no pointer.
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        let drop_sequence = b"\x1b8\x1b[1B\r\x1b[J\x1b8";
        let mut output = Vec::new();
        let deadline = Instant::now() + PTY_PATIENCE;
        loop {
            let mut buffer = [0u8; 256];
            // SAFETY: `buffer` is a live writable array of the length passed; `master` is open.
            let length =
                unsafe { libc::read(master.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
            if length > 0 {
                output.extend_from_slice(&buffer[..length as usize]);
            } else if length < 0 {
                let error = std::io::Error::last_os_error();
                assert!(
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ),
                    "reading the pty master: {error}"
                );
            } else {
                break;
            }
            let done = output
                .windows(drop_sequence.len())
                .any(|window| window == drop_sequence);
            if done || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let output = output.as_slice();
        let contains = |needle: &[u8]| output.windows(needle.len()).any(|window| window == needle);
        // Inline: no alternate screen; rows reserved under an anchored prompt
        // line, erased on exit, cursor returned, mouse reporting switched off.
        assert!(!contains(b"\x1b[?1049"));
        assert!(contains(b"\n\n\n\x1b[3A\x1b7"));
        assert!(contains(drop_sequence));
        assert!(contains(START) && contains(END));
    }
}

#[cfg(test)]
mod zle_pty_tests {
    use super::*;
    use flazsh::framing::{encode, Parser};
    use std::{
        io::{Read, Write},
        os::{fd::FromRawFd, unix::process::CommandExt},
        process::{Child, Command, Stdio},
        sync::{Arc, Mutex},
    };
    struct Shell {
        child: Child,
        master: File,
    }
    impl Drop for Shell {
        fn drop(&mut self) {
            // Closing the master first releases the controlling terminal before
            // macOS waits for the session leader's terminal teardown.
            if let Ok(placeholder) = File::open("/dev/null") {
                drop(std::mem::replace(&mut self.master, placeholder));
            }
            let _ = self.child.kill();
            for _ in 0..100 {
                if self.child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    fn quote(text: &str) -> String {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
    fn wait_for(shell: &mut Shell, output: &mut Vec<u8>, needle: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if output.windows(needle.len()).any(|window| window == needle)
                || (!needle.contains(&27)
                    && super::tests::visible(&String::from_utf8_lossy(output))
                        .contains(String::from_utf8_lossy(needle).as_ref()))
            {
                return;
            }
            let mut poll = libc::pollfd {
                fd: shell.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `poll` is one valid initialized pollfd and the count passed is 1.
            if unsafe { libc::poll(&mut poll, 1, 20) } > 0 {
                let mut bytes = [0u8; 8192];
                match shell.master.read(&mut bytes) {
                    Ok(length) if length > 0 => output.extend_from_slice(&bytes[..length]),
                    Ok(_) => break,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => panic!("PTY read: {error}"),
                }
            }
        }
        panic!(
            "missing {:?}; PTY tail {:?}",
            String::from_utf8_lossy(needle),
            String::from_utf8_lossy(&output[output.len().saturating_sub(1500)..])
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires cargo build -p flazsh-ctl; runs an isolated interactive zsh and mock daemon"]
    async fn native_picker_zle_preserves_multiline_and_cancel_buffer() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        let binary = root.join("target/debug/flazsh-ctl");
        assert!(binary.is_file(), "build flazsh-ctl first");
        let directory = root
            .join(".tmp")
            .join(format!("picker-zle-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let socket = directory.join("mock.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let selected = b"_picker_forbidden\nsecond line\n\n".to_vec();
        let requests = Arc::new(Mutex::new(Vec::<Frame>::new()));
        let recorded = Arc::clone(&requests);
        let chosen = selected.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let recorded = Arc::clone(&recorded);
                let chosen = chosen.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut parser = Parser::new(256 * 1024);
                    let mut bytes = [0u8; 8192];
                    while let Ok(length) = stream.read(&mut bytes).await {
                        if length == 0 {
                            break;
                        }
                        let mut frames = Vec::new();
                        parser
                            .feed(&bytes[..length], |frame| frames.push(frame.clone()))
                            .unwrap();
                        for frame in frames {
                            recorded.lock().unwrap().push(frame.clone());
                            let mut fields = frame.fields[..4].to_vec();
                            let operation = match frame.op.as_str() {
                                "HELLO" => {
                                    fields.extend([
                                        b"fixture".to_vec(),
                                        b"history".to_vec(),
                                        b"1".to_vec(),
                                    ]);
                                    "HELLO_ACK"
                                }
                                "SEARCH_SCOPE" => {
                                    fields.extend([b"100".to_vec(), b"1".to_vec()]);
                                    "SCOPE_READY"
                                }
                                "SEARCH" => {
                                    fields.extend([
                                        b"1".to_vec(),
                                        b"0".to_vec(),
                                        b"1".to_vec(),
                                        b"55".to_vec(),
                                        chosen.clone(),
                                    ]);
                                    "SEARCH_RESULT"
                                }
                                "OCCURRENCES" => {
                                    fields.push(b"0".to_vec());
                                    "DETAIL_RESULT"
                                }
                                "CANCEL" => "OK",
                                _ => {
                                    fields.push(b"unsupported test operation".to_vec());
                                    "ERROR"
                                }
                            };
                            let references: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
                            let mut response = Vec::new();
                            encode(&mut response, frame.reqid, operation, &references);
                            if stream.write_all(&response).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        let mut master = -1;
        let mut slave = -1;
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: out-pointers are valid locals; the null termios/winsize args are allowed by openpty; the fds it returns are owned below.
        assert_eq!(
            // SAFETY: out-pointers are valid locals; the null termios/winsize args are allowed by openpty; the fds it returns are owned below.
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
        // SAFETY: the fd was just returned by `openpty` and is owned by nothing else, so `File` may take ownership.
        let slave = unsafe { File::from_raw_fd(slave) };
        let mut command = Command::new("/bin/zsh");
        command
            .args(["-d", "-f", "-i"])
            .current_dir(&root)
            .env("TERM", "xterm-256color")
            .env("ZDOTDIR", &directory)
            .env_remove("FLAZSH_SOCKET")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        // SAFETY: the closure calls only async-signal-safe functions (setsid, ioctl) and allocates nothing.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        let mut shell = Shell {
            child,
            // SAFETY: the fd was just returned by `openpty` and is owned by nothing else, so `File` may take ownership.
            master: unsafe { File::from_raw_fd(master) },
        };
        let setup=format!("PROMPT='PICKER_TEST> '; RPROMPT=; FLAZSH_CTL={}; FLAZSH_PREVIEW_SOCKET={}; _FLAZSH_SESSION=fixture-session; source {}; source {}; _picker_forbidden() {{ print -r -- PICKER_EXECUTED; }}; _picker_probe() {{ print -r -- \"BUFFER<${{(qqqq)BUFFER}}>\"; BUFFER=''; zle redisplay; }}; zle -N _picker_probe; bindkey -e; bindkey -M emacs '^T' _picker_probe; print -r -- SETUP_DONE\r",quote(binary.to_str().unwrap()),quote(socket.to_str().unwrap()),quote(root.join("flazsh-module/suggestions.zsh").to_str().unwrap()),quote(root.join("flazsh-module/history.zsh").to_str().unwrap()));
        shell.master.write_all(setup.as_bytes()).unwrap();
        let mut output = Vec::new();
        wait_for(&mut shell, &mut output, b"\r\nSETUP_DONE\r\n");
        wait_for(&mut shell, &mut output, b"PICKER_TEST> \x1b[K\x1b[?2004h");
        output.clear();
        shell.master.write_all(b"seed selected\x12").unwrap();
        wait_for(&mut shell, &mut output, b"1 match");
        output.clear();
        shell.master.write_all(b"\x1bOP").unwrap();
        wait_for(&mut shell, &mut output, b"[F1 Session]");
        // Identical rows are not repainted, so there is no second "1 match"
        // to wait for; Enter before the new page lands is ignored by design.
        std::thread::sleep(Duration::from_millis(150));
        output.clear();
        shell.master.write_all(b"\r").unwrap();
        wait_for(&mut shell, &mut output, b"\x1b[?1000l");
        shell.master.write_all(&[20]).unwrap();
        wait_for(
            &mut shell,
            &mut output,
            b"BUFFER<$'_picker_forbidden\\nsecond line\\n\\n'>",
        );
        assert!(!output
            .windows(b"PICKER_EXECUTED".len())
            .any(|part| part == b"PICKER_EXECUTED"));
        output.clear();
        shell.master.write_all(b"keep this buffer\x12").unwrap();
        wait_for(&mut shell, &mut output, b"1 match");
        output.clear();
        shell.master.write_all(&[27]).unwrap();
        wait_for(&mut shell, &mut output, b"\x1b[?1000l");
        shell.master.write_all(&[20]).unwrap();
        wait_for(&mut shell, &mut output, b"BUFFER<$'keep this buffer'>");
        shell.master.write_all(b"exit\r").unwrap();
        let frames = requests.lock().unwrap();
        assert!(frames.iter().any(|frame| frame.op == "SEARCH_SCOPE"
            && frame.field_str(4) == Some("session")
            && frame.field_str(5) == Some("fixture-session")));
        assert!(frames.iter().any(|frame| frame.op == "SEARCH"
            && frame
                .fields
                .get(4)
                .is_some_and(|query| query == b"seed selected")));
        assert!(frames.iter().filter(|frame| frame.op == "CANCEL").count() >= 2);
        drop(frames);
        server.abort();
        let _ = std::fs::remove_file(socket);
    }

    /// Real zle + real picker binary + a mock daemon that filters a fixed corpus by
    /// prefix like the real one. Asserts behavior (open, incremental filter, paste,
    /// arrows, Enter edits without executing, Esc restores BUFFER) and generous
    /// latency budgets: the local path is single-digit ms, the budgets only catch a
    /// regression back to debounce-era or full-redraw behavior.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires cargo build -p flazsh-ctl; runs an isolated interactive zsh and mock daemon"]
    async fn native_picker_pty_open_filter_select_cancel_within_latency_budget() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        let binary = root.join("target/debug/flazsh-ctl");
        assert!(binary.is_file(), "build flazsh-ctl first");
        let directory = root
            .join(".tmp")
            .join(format!("picker-budget-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let socket = directory.join("mock.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let corpus: Vec<&'static [u8]> = vec![
            b"ls -la",
            b"git status",
            b"git log --oneline",
            b"git diff",
            b"cargo build",
            b"echo pasted text",
        ];
        let requests = Arc::new(Mutex::new(Vec::<Frame>::new()));
        let recorded = Arc::clone(&requests);
        let token = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let recorded = Arc::clone(&recorded);
                let corpus = corpus.clone();
                let token = Arc::clone(&token);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut parser = Parser::new(256 * 1024);
                    let mut bytes = [0u8; 8192];
                    while let Ok(length) = stream.read(&mut bytes).await {
                        if length == 0 {
                            break;
                        }
                        let mut frames = Vec::new();
                        parser
                            .feed(&bytes[..length], |frame| frames.push(frame.clone()))
                            .unwrap();
                        for frame in frames {
                            recorded.lock().unwrap().push(frame.clone());
                            let mut fields = frame.fields[..4].to_vec();
                            let operation = match frame.op.as_str() {
                                "HELLO" => {
                                    fields.extend([
                                        b"fixture".to_vec(),
                                        b"history".to_vec(),
                                        b"1".to_vec(),
                                    ]);
                                    "HELLO_ACK"
                                }
                                "SEARCH_SCOPE" => {
                                    fields.extend([b"100".to_vec(), b"1".to_vec()]);
                                    "SCOPE_READY"
                                }
                                "SEARCH" => {
                                    let query = frame.fields[4].clone();
                                    let rows: Vec<_> = corpus
                                        .iter()
                                        .filter(|row| row.starts_with(&query))
                                        .collect();
                                    fields.extend([
                                        b"1".to_vec(),
                                        b"0".to_vec(),
                                        rows.len().to_string().into_bytes(),
                                        token
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                            .to_string()
                                            .into_bytes(),
                                    ]);
                                    fields.extend(rows.into_iter().map(|row| row.to_vec()));
                                    "SEARCH_RESULT"
                                }
                                "OCCURRENCES" => {
                                    fields.push(b"0".to_vec());
                                    "DETAIL_RESULT"
                                }
                                "CANCEL" => "OK",
                                _ => {
                                    fields.push(b"unsupported test operation".to_vec());
                                    "ERROR"
                                }
                            };
                            let references: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
                            let mut response = Vec::new();
                            encode(&mut response, frame.reqid, operation, &references);
                            if stream.write_all(&response).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        let mut master = -1;
        let mut slave = -1;
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: out-pointers are valid locals; the null termios/winsize args are allowed by openpty; the fds it returns are owned below.
        assert_eq!(
            // SAFETY: out-pointers are valid locals; the null termios/winsize args are allowed by openpty; the fds it returns are owned below.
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
        // SAFETY: the fd was just returned by `openpty` and is owned by nothing else, so `File` may take ownership.
        let slave = unsafe { File::from_raw_fd(slave) };
        let mut command = Command::new("/bin/zsh");
        command
            .args(["-d", "-f", "-i"])
            .current_dir(&root)
            .env("TERM", "xterm-256color")
            .env("ZDOTDIR", &directory)
            .env_remove("FLAZSH_SOCKET")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        // SAFETY: the closure calls only async-signal-safe functions (setsid, ioctl) and allocates nothing.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        let mut shell = Shell {
            child,
            // SAFETY: the fd was just returned by `openpty` and is owned by nothing else, so `File` may take ownership.
            master: unsafe { File::from_raw_fd(master) },
        };
        let setup=format!("PROMPT='PICKER_TEST> '; RPROMPT=; FLAZSH_CTL={}; FLAZSH_PREVIEW_SOCKET={}; _FLAZSH_SESSION=fixture-session; source {}; source {}; _picker_forbidden() {{ print -r -- PICKER_EXECUTED; }}; _picker_probe() {{ print -r -- \"BUFFER<${{(qqqq)BUFFER}}>\"; BUFFER=''; zle redisplay; }}; zle -N _picker_probe; bindkey -e; bindkey -M emacs '^T' _picker_probe; print -r -- SETUP_DONE\r",quote(binary.to_str().unwrap()),quote(socket.to_str().unwrap()),quote(root.join("flazsh-module/suggestions.zsh").to_str().unwrap()),quote(root.join("flazsh-module/history.zsh").to_str().unwrap()));
        shell.master.write_all(setup.as_bytes()).unwrap();
        let mut output = Vec::new();
        wait_for(&mut shell, &mut output, b"\r\nSETUP_DONE\r\n");
        wait_for(&mut shell, &mut output, b"PICKER_TEST> \x1b[K\x1b[?2004h");
        let budget = Duration::from_millis(1500);
        let timed = |shell: &mut Shell, output: &mut Vec<u8>, keys: &[u8], needle: &[u8]| {
            output.clear();
            shell.master.write_all(keys).unwrap();
            let start = Instant::now();
            wait_for(shell, output, needle);
            let elapsed = start.elapsed();
            assert!(
                elapsed < budget,
                "{:?} took {elapsed:?}",
                String::from_utf8_lossy(keys)
            );
            elapsed
        };
        // Open on an empty line, then type a filter one key at a time.
        timed(&mut shell, &mut output, b"\x12", b"F1 Session");
        timed(&mut shell, &mut output, b"g", b"git diff");
        assert!(
            !output
                .windows(b"cargo build".len())
                .any(|part| part == b"cargo build"),
            "filtered-out rows must not be redrawn"
        );
        // Narrowing to identical matches must not redraw the frame. A pending
        // preview may change the right half of a row containing a list entry.
        timed(&mut shell, &mut output, b"it", b"> git");
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !output
                .windows(b"History".len())
                .any(|part| part == b"History"),
            "query edit repainted the entire frame"
        );
        // Select the second match: Enter edits BUFFER and never executes.
        shell.master.write_all(b"\x1b[B").unwrap();
        std::thread::sleep(Duration::from_millis(60));
        timed(&mut shell, &mut output, b"\r", b"\x1b[?1000l");
        shell.master.write_all(&[20]).unwrap();
        wait_for(&mut shell, &mut output, b"BUFFER<$'git log --oneline'>");
        assert!(!output
            .windows(b"PICKER_EXECUTED".len())
            .any(|part| part == b"PICKER_EXECUTED"));
        // Bracketed paste lands in the query literally.
        timed(&mut shell, &mut output, b"\x12", b"F1 Session");
        timed(
            &mut shell,
            &mut output,
            b"\x1b[200~echo pasted\x1b[201~",
            b"echo pasted text",
        );
        // Scope key switches scope; Esc restores the original BUFFER untouched.
        timed(&mut shell, &mut output, b"\x1bOR", b"[F3 All]");
        let closed = timed(&mut shell, &mut output, b"\x1b", b"\x1b[?1000l");
        assert!(closed < Duration::from_secs(3), "Esc took {closed:?}");
        shell.master.write_all(b"keep this").unwrap();
        timed(&mut shell, &mut output, b"\x12", b"F1 Session");
        timed(&mut shell, &mut output, b"\x1b", b"\x1b[?1000l");
        shell.master.write_all(&[20]).unwrap();
        wait_for(&mut shell, &mut output, b"BUFFER<$'keep this'>");
        // One input batch forces navigation and Enter to arrive before the
        // new query reply. Apply them to fresh results without losing keys.
        timed(&mut shell, &mut output, b"\x12", b"F1 Session");
        timed(&mut shell, &mut output, b"git\x1b[B\r", b"\x1b[?1000l");
        shell.master.write_all(&[20]).unwrap();
        wait_for(&mut shell, &mut output, b"BUFFER<$'git log --oneline'>");
        shell.master.write_all(b"exit\r").unwrap();
        let frames = requests.lock().unwrap();
        let searches: Vec<_> = frames.iter().filter(|frame| frame.op == "SEARCH").collect();
        assert!(searches.iter().any(|frame| frame.fields[4] == b"git"));
        assert!(searches
            .iter()
            .any(|frame| frame.fields[4] == b"echo pasted"));
        assert!(frames
            .iter()
            .any(|frame| frame.op == "SEARCH_SCOPE" && frame.field_str(4) == Some("directory")));
        // Every superseded or abandoned search is cancelled, never leaked.
        let cancels = frames.iter().filter(|frame| frame.op == "CANCEL").count();
        assert!(
            cancels + 1 >= searches.len(),
            "{cancels} cancels for {} searches",
            searches.len()
        );
        drop(frames);
        server.abort();
        let _ = std::fs::remove_dir_all(directory);
    }
}
