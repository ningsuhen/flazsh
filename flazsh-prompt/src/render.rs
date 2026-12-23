use crate::types::{GitInfo, LoadLevel, Request};
use crate::DirectoryFacts;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

// Powerline separator characters
const SEP_LEFT: &str = "\u{E0B0}"; //
const SEP_RIGHT: &str = "\u{E0B2}"; //
const BRANCH_ICON: &str = "\u{F126}"; //

// Zsh prompt escape helpers
// %{ ... %} tells zsh not to count these chars for width calculation
fn zfg(color: u8) -> String {
    format!("%{{%F{{{color}}}%}}")
}

fn zbg(color: u8) -> String {
    format!("%{{%K{{{color}}}%}}")
}

fn zreset() -> &'static str {
    "%{%f%k%}"
}

/// Build left prompt segments, returns (rendered_string, last_bg_color)
struct LeftBuilder {
    buf: String,
    prev_bg: Option<u8>,
}

impl LeftBuilder {
    fn new() -> Self {
        Self {
            buf: String::with_capacity(512),
            prev_bg: None,
        }
    }

    fn segment(&mut self, bg: u8, fg: u8, content: &str) {
        if let Some(prev) = self.prev_bg {
            // Separator between segments: prev_bg fg color, new bg, separator char
            self.buf.push_str(&zbg(bg));
            self.buf.push_str(&zfg(prev));
            self.buf.push_str(SEP_LEFT);
        } else {
            // First segment: blurred start ░▒▓
            self.buf.push_str(&zfg(bg));
            self.buf.push_str("░▒▓");
        }
        self.buf.push_str(&zbg(bg));
        self.buf.push_str(&zfg(fg));
        self.buf.push(' ');
        self.buf.push_str(&escape_text(content));
        self.buf.push(' ');
        self.prev_bg = Some(bg);
    }

    fn finish(mut self) -> String {
        if let Some(bg) = self.prev_bg {
            self.buf.push_str(zreset());
            self.buf.push_str(&zfg(bg));
            self.buf.push_str(SEP_LEFT);
            self.buf.push_str(zreset());
        }
        self.buf.push(' ');
        self.buf
    }
}

/// Build right prompt segments
struct RightBuilder {
    buf: String,
    last_bg: Option<u8>,
}

impl RightBuilder {
    fn new() -> Self {
        Self {
            buf: String::with_capacity(256),
            last_bg: None,
        }
    }

    fn segment(&mut self, bg: u8, fg: u8, content: &str) {
        if let Some(prev) = self.last_bg {
            // Between right segments: separator with new bg color on prev bg
            self.buf.push_str(&zbg(prev));
            self.buf.push_str(&zfg(bg));
            self.buf.push_str(SEP_RIGHT);
        } else {
            // First right segment: separator on transparent bg
            self.buf.push_str(&zfg(bg));
            self.buf.push_str(SEP_RIGHT);
        }
        self.buf.push_str(&zbg(bg));
        self.buf.push_str(&zfg(fg));
        self.buf.push(' ');
        self.buf.push_str(content);
        self.buf.push(' ');
        self.last_bg = Some(bg);
    }

    fn finish(mut self) -> String {
        // Blurred end: ▓▒░
        if let Some(bg) = self.last_bg {
            self.buf.push_str(&zfg(bg));
        }
        self.buf.push_str(zreset());
        self.buf.push_str("▓▒░");
        self.buf
    }
}

/// Render complete left + right prompts.
/// Returns (left, right) as zsh prompt strings.
pub fn render(
    req: &Request,
    hostname: &str,
    load_1m: f32,
    load_level: LoadLevel,
    git: Option<&GitInfo>,
    direnv_active: bool,
    facts: DirectoryFacts,
) -> (String, String) {
    let fits = |left: &str| visible_width(left).saturating_add(4) < usize::from(req.term_width);
    let left = render_left(req, hostname, load_1m, load_level, git, facts, Plan::FULL);
    if fits(&left) {
        return (left, render_right(req, direnv_active));
    }
    // Shrink step by step; each step keeps what the one before it kept, less one thing.
    // Once the left has shrunk, the right prompt is only a failure's status, when it fits.
    for plan in Plan::SHRINKING {
        let left = render_left(req, hostname, load_1m, load_level, git, facts, plan);
        if fits(&left) {
            let status = failure_status(req);
            let room =
                visible_width(&left) + visible_width(&status) + 4 < usize::from(req.term_width);
            return (left, if room { status } else { String::new() });
        }
    }
    (compact(req), String::new())
}

/// The right prompt of a shrunk left prompt: `✘ code` after a failure, else nothing.
fn failure_status(req: &Request) -> String {
    if req.exit_code == 0 {
        return String::new();
    }
    let mut b = RightBuilder::new();
    b.segment(1, 3, &format!("\u{2718} {}", req.exit_code)); // ✘ code
    b.finish()
}

/// How the directory reads in the left prompt.
#[derive(Clone, Copy)]
enum Directory {
    /// As it always was: the whole path, or `~/…/parent/last` past 80 columns.
    Full,
    /// Every middle component cut to its first character (two after a dot).
    Short,
    /// The last component only.
    Last,
}

/// What the left prompt keeps. A prompt that does not fit is rebuilt with the next plan.
#[derive(Clone, Copy)]
struct Plan {
    directory: Directory,
    load: bool,
    host: bool,
    /// Longest branch text in columns, with its `…`.
    branch: Option<usize>,
}

impl Plan {
    const FULL: Self = Self {
        directory: Directory::Full,
        load: true,
        host: true,
        branch: None,
    };
    const SHRINKING: [Self; 5] = [
        Self {
            directory: Directory::Short,
            ..Self::FULL
        },
        Self {
            directory: Directory::Short,
            load: false,
            ..Self::FULL
        },
        Self {
            directory: Directory::Short,
            load: false,
            host: false,
            branch: None,
        },
        Self {
            directory: Directory::Short,
            load: false,
            host: false,
            branch: Some(16),
        },
        Self {
            directory: Directory::Last,
            load: false,
            host: false,
            branch: Some(16),
        },
    ];
}

fn render_left(
    req: &Request,
    hostname: &str,
    load_1m: f32,
    load_level: LoadLevel,
    git: Option<&GitInfo>,
    facts: DirectoryFacts,
    plan: Plan,
) -> String {
    let mut b = LeftBuilder::new();

    // 1. Host (light scheme: bg=7 white, fg=3 yellow)
    if plan.host {
        b.segment(7, 3, hostname);
    }

    // 2. Load
    if plan.load {
        let (load_bg, load_fg) = match load_level {
            LoadLevel::Normal => (2, 0),   // green bg, black fg
            LoadLevel::Warning => (3, 0),  // yellow bg, black fg
            LoadLevel::Critical => (1, 0), // red bg, black fg
        };
        b.segment(load_bg, load_fg, &format!("{load_1m:.2}"));
    }

    // 3. OS icon
    b.segment(7, 232, "\u{F179}"); // Apple icon

    // 4. Directory
    let dir = match plan.directory {
        Directory::Full => shorten_path(&req.pwd, 80),
        Directory::Short => short_path(&req.pwd),
        Directory::Last => last_component(&req.pwd),
    };
    b.segment(4, 254, &dir);

    // 5. VCS (git)
    if let Some(g) = git {
        let bg = if g.conflicted > 0 || g.is_dirty() {
            3 // yellow
        } else {
            2 // green
        };
        let vcs_text = format_git(g, plan.branch);
        b.segment(bg, 7, &vcs_text); // p10k light: fg=_p9k_color1=7
    }

    // 6. Virtualenv
    if !req.virtual_env.is_empty() {
        let venv_dir = std::path::Path::new(&req.virtual_env)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("");
        if !venv_dir.is_empty() && std::path::Path::new(&req.pwd).starts_with(venv_dir) {
            // Correct venv for this directory
            b.segment(2, 0, "\u{25C9} venv \u{2714}"); // ◉ venv ✔
        } else {
            // Venv from different project
            b.segment(208, 0, "\u{25C9} venv \u{26A0}"); // ◉ venv ⚠
        }
    } else {
        if facts.has_venv {
            b.segment(208, 0, "\u{25C9} venv \u{26A0}"); // ◉ venv ⚠
        }
    }

    // 7. Dir writable
    if !facts.writable {
        b.segment(1, 3, "\u{F023}"); // lock icon (p10k: bg=red, fg=yellow1)
    }

    b.finish()
}

fn render_right(req: &Request, direnv_active: bool) -> String {
    let mut b = RightBuilder::new();

    // 1. Status (exit code)
    if req.exit_code == 0 {
        b.segment(0, 2, "\u{2714}"); // ✔ green
    } else {
        b.segment(1, 3, &format!("\u{2718} {}", req.exit_code)); // ✘ code
    }

    // 2. Command execution time (if >= 3s)
    if req.duration_secs >= 3.0 {
        b.segment(3, 0, &format_duration(req.duration_secs));
    }

    // 3. Background jobs
    if req.bg_jobs > 0 {
        b.segment(0, 6, &format!("\u{2699} {}", req.bg_jobs)); // ⚙
    }

    // 4. Direnv
    if direnv_active {
        b.segment(0, 3, "\u{25CE}"); // direnv icon ◎
    }

    // 5. Time (12h format with seconds) — use zsh's builtin time expansion
    b.segment(7, 0, "%D{%I:%M:%S %p}");

    b.finish()
}

fn format_git(g: &GitInfo, cap: Option<usize>) -> String {
    let mut s = String::with_capacity(64);
    s.push_str(BRANCH_ICON);
    s.push(' ');

    if let Some(cap) = cap.filter(|cap| UnicodeWidthStr::width(g.branch.as_str()) > *cap) {
        // Cut to `cap` columns, the `…` included.
        let mut width = 0;
        for character in g.branch.chars() {
            let next = character.width().unwrap_or(0);
            if width + next > cap - 1 {
                break;
            }
            s.push(character);
            width += next;
        }
        s.push('\u{2026}');
    // Branch name (truncate at 30 chars)
    } else if UnicodeWidthStr::width(g.branch.as_str()) > 30 {
        let mut width = 0;
        for character in g.branch.chars() {
            let next = character.width().unwrap_or(0);
            if width + next > 27 {
                break;
            }
            s.push(character);
            width += next;
        }
        s.push_str("...");
    } else {
        s.push_str(&g.branch);
    }

    if g.behind > 0 {
        s.push_str(&format!(" \u{21E3}{}", g.behind)); // ⇣
    }
    if g.ahead > 0 {
        s.push_str(&format!(" \u{21E1}{}", g.ahead)); // ⇡
    }
    if g.stashes > 0 {
        s.push_str(&format!(" *{}", g.stashes));
    }
    if g.conflicted > 0 {
        s.push_str(&format!(" ~{}", g.conflicted));
    }
    if g.staged > 0 {
        s.push_str(&format!(" +{}", g.staged));
    }
    if g.unstaged > 0 {
        s.push_str(&format!(" !{}", g.unstaged));
    }
    if g.untracked > 0 {
        s.push_str(&format!(" ?{}", g.untracked));
    }
    // Text presentation keeps both states one cell wide, without emoji padding.
    s.push_str(if g.stale { " ⚠" } else { " ✔" });
    s
}

fn format_duration(secs: f32) -> String {
    let s = secs as u64;
    if s >= 86400 {
        format!("{}d {}h", s / 86400, (s % 86400) / 3600)
    } else if s >= 3600 {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

/// The path as shown: `$HOME` is `~`.
fn display_path(path: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.is_empty()
        && (path == home
            || path
                .strip_prefix(&home)
                .is_some_and(|suffix| suffix.starts_with('/')))
    {
        format!("~{}", &path[home.len()..])
    } else {
        path.to_string()
    }
}

/// p10k style: every middle component cut to its first character (two when it starts
/// with a dot), the first (`~` or the root) and the last kept whole.
fn short_path(path: &str) -> String {
    let display = display_path(path);
    let parts: Vec<&str> = display.split('/').collect();
    if parts.len() <= 2 {
        return display;
    }
    let last = parts.len() - 1;
    let mut short = String::with_capacity(display.len());
    for (at, part) in parts.iter().enumerate() {
        if at > 0 {
            short.push('/');
        }
        if at == 0 || at == last {
            short.push_str(part);
        } else {
            let keep = if part.starts_with('.') { 2 } else { 1 };
            short.extend(part.chars().take(keep));
        }
    }
    short
}

/// The last component only; `~` and `/` stay as they are.
fn last_component(path: &str) -> String {
    let display = display_path(path);
    match display.rsplit('/').next() {
        Some(last) if !last.is_empty() => last.to_owned(),
        _ => display,
    }
}

/// Shorten path: replace $HOME with ~, truncate middle directories
fn shorten_path(path: &str, max_len: usize) -> String {
    let display = display_path(path);

    if UnicodeWidthStr::width(display.as_str()) <= max_len {
        return truncate_end(&display, max_len);
    }

    // Truncate: keep first component + last 2 components
    let parts: Vec<&str> = display.split('/').collect();
    if parts.len() <= 3 {
        return truncate_end(&display, max_len);
    }
    let first = parts[0]; // ~ or empty
    let last_two = &parts[parts.len() - 2..];
    truncate_end(&format!("{first}/\u{2026}/{}", last_two.join("/")), max_len)
}

fn escape_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    // Bound byte size too: zero-width combining characters can defeat width limits.
    for character in text.chars().take(256) {
        if character == '%' {
            escaped.push_str("%%");
        } else if character.is_control()
            || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            escaped.push('?');
        } else {
            escaped.push(character);
        }
    }
    escaped
}

fn truncate_end(text: &str, limit: usize) -> String {
    if UnicodeWidthStr::width(text) <= limit {
        return text.to_owned();
    }
    if limit == 0 {
        return String::new();
    }
    let mut result = Vec::new();
    let mut width = 1;
    for character in text.chars().rev() {
        let next = character.width().unwrap_or(0);
        if width + next > limit {
            break;
        }
        result.push(character);
        width += next;
    }
    format!("…{}", result.into_iter().rev().collect::<String>())
}

fn visible_width(prompt: &str) -> usize {
    let mut chars = prompt.chars().peekable();
    let mut width = 0;
    while let Some(character) = chars.next() {
        if character == '%' && chars.peek() == Some(&'{') {
            chars.next();
            while let Some(inner) = chars.next() {
                if inner == '%' && chars.peek() == Some(&'}') {
                    chars.next();
                    break;
                }
            }
        } else {
            if character == '%' && chars.peek() == Some(&'%') {
                chars.next();
            }
            width += character.width().unwrap_or(0);
        }
    }
    width
}

fn compact(req: &Request) -> String {
    if req.term_width < 16 {
        return format!("%F{{{}}}>%f ", if req.exit_code == 0 { 2 } else { 1 });
    }
    let mut builder = LeftBuilder::new();
    let reserve = if req.exit_code == 0 { 8 } else { 16 };
    builder.segment(
        4,
        254,
        &shorten_path(
            &req.pwd,
            usize::from(req.term_width).saturating_sub(reserve),
        ),
    );
    if req.exit_code != 0 {
        builder.segment(1, 3, &req.exit_code.to_string());
    }
    builder.finish()
}
