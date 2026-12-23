//! zsh-aware highlighting: one pass over the line, spans in Unicode characters.
//!
//! Pure and bounded. It lexes syntax only (it cannot see the shell's aliases, functions or
//! `$PATH`), never runs or expands anything, and gives up with no spans on input it does not
//! trust: invalid UTF-8, over [`MAX_BYTES`], or nesting past [`MAX_DEPTH`].
//! Spans never overlap, so the shell may apply them in any order.

use std::fmt::Write as _;

pub const MAX_BYTES: usize = 4096;
pub const MAX_SPANS: usize = 256;
pub const MAX_DEPTH: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Command,
    Option,
    String,
    Variable,
    Comment,
    Operator,
    Redirect,
    Error,
}

impl Style {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Option => "option",
            Self::String => "string",
            Self::Variable => "variable",
            Self::Comment => "comment",
            Self::Operator => "operator",
            Self::Redirect => "redirect",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    /// Character offsets, `end` exclusive (zsh `region_highlight` units).
    pub start: usize,
    pub end: usize,
    pub style: Style,
}

/// Commands that take another command as their next word.
const PRECOMMANDS: &[&str] = &[
    "sudo",
    "doas",
    "env",
    "command",
    "builtin",
    "exec",
    "noglob",
    "nocorrect",
    "time",
    "nohup",
    "nice",
    "xargs",
    "watch",
    "-",
    "!",
];

struct Lexer<'a> {
    chars: &'a [char],
    at: usize,
    spans: Vec<Span>,
}

/// Spans for `line`, or none when the input is untrusted.
pub fn spans(line: &[u8]) -> Vec<Span> {
    if line.len() > MAX_BYTES {
        return Vec::new();
    }
    let Ok(text) = std::str::from_utf8(line) else {
        return Vec::new();
    };
    let chars: Vec<char> = text.chars().collect();
    let mut lexer = Lexer {
        chars: &chars,
        at: 0,
        spans: Vec::new(),
    };
    if lexer.run().is_none() {
        return Vec::new();
    }
    lexer.spans
}

/// Wire form for EDIT_RESULT F6: one `start end style` line per span.
pub fn encode(line: &[u8]) -> Vec<u8> {
    let mut out = String::new();
    for span in spans(line) {
        let _ = writeln!(out, "{} {} {}", span.start, span.end, span.style.name());
    }
    out.into_bytes()
}

impl Lexer<'_> {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    fn push(&mut self, start: usize, end: usize, style: Style) -> Option<()> {
        if end > start {
            if self.spans.len() >= MAX_SPANS {
                return None;
            }
            self.spans.push(Span { start, end, style });
        }
        Some(())
    }

    fn run(&mut self) -> Option<()> {
        // `command` is true where the next word names a command.
        let mut command = true;
        let mut redirect = false;
        while let Some(c) = self.peek(0) {
            if c.is_whitespace() {
                self.at += 1;
            } else if c == '#' {
                let start = self.at;
                self.at = self.chars.len();
                self.push(start, self.at, Style::Comment)?;
            } else if let Some(width) = self.operator() {
                let start = self.at;
                let text: String = self.chars[start..start + width].iter().collect();
                self.at += width;
                let redirects = text.contains(['<', '>']);
                self.push(
                    start,
                    self.at,
                    if redirects {
                        Style::Redirect
                    } else {
                        Style::Operator
                    },
                )?;
                redirect = redirects;
                if !redirects {
                    command = !matches!(text.as_str(), ")");
                }
            } else {
                let word = self.word(command && !redirect, redirect)?;
                if redirect {
                    redirect = false;
                } else if command {
                    // `FOO=bar cmd`: an assignment keeps the command position.
                    let is_assignment = word.assignment;
                    let precommand = !word.quoted
                        && (PRECOMMANDS.contains(&word.text.as_str())
                            || word.text.starts_with('-'));
                    command = is_assignment || precommand;
                }
            }
        }
        Some(())
    }

    /// Width of the operator at the cursor, if any.
    fn operator(&self) -> Option<usize> {
        let c = self.peek(0)?;
        let next = self.peek(1);
        match c {
            ';' => Some(if next == Some(';') { 2 } else { 1 }),
            '&' => Some(if matches!(next, Some('&' | '>')) {
                2
            } else {
                1
            }),
            '|' => Some(if matches!(next, Some('|' | '&')) {
                2
            } else {
                1
            }),
            '(' | ')' => Some(1),
            '<' | '>' => {
                let mut width = 1;
                while width < 3 && self.peek(width) == Some(c) {
                    width += 1;
                }
                if self.peek(width) == Some('&') {
                    width += 1;
                }
                Some(width)
            }
            // `2>file`, `10>&1`: a digit run glued to a redirection.
            d if d.is_ascii_digit() => {
                let mut digits = 1;
                while self.peek(digits).is_some_and(|x| x.is_ascii_digit()) {
                    digits += 1;
                }
                matches!(self.peek(digits), Some('<' | '>')).then(|| {
                    let mut width = digits + 1;
                    while self.peek(width) == self.peek(digits) && width < digits + 3 {
                        width += 1;
                    }
                    if self.peek(width) == Some('&') {
                        width += 1;
                    }
                    width
                })
            }
            _ => None,
        }
    }

    fn word(&mut self, command: bool, file: bool) -> Option<Word> {
        let start = self.at;
        let mut text = String::new();
        let mut plain = true;
        let mut quoted = false;
        let mut pieces: Vec<(usize, usize, Style)> = Vec::new();
        while let Some(c) = self.peek(0) {
            if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '<' | '>') {
                break;
            }
            match c {
                '\'' => {
                    plain = false;
                    quoted = true;
                    pieces.push(self.single()?);
                }
                '"' => {
                    plain = false;
                    quoted = true;
                    self.double(&mut pieces)?;
                }
                '$' if self.peek(1) == Some('\'') => {
                    plain = false;
                    quoted = true;
                    let from = self.at;
                    self.at += 1;
                    let (_, end, style) = self.single_escaped()?;
                    pieces.push((from, end, style));
                }
                '$' | '`' => {
                    plain = false;
                    pieces.push(self.expansion(0)?);
                }
                '\\' => {
                    plain = false;
                    self.at = (self.at + 2).min(self.chars.len());
                }
                _ => {
                    text.push(c);
                    self.at += 1;
                }
            }
        }
        let end = self.at;
        let assignment = command && plain && is_assignment(&text);
        if plain && !file {
            let flag = text.starts_with('-') && text.len() > 1;
            let style = if command && !assignment && !flag {
                Some(Style::Command)
            } else if flag {
                Some(Style::Option)
            } else if assignment {
                Some(Style::Variable)
            } else {
                None
            };
            if let Some(style) = style {
                let span_end = if assignment {
                    start + text.find('=').map_or(0, |at| text[..at].chars().count()) + 1
                } else {
                    end
                };
                self.push(start, span_end, style)?;
            }
        } else {
            for (from, to, style) in pieces {
                self.push(from, to, style)?;
            }
        }
        Some(Word {
            text,
            quoted,
            assignment,
        })
    }

    /// `'...'` with no escapes. Unterminated: an error span to the end of the line.
    fn single(&mut self) -> Option<(usize, usize, Style)> {
        let start = self.at;
        self.at += 1;
        while let Some(c) = self.peek(0) {
            self.at += 1;
            if c == '\'' {
                return Some((start, self.at, Style::String));
            }
        }
        Some((start, self.at, Style::Error))
    }

    /// The body of `$'...'`, where a backslash escapes the next character.
    fn single_escaped(&mut self) -> Option<(usize, usize, Style)> {
        let start = self.at;
        self.at += 1;
        while let Some(c) = self.peek(0) {
            self.at += if c == '\\' { 2 } else { 1 };
            if c == '\'' {
                return Some((start, self.at.min(self.chars.len()), Style::String));
            }
        }
        self.at = self.chars.len();
        Some((start, self.at, Style::Error))
    }

    /// `"..."`: string spans around `$` expansions, which keep their own style.
    fn double(&mut self, pieces: &mut Vec<(usize, usize, Style)>) -> Option<()> {
        let mut from = self.at;
        let first = pieces.len();
        self.at += 1;
        loop {
            let Some(c) = self.peek(0) else {
                // Unterminated: flag the opening quote's segment, whatever follows it.
                pieces.push((from, self.at, Style::Error));
                if let Some(opening) = pieces.get_mut(first).filter(|p| p.2 == Style::String) {
                    opening.2 = Style::Error;
                }
                return Some(());
            };
            match c {
                '"' => {
                    self.at += 1;
                    pieces.push((from, self.at, Style::String));
                    return Some(());
                }
                '\\' => self.at = (self.at + 2).min(self.chars.len()),
                '$' | '`' => {
                    pieces.push((from, self.at, Style::String));
                    let (a, b, style) = self.expansion(0)?;
                    pieces.push((a, b, style));
                    from = self.at;
                }
                _ => self.at += 1,
            }
        }
    }

    /// `$name`, `${...}`, `$(...)`, `$((...))` or a backtick pair: one span.
    fn expansion(&mut self, depth: usize) -> Option<(usize, usize, Style)> {
        if depth > MAX_DEPTH {
            return None;
        }
        let start = self.at;
        let open = self.peek(0)?;
        if open == '`' {
            self.at += 1;
            while let Some(c) = self.peek(0) {
                self.at += if c == '\\' { 2 } else { 1 };
                if c == '`' {
                    return Some((start, self.at.min(self.chars.len()), Style::Variable));
                }
            }
            self.at = self.chars.len();
            return Some((start, self.at, Style::Error));
        }
        self.at += 1;
        match self.peek(0) {
            Some(c @ ('(' | '{')) => {
                let close = if c == '(' { ')' } else { '}' };
                self.at += 1;
                let mut open_count = 1usize;
                while let Some(c) = self.peek(0) {
                    if c == '$' && matches!(self.peek(1), Some('(' | '{')) {
                        self.expansion(depth + 1)?;
                        continue;
                    }
                    self.at += if c == '\\' { 2 } else { 1 };
                    if c == c_open(close) {
                        open_count += 1;
                    } else if c == close {
                        open_count -= 1;
                        if open_count == 0 {
                            return Some((start, self.at.min(self.chars.len()), Style::Variable));
                        }
                    }
                }
                self.at = self.chars.len();
                Some((start, self.at, Style::Error))
            }
            Some(c)
                if c.is_alphanumeric()
                    || matches!(c, '_' | '?' | '!' | '#' | '*' | '@' | '$' | '-') =>
            {
                self.at += 1;
                if c.is_alphabetic() || c == '_' {
                    while self
                        .peek(0)
                        .is_some_and(|x| x.is_alphanumeric() || x == '_')
                    {
                        self.at += 1;
                    }
                }
                Some((start, self.at, Style::Variable))
            }
            // A lone `$` is an ordinary character.
            _ => Some((start, self.at, Style::Variable)),
        }
    }
}

struct Word {
    text: String,
    quoted: bool,
    assignment: bool,
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_alphanumeric() || c == '_')
    })
}

const fn c_open(close: char) -> char {
    if close == ')' {
        '('
    } else {
        '{'
    }
}
