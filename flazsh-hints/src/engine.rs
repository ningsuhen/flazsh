//! From one failed command to at most three fixes: the rules of silence, then
//! the rungs, fastest first. The first rung with an answer wins.

use crate::learned::{Corrections, Learned, Source};
use crate::outcomes::{tracked, Key, Role, WordKey};
use crate::probe::{self, Kind, PathIndex};
use crate::seed::Seed;
use crate::text::{
    literal, memmem, parts, printable, program_at, real_program, real_program_via, simple, splice,
    tokens, trim, Closest, Part, Token, MAX_CANDIDATES,
};
use crate::vocab::{flag_name, shape, takes_files, Vocabulary};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// A path as one shell word: plain when it needs no quoting, else single-quoted.
fn shell_word(text: &[u8]) -> Vec<u8> {
    if !text.is_empty()
        && text
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+~@%:,=".contains(byte))
    {
        return text.to_vec();
    }
    let mut out = vec![b'\''];
    for &byte in text {
        if byte == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(byte);
        }
    }
    out.push(b'\'');
    out
}

/// A longer fix cannot travel as ghost text (the client drops it).
pub const MAX_FIX: usize = 512;
/// Longer commands are not worth a hint, and would bloat the session state.
pub const MAX_COMMAND: usize = 1024;

/// Exit 1 from these is an answer, not a failure.
const QUIET_ON_ONE: &[&str] = &[
    "grep", "egrep", "fgrep", "rg", "ag", "diff", "cmp", "test", "[", "[[",
];
const FULL_SCREEN: &[&str] = &[
    "vim", "nvim", "vi", "view", "nano", "emacs", "less", "more", "man", "fzf", "top", "htop",
    "watch", "tmux", "tig",
];
/// Shell builtins and reserved words, and wrappers the shell runs itself. They
/// are on no PATH and are never a typo of a program.
const SHELL_WORDS: &[&str] = &[
    "source", ".", "cd", "export", "alias", "eval", "exec", "set", "unset", "typeset", "local",
    "print", "echo", "read", "test", "[", "[[", "builtin", "command", "noglob", "time", "nohup",
    "sudo", "env", "pushd", "popd", "printf", "type", "unalias", "setopt", "unsetopt", "fg", "bg",
    "jobs", "wait", "return", "break", "continue", "shift", "trap", "umask", "ulimit", "exit",
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "function", "select", "coproc", "let", "declare", "readonly", "hash", "fc", "history",
];

/// A subcommand is only ever replaced once its program has run this often...
const SUBCOMMAND_MIN_RUNS: u32 = 5;
/// ...or this often when the machine names the program's words: the guard exists to
/// know a program's words, and the seed knows them.
const SEEDED_MIN_RUNS: u32 = 1;
/// git subcommands whose plain arguments name branches.
const BRANCH_COMMANDS: &[&str] = &[
    "checkout",
    "switch",
    "merge",
    "rebase",
    "branch",
    "diff",
    "log",
    "show",
    "cherry-pick",
    "reset",
    "push",
    "pull",
    "worktree",
];

/// One proposed fix for a failed command, with its row text and outcome keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The whole corrected command.
    pub fix: Vec<u8>,
    /// What the row says after `help:`.
    pub message: String,
    /// Which evidence produced this fix.
    pub source: Source,
    /// Shown as text, never offered as a one-key fix.
    pub text_only: bool,
    /// The kinds of fix this is, whose outcomes are counted together.
    pub keys: Vec<Key>,
}

/// Everything a hint may be drawn from.
pub struct Evidence<'a> {
    /// Known command words and how often they succeeded or failed.
    pub vocabulary: &'a Vocabulary,
    /// Typo-to-fix pairs the user has made by hand.
    pub corrections: &'a Corrections,
    /// Hints learned from earlier failures, with their outcome tallies.
    pub learned: &'a Learned,
    /// Executables found on `PATH`.
    pub path: &'a PathIndex,
    /// The machine's own words (programs and subcommands) read at boot.
    pub seed: &'a Seed,
    /// The user's home directory, if known, for resolving `~` in paths.
    pub home: Option<&'a Path>,
}

fn listed(list: &[&str], word: &[u8]) -> bool {
    list.iter().any(|name| name.as_bytes() == word)
}

/// The rules of silence. A hint on every non-zero exit would be spam.
pub fn eligible(command: &[u8], exit_status: i32, vocabulary: &Vocabulary) -> bool {
    let command = trim(command);
    if exit_status == 0 || exit_status > 128 || command.is_empty() || command.len() > MAX_COMMAND {
        return false;
    }
    // What a precommand runs is the program (`sudo vim x` is vim); nothing to judge
    // when the rule finds none (`sudo -l`).
    let Some(found) = real_program(tokens(command)) else {
        return false;
    };
    let wrapped = tokens(command)
        .next()
        .is_some_and(|first| first.start != found.start);
    let program = found.text;
    let mut words = tokens(&command[found.start + program.len()..]).map(|token| token.text);
    if listed(FULL_SCREEN, program) {
        return false;
    }
    if exit_status == 1 {
        let quiet_git = program == b"git"
            && words.next() == Some(b"diff")
            && words.any(|word| matches!(word, b"--quiet" | b"--exit-code"));
        if listed(QUIET_ON_ONE, program) || quiet_git {
            return false;
        }
    }
    if matches!(exit_status, 126 | 127) {
        return true;
    }
    // Any other failure needs evidence: a program that has worked, in a command
    // that does not usually fail. A list is let through: each of its parts is
    // held to the same evidence by the rung that reads it.
    match shape(command) {
        Some(shape) => {
            // A wrapped program nothing has run is left to the rungs: it may be a
            // typo, which `sudo` reports with exit 1.
            (wrapped && vocabulary.worked(shape.program) == 0)
                || (vocabulary.worked(shape.program) > 0
                    && !vocabulary.usually_fails(shape.program, shape.subcommand))
        }
        None => true,
    }
}

/// Is this failing word unknown on a 127? The lenient side: a word that has worked
/// may be an alias or function the daemon cannot see, so it is not a typo.
pub(crate) fn has_run_or_known(word: &[u8], evidence: &Evidence<'_>) -> bool {
    evidence.vocabulary.worked(word) > 0
        || evidence.path.contains(word)
        || listed(SHELL_WORDS, word)
        || evidence.seed.lists(word)
}

/// Known as a program, for choosing a fix TARGET: something on PATH, a shell word, a program the seed lists,
/// or something that has worked. zsh's CORRECT runs the corrected command and
/// history keeps the typo, so a word that often exited 127 (`corrected`) has not
/// worked unless something else knows it. Rare 127s of a real program do not count.
pub(crate) fn known_program(word: &[u8], evidence: &Evidence<'_>) -> bool {
    let vocabulary = evidence.vocabulary;
    (vocabulary.worked(word) > 0 && !vocabulary.corrected(word))
        || evidence.path.contains(word)
        || listed(SHELL_WORDS, word)
        || evidence.seed.lists(word)
}

/// The first word of a fix must be something a run has found before.
fn resolves(fix: &[u8], cwd: &[u8], evidence: &Evidence<'_>) -> bool {
    let Some((first, files_only)) = real_program_via(tokens(fix)).map(|(token, f)| (token.text, f))
    else {
        return false;
    };
    if first.contains(&b'/') {
        return probe::kind(cwd, first) != Kind::Missing;
    }
    // `sudo` execs a file: an alias, a function or a builtin is no target behind it.
    if files_only {
        return evidence.path.contains(first);
    }
    // Lenient: a fix the user typed or that history confirmed ran before. The guess of a
    // program (`typo`) is where a corrected typo is kept out.
    has_run_or_known(first, evidence)
}

/// The command without its outer quotes, when it is one quoted string.
fn unquoted(command: &[u8]) -> Option<&[u8]> {
    if command.len() < 2 {
        return None;
    }
    let (open, close) = (command[0], command[command.len() - 1]);
    let inner = &command[1..command.len() - 1];
    (open == close && (open == b'"' || open == b'\'') && !inner.contains(&open)).then_some(inner)
}

fn quoted(command: &[u8]) -> bool {
    command.iter().any(|byte| matches!(byte, b'"' | b'\''))
}

/// A fix keeps each kind of quote's parity: an edit that splits a pair is never a hint.
fn quotes_kept(fix: &[u8], command: &[u8]) -> bool {
    (*b"\"'").into_iter().all(|quote| {
        let count = |text: &[u8]| text.iter().filter(|&&byte| byte == quote).count();
        count(fix) % 2 == count(command) % 2
    })
}

/// The program of each part of a list, with its offset in the whole command, and
/// whether it runs through a precommand that only execs files.
fn heads(command: &[u8]) -> Vec<(Token<'_>, bool)> {
    parts(command)
        .into_iter()
        .filter_map(|part| {
            let words = part.words(command);
            let (head, files_only) = real_program_via(words.iter().copied())?;
            Some((head, files_only))
        })
        .collect()
}

/// A word that names a path: it has a slash, starts with `.` or `~`, or is the
/// first argument of `cd` or `pushd`.
fn path_like(word: &[u8], program: &[u8], first_argument: bool) -> bool {
    word.contains(&b'/')
        || word.starts_with(b".")
        || word.starts_with(b"~")
        || (first_argument && listed(&["cd", "pushd"], program))
}

/// The first of several weights, when it is alone or at least twice the next.
fn clear_lead(weights: &[u32]) -> bool {
    match weights {
        [] => false,
        [first, rest @ ..] => *first > 0 && rest.first().is_none_or(|second| *first >= 2 * *second),
    }
}

/// rm, reset --hard, dd, a force push, `>|`, or anything run as root.
pub fn destructive(fix: &[u8]) -> bool {
    let words: Vec<&[u8]> = tokens(fix).map(|token| token.text).collect();
    let Some(program) = words.first() else {
        return false;
    };
    let has = |flags: &[&[u8]]| words.iter().any(|word| flags.contains(word));
    let run = real_program(tokens(fix)).map_or(*program, |found| found.text);
    matches!(*program, b"sudo" | b"doas" | b"rm" | b"dd")
        || matches!(run, b"rm" | b"dd")
        || has(&[b">|"])
        || (run == b"git"
            && ((has(&[b"reset"]) && has(&[b"--hard"]))
                || (has(&[b"push"])
                    && (has(&[b"-f", b"--force"])
                        || words
                            .iter()
                            .any(|word| word.starts_with(b"--force-with-lease"))))))
}

fn did_you_mean(text: &[u8]) -> String {
    format!("did you mean {}?", printable(text))
}

struct Rungs<'a> {
    command: &'a [u8],
    exit_status: i32,
    cwd: &'a [u8],
    evidence: &'a Evidence<'a>,
    out: Vec<Candidate>,
    /// Fixes left out because their kind was muted; the shell may learn the user typed one.
    muted: Vec<Candidate>,
    /// The program of the command, or of the part of a list being read.
    program: Vec<u8>,
    /// The word fix the next push is made of.
    word: Option<Key>,
    /// The command runs its program through a precommand (`sudo`): sudo reports a
    /// program it cannot find with exit 1, so a wrapped program nothing knows is
    /// not found at any status.
    wrapped: bool,
    /// ...through a precommand that execs a file (`sudo`, not `time`).
    files_only: bool,
}

impl Rungs<'_> {
    /// Admit a fix unless it is too long, a repeat, or one the user's own
    /// outcomes ruled out.
    fn push(&mut self, fix: Vec<u8>, message: String, source: Source) {
        let word = self.word.take();
        if self.out.len() >= MAX_CANDIDATES
            || fix.len() > MAX_FIX
            || fix == self.command
            || fix.iter().any(|byte| byte.is_ascii_control())
            || !quotes_kept(&fix, self.command)
            || self.out.iter().any(|old| old.fix == fix)
            || self
                .evidence
                .learned
                .demoted(self.command, self.exit_status, &fix)
            || !(self.program_kept(&fix) || resolves(&fix, self.cwd, self.evidence))
        {
            return;
        }
        // The user's own corrections are theirs to repeat, whatever the verb.
        let text_only = source != Source::Pairs && destructive(&fix);
        let message = if text_only {
            did_you_mean(&fix)
        } else {
            message
        };
        let mut keys = Vec::new();
        if tracked(source) {
            keys.push(Key::Rung {
                source,
                program: self.program.as_slice().into(),
            });
        }
        keys.extend(word);
        let candidate = Candidate {
            fix,
            message,
            source,
            text_only,
            keys,
        };
        let outcomes = &self.evidence.learned.outcomes;
        if candidate.keys.iter().any(|key| outcomes.muted(key)) {
            self.muted.push(candidate);
        } else {
            self.out.push(candidate);
        }
    }

    /// The fix keeps the program the command ran: after a failure other than 127
    /// it was found and run, so it needs no second look.
    fn program_kept(&self, fix: &[u8]) -> bool {
        let program = |text| real_program(tokens(text)).map(|word| word.text);
        self.exit_status != 127 && program(fix).is_some() && program(fix) == program(self.command)
    }

    /// A text-only hint: shown as help, with no fix to apply.
    fn note(&mut self, message: String, source: Source) {
        if self.out.len() < MAX_CANDIDATES {
            self.out.push(Candidate {
                fix: Vec::new(),
                message,
                source,
                text_only: true,
                keys: Vec::new(),
            });
        }
    }

    /// A program that is not found: a local executable runs as `./name`; an
    /// unknown name is a typo of a known program, when one is clearly closest.
    fn not_found(&mut self, first: Token<'_>) {
        let name = first.text;
        if !literal(name) || name.contains(&b'/') {
            return;
        }
        if let Kind::File { executable: true } = probe::kind(self.cwd, name) {
            let local = [b"./", name].concat();
            let message = did_you_mean(&local);
            let fix = splice(self.command, first, &local);
            self.push(fix, message, Source::Files);
            return;
        }
        if !has_run_or_known(name, self.evidence) {
            self.typo(first, self.files_only);
        }
    }

    /// The one known program that a typo is clearly meant to be.
    fn typo(&mut self, token: Token<'_>, files_only: bool) {
        let mut closest = Closest::new(token.text);
        // Behind `sudo` only a file on PATH can be run: history alone names no
        // target, but a file on PATH keeps the weight of its runs.
        let known = self
            .evidence
            .vocabulary
            .programs()
            .filter(|(name, _)| !files_only || self.evidence.path.contains(name));
        for (name, worked) in known {
            // A corrected typo is no program: skip a lost word the machine does not know.
            if self.evidence.vocabulary.corrected(name) && !known_program(name, self.evidence) {
                continue;
            }
            closest.offer(name, worked.max(1));
        }
        for name in self.evidence.path.names() {
            closest.offer(name, 0);
        }
        if let Some(name) = closest.decisive() {
            let fix = splice(self.command, token, &name);
            let message = did_you_mean(&fix);
            self.push(fix, message, Source::Rule);
        }
    }

    /// Not installed and not close to anything: name the Homebrew formula, as a
    /// note only. Asked last, so that every fix outranks it.
    fn brew(&mut self, first: Token<'_>) {
        let name = first.text;
        if name.len() < 3
            || !literal(name)
            || name.contains(&b'/')
            || has_run_or_known(name, self.evidence)
        {
            return;
        }
        let Some(home) = self.evidence.home else {
            return;
        };
        if let Some(formula) = probe::brew_formula(home, name) {
            let message = format!(
                "{} is not installed; brew install {}",
                printable(name),
                printable(&formula)
            );
            self.note(message, Source::Rule);
        }
    }

    fn not_executable(&mut self, first: Token<'_>) {
        if !literal(first.text) || !first.text.contains(&b'/') {
            return;
        }
        match probe::kind(self.cwd, first.text) {
            Kind::Directory => {
                let message = format!("{} is a directory", printable(first.text));
                self.push([b"cd ", first.text].concat(), message, Source::Rule);
            }
            Kind::File { executable: false } => self.push(
                [b"chmod +x ", first.text, b" && ", self.command].concat(),
                "the file is not executable".into(),
                Source::Rule,
            ),
            _ => {}
        }
    }

    fn corrections(&mut self) {
        let fixes = self.evidence.corrections.fixes(self.command);
        for fixed in fixes {
            self.push(
                fixed.fixed.to_vec(),
                did_you_mean(&fixed.fixed),
                Source::Pairs,
            );
        }
    }

    fn learned(&mut self) {
        let promoted = self
            .evidence
            .learned
            .promoted(self.command, self.exit_status);
        for record in promoted {
            if !record.source.local() {
                self.push(
                    record.fix.clone(),
                    did_you_mean(&record.fix),
                    Source::Learned,
                );
            }
        }
    }

    fn min_runs(&self, program: &[u8]) -> u32 {
        if self.evidence.seed.subcommands(program).next().is_some() {
            SEEDED_MIN_RUNS
        } else {
            SUBCOMMAND_MIN_RUNS
        }
    }

    /// A subcommand the machine names, offered only when nothing personal answered
    /// and it stands alone at its distance. Never replaces a word that has worked.
    fn seeded(&mut self, words: &[Token<'_>]) {
        let (program, Some(second)) = (words[0].text, words.get(1)) else {
            return;
        };
        let (vocabulary, seed) = (self.evidence.vocabulary, self.evidence.seed);
        if takes_files(program)
            || second.text.starts_with(b"-")
            || vocabulary.knows_subcommand(program, second.text)
            || seed.knows(program, second.text)
            || vocabulary.worked(program) < self.min_runs(program)
        {
            return;
        }
        let mut closest = Closest::new(second.text);
        for name in seed.subcommands(program) {
            closest.offer(name, 0);
        }
        if let Some(name) = closest.decisive() {
            let fix = splice(self.command, *second, &name);
            let message = did_you_mean(&fix);
            self.push(fix, message, Source::Man);
        }
    }

    fn subcommand(&mut self, words: &[Token<'_>]) {
        let (program, Some(second)) = (words[0].text, words.get(1)) else {
            return;
        };
        let vocabulary = self.evidence.vocabulary;
        // Never replace a subcommand that has succeeded, nor guess in a program
        // too new to have a habit.
        if takes_files(program)
            || second.text.starts_with(b"-")
            || vocabulary.knows_subcommand(program, second.text)
            || self.evidence.seed.knows(program, second.text)
            || vocabulary.worked(program) < self.min_runs(program)
        {
            return;
        }
        // An abbreviation first (`sta` for status): one prefix must clearly lead.
        let mut longer: Vec<(&[u8], u32)> = vocabulary
            .subcommands(program)
            .filter(|(name, worked)| {
                *worked >= 2 && second.text.len() >= 2 && name.starts_with(second.text)
            })
            .collect();
        if !longer.is_empty() {
            longer.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            let weights: Vec<u32> = longer.iter().map(|(_, worked)| *worked).collect();
            if clear_lead(&weights) {
                let fix = splice(self.command, *second, longer[0].0);
                let message = did_you_mean(&fix);
                self.push(fix, message, Source::History);
            }
            return;
        }
        // Otherwise a typo of a subcommand that has worked, when one is clearly closest.
        let mut closest = Closest::new(second.text);
        for (name, worked) in vocabulary.subcommands(program) {
            if worked >= 2 {
                closest.offer(name, worked);
            }
        }
        if let Some(name) = closest.decisive() {
            let fix = splice(self.command, *second, &name);
            let message = did_you_mean(&fix);
            self.push(fix, message, Source::History);
        }
    }

    /// What a part of a list is asked: the user's own words first.
    fn word_then_subcommand(&mut self, words: &[Token<'_>]) {
        self.rewrite(words);
        if self.out.is_empty() {
            self.subcommand(words);
        }
        if self.out.is_empty() {
            self.seeded(words);
        }
    }

    /// Run a rung on each part of a list that can answer. Exactly one part
    /// answering is a fix of that part; two or more is a guess, so nothing.
    fn each_part(&mut self, parts: &[Part], rung: fn(&mut Self, &[Token<'_>])) {
        let command = self.command;
        let mut found = Vec::new();
        for part in parts.iter().filter(|part| part.answers()) {
            if !simple(&command[part.from..part.to]) {
                continue;
            }
            let words = part.words(command);
            let Some(at) = program_at(&words) else {
                continue;
            };
            let saved = std::mem::take(&mut self.out);
            self.program = words[at].text.to_vec();
            rung(self, &words[at..]);
            let answer = std::mem::replace(&mut self.out, saved);
            if !answer.is_empty() {
                found.push(answer);
            }
        }
        if let [only] = found.as_mut_slice() {
            self.out.append(only);
        }
    }

    /// The one word a hand correction taught this program to fix. The wrong
    /// word must never have worked in its role; a word held by one correction is
    /// admitted only when no vocabulary knows it. Rival answers need T7's margin.
    fn rewrite(&mut self, words: &[Token<'_>]) {
        let vocabulary = self.evidence.vocabulary;
        let rewrites = &self.evidence.corrections.rewrites;
        let program = words[0].text;
        let unknown = !has_run_or_known(program, self.evidence);
        let not_found = self.exit_status == 127 || (self.wrapped && unknown);
        let subcommand = words
            .get(1)
            .filter(|word| !word.text.starts_with(b"-") && !takes_files(program));
        let mut roles: Vec<(Role, Token<'_>)> = Vec::new();
        if not_found {
            if unknown {
                roles.push((Role::Program, words[0]));
            }
        } else {
            roles.extend(subcommand.map(|word| (Role::Subcommand, *word)));
            roles.extend(
                words[1..]
                    .iter()
                    .find(|word| word.text.starts_with(b"--") && word.text.len() >= 4)
                    .map(|word| (Role::Flag, *word)),
            );
        }
        for (role, word) in roles {
            let worked = match role {
                Role::Program => false,
                Role::Subcommand => vocabulary.knows_subcommand(program, word.text),
                Role::Flag => vocabulary
                    .flags(program, subcommand.map(|word| word.text))
                    .iter()
                    .any(|flag| flag.as_ref() == word.text),
            };
            if worked || !literal(word.text.strip_prefix(b"--").unwrap_or(word.text)) {
                continue;
            }
            let key = WordKey {
                program: program.into(),
                role,
                from: word.text.into(),
            };
            let known = vocabulary.has_word(program, word.text);
            let admitted: Vec<_> = rewrites
                .answers(&key)
                .into_iter()
                .filter(|rival| rival.distinct >= 2 || !known)
                .collect();
            let weights: Vec<u32> = admitted.iter().map(|rival| rival.count).collect();
            if !clear_lead(&weights) {
                continue;
            }
            let fix = splice(self.command, word, &admitted[0].to);
            let message = did_you_mean(&fix);
            self.word = Some(Key::Word(key));
            self.push(fix, message, Source::Word);
            return;
        }
    }

    fn flag(&mut self, words: &[Token<'_>]) {
        let Some(shape) = shape(self.command) else {
            return;
        };
        let known = self
            .evidence
            .vocabulary
            .flags(shape.program, shape.subcommand);
        if known.is_empty() {
            return;
        }
        for word in &words[1..] {
            let Some(name) = flag_name(word.text) else {
                continue;
            };
            if known.iter().any(|flag| flag.as_ref() == name) {
                continue;
            }
            let mut closest = Closest::new(name);
            for flag in known {
                closest.offer(flag, 1);
            }
            if let Some(flag) = closest.decisive() {
                let token = Token {
                    text: name,
                    start: word.start,
                };
                self.push(
                    splice(self.command, token, &flag),
                    did_you_mean(&flag),
                    Source::History,
                );
            }
            // One wrong flag is a typo; fix the first and let the rerun speak.
            return;
        }
    }

    /// A path that does not exist, repaired from one directory's entries. Only
    /// path-like words are looked at, and an existing path is never touched.
    fn path(&mut self, words: &[Token<'_>]) {
        let program = words[0].text;
        let cwd = self.cwd;
        let suspects: Vec<Token<'_>> = words[1..]
            .iter()
            .enumerate()
            .filter(|(index, word)| {
                literal(word.text)
                    && path_like(word.text, program, *index == 0)
                    && !self
                        .evidence
                        .vocabulary
                        .knows_subcommand(program, word.text)
                    && probe::kind(cwd, word.text) == Kind::Missing
            })
            .map(|(_, word)| *word)
            .take(4)
            .collect();
        for word in suspects {
            for name in probe::repair_path(cwd, word.text) {
                self.push(
                    splice(self.command, word, &name),
                    did_you_mean(&name),
                    Source::Files,
                );
            }
            if !self.out.is_empty() {
                return;
            }
        }
    }

    fn branch(&mut self, words: &[Token<'_>]) {
        let named_branch = words[0].text == b"git"
            && words
                .get(1)
                .is_some_and(|word| listed(BRANCH_COMMANDS, word.text));
        if !named_branch {
            return;
        }
        // Read the refs only when there is a word that could name a branch.
        let targets: Vec<Token<'_>> = words[2..]
            .iter()
            .filter(|word| literal(word.text))
            .take(3)
            .copied()
            .collect();
        if targets.is_empty() {
            return;
        }
        let Some(branches) = probe::branches(self.cwd) else {
            return;
        };
        for word in targets {
            if branches.iter().any(|branch| branch == word.text) {
                continue;
            }
            let mut closest = Closest::new(word.text);
            // Local branches come first in the list, so they carry more weight.
            for (rank, branch) in branches.iter().enumerate() {
                closest.offer(branch, (branches.len() - rank) as u32);
            }
            if let Some(name) = closest.decisive() {
                self.push(
                    splice(self.command, word, &name),
                    did_you_mean(&name),
                    Source::Refs,
                );
            }
            if !self.out.is_empty() {
                return;
            }
        }
    }
}

/// At most three fixes for an eligible failure, best first; empty to stay silent.
/// A text-only fix is only ever offered alone.
pub fn suggest(
    command: &[u8],
    exit_status: i32,
    cwd: &[u8],
    evidence: &Evidence<'_>,
) -> Vec<Candidate> {
    suggest_all(command, exit_status, cwd, evidence).shown
}

/// The fixes to show, and those left out because the user's outcomes muted their kind.
#[derive(Debug, Default)]
pub struct Suggested {
    /// Fixes to display, in rank order.
    pub shown: Vec<Candidate>,
    /// Fixes withheld because the user's outcomes muted their kind.
    pub muted: Vec<Candidate>,
}

/// Compute the fixes for a failed command, split into those shown and those muted.
pub fn suggest_all(
    command: &[u8],
    exit_status: i32,
    cwd: &[u8],
    evidence: &Evidence<'_>,
) -> Suggested {
    let command = trim(command);
    let mut rungs = Rungs {
        command,
        exit_status,
        cwd,
        evidence,
        out: Vec::new(),
        muted: Vec::new(),
        program: real_program(tokens(command)).map_or_else(Vec::new, |first| first.text.to_vec()),
        word: None,
        wrapped: false,
        files_only: false,
    };
    if exit_status == 127 {
        if let Some(inner) = unquoted(command) {
            // One quoted string is one command: its unquoted text, if it is one
            // whose program is known.
            if real_program(tokens(inner)).is_some_and(|first| known_program(first.text, evidence))
            {
                let message = did_you_mean(inner);
                rungs.push(inner.to_vec(), message, Source::Rule);
            }
            return rungs.finish();
        }
    }
    let all_words: Vec<Token<'_>> = tokens(command).collect();
    let plain = simple(command) && !all_words.is_empty();
    // One plain command is read from the program it really runs; the precommand
    // before it stays as it is in every fix.
    let at = if plain {
        match program_at(&all_words) {
            Some(at) => at,
            None => return rungs.finish(),
        }
    } else {
        0
    };
    let words = &all_words[at..];
    rungs.wrapped = at > 0;
    rungs.files_only = plain && real_program_via(tokens(command)).is_some_and(|(_, files)| files);
    let listed_parts = if !plain && !quoted(command) && memmem(command, b"$(").is_none() {
        parts(command)
    } else {
        Vec::new()
    };
    if plain {
        match exit_status {
            127 if at == 0 && rungs.agent_command(words[0].text) => {}
            127 if at == 0 && rungs.path_typed(words[0].text) => {}
            127 => {
                rungs.not_found(words[0]);
                if rungs.out.is_empty() && at == 0 {
                    rungs.tool_prefix(words);
                }
                if rungs.out.is_empty() && at == 0 {
                    rungs.defined_elsewhere(words[0].text);
                }
            }
            126 if at == 0 => rungs.not_executable(words[0]),
            126 => {}
            _ if rungs.wrapped && !has_run_or_known(words[0].text, evidence) => {
                rungs.not_found(words[0]);
            }
            _ => {}
        }
    }
    if rungs.out.is_empty() {
        rungs.corrections();
    }
    if rungs.out.is_empty() {
        rungs.learned();
    }
    if listed_parts.len() > 1 {
        // A list stops at its first unknown program; only that part is fixed. Past
        // that, a subcommand typo in the one part that has it.
        if rungs.out.is_empty() && exit_status == 127 {
            let unknown = heads(command).into_iter().find(|(head, _)| {
                literal(head.text)
                    && !head.text.contains(&b'/')
                    && !has_run_or_known(head.text, evidence)
            });
            if let Some((head, files_only)) = unknown {
                rungs.typo(head, files_only);
            }
        }
        if rungs.out.is_empty() {
            rungs.each_part(&listed_parts, Rungs::word_then_subcommand);
        }
        return rungs.finish();
    }
    if plain && exit_status != 126 && rungs.out.is_empty() {
        rungs.rewrite(words);
    }
    if plain && !matches!(exit_status, 126 | 127) {
        if rungs.out.is_empty() {
            rungs.subcommand(words);
        }
        if rungs.out.is_empty() {
            rungs.seeded(words);
        }
        if rungs.out.is_empty() {
            rungs.flag(words);
        }
        if rungs.out.is_empty() {
            rungs.path(words);
        }
        if rungs.out.is_empty() {
            rungs.branch(words);
        }
    }
    if plain && exit_status == 127 && rungs.out.is_empty() {
        rungs.brew(words[0]);
    }
    rungs.finish()
}

/// Slash commands of coding agents. Typed into a shell, they read as absolute paths.
const AGENT_COMMANDS: &[&str] = &[
    "compact", "clear", "model", "resume", "init", "review", "help", "exit", "cost", "memory",
];

impl Rungs<'_> {
    /// `/compact` in a shell: a slash command meant for an agent pane. A real path is never
    /// second-guessed: only a single `/word` that names nothing on disk.
    fn agent_command(&mut self, word: &[u8]) -> bool {
        let Some(name) = word.strip_prefix(b"/") else {
            return false;
        };
        if name.is_empty()
            || name.contains(&b'/')
            || !name
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_')
            || Path::new(std::ffi::OsStr::from_bytes(word)).exists()
        {
            return false;
        }
        let shown = printable(word);
        self.note(
            if listed(AGENT_COMMANDS, name) {
                format!("{shown} is an agent command; this pane is a shell")
            } else {
                format!("{shown} looks like a slash command, not a path; this pane is a shell")
            },
            Source::Rule,
        );
        true
    }

    /// A relative path typed as a command, from a directory where it does not exist: if an
    /// ancestor holds that directory, offer to `cd` there.
    fn path_typed(&mut self, word: &[u8]) -> bool {
        if word.starts_with(b"/") || !word.contains(&b'/') || self.cwd.is_empty() {
            return false;
        }
        let relative = Path::new(std::ffi::OsStr::from_bytes(word));
        let mut base = Some(Path::new(std::ffi::OsStr::from_bytes(self.cwd)));
        for _ in 0..6 {
            let Some(directory) = base else { break };
            let candidate = directory.join(relative);
            if candidate.is_dir() {
                let target = candidate.as_os_str().as_bytes();
                let mut fix = b"cd ".to_vec();
                fix.extend_from_slice(&shell_word(target));
                let message = format!(
                    "{} is a directory; cd {}?",
                    printable(word),
                    printable(target)
                );
                self.out.push(Candidate {
                    fix,
                    message,
                    source: Source::Files,
                    text_only: false,
                    keys: Vec::new(),
                });
                return true;
            }
            base = directory.parent();
        }
        false
    }

    /// A subcommand typed without its tool (`sdlc publish` for `acme sdlc publish`): exactly
    /// one program the user has run takes that word as a subcommand.
    fn tool_prefix(&mut self, words: &[Token<'_>]) {
        let word = words[0].text;
        if has_run_or_known(word, self.evidence) || !literal(word) {
            return;
        }
        let mut owners = self
            .evidence
            .vocabulary
            .programs()
            .filter(|(program, worked)| {
                *worked > 0 && self.evidence.vocabulary.knows_subcommand(program, word)
            });
        let (Some((owner, _)), None) = (owners.next(), owners.next()) else {
            return;
        };
        let mut fix = owner.to_vec();
        fix.push(b' ');
        fix.extend_from_slice(self.command);
        let message = did_you_mean(&fix);
        self.push(fix, message, Source::History);
    }

    /// A program that has worked before but is not found here is defined somewhere this
    /// shell does not see (an alias, a function, another PATH), not a typo.
    fn defined_elsewhere(&mut self, word: &[u8]) {
        let worked = self.evidence.vocabulary.worked(word);
        // A word zsh's correction ran for (history keeps the typo) has not really worked.
        if worked < 3
            || self.evidence.vocabulary.corrected(word)
            || self.evidence.path.contains(word)
            || listed(SHELL_WORDS, word)
        {
            return;
        }
        self.note(
            format!(
                "{} worked {worked} times before; this shell does not define it (an alias, function or PATH from another setup?)",
                printable(word)
            ),
            Source::History,
        );
    }

    /// The candidates, best first: a text-only hint is offered alone.
    fn finish(self) -> Suggested {
        let mut out = self.out;
        if out.first().is_some_and(|first| first.text_only) {
            out.truncate(1);
        } else {
            out.retain(|candidate| !candidate.text_only);
        }
        Suggested {
            shown: out,
            muted: self.muted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learned::State;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    #[derive(Default)]
    struct World {
        vocabulary: Vocabulary,
        corrections: Corrections,
        learned: Learned,
        path: PathIndex,
        seed: Seed,
        home: Option<std::path::PathBuf>,
    }

    impl World {
        fn new() -> Self {
            let mut world = Self {
                path: PathIndex::from_names(
                    ["git", "grep", "cargo", "chmod", "brew", "make", "ls"]
                        .map(|name| name.as_bytes().to_vec())
                        .to_vec(),
                ),
                ..Default::default()
            };
            for (command, times) in [
                ("git status", 9),
                ("git stash", 3),
                ("git stage", 2),
                ("git checkout main", 4),
                ("cargo build --release", 5),
                ("cargo test", 5),
                ("make test", 3),
                ("cd src", 3),
                ("grep -c x notes", 2),
            ] {
                for _ in 0..times {
                    world.vocabulary.record(command.as_bytes(), true);
                }
            }
            world
        }

        fn evidence_for_test(&self) -> Evidence<'_> {
            Evidence {
                vocabulary: &self.vocabulary,
                corrections: &self.corrections,
                learned: &self.learned,
                path: &self.path,
                seed: &self.seed,
                home: self.home.as_deref(),
            }
        }

        fn suggest(&self, command: &str, exit_status: i32, cwd: &[u8]) -> Vec<Candidate> {
            suggest(
                command.as_bytes(),
                exit_status,
                cwd,
                &Evidence {
                    seed: &self.seed,
                    vocabulary: &self.vocabulary,
                    corrections: &self.corrections,
                    learned: &self.learned,
                    path: &self.path,
                    home: self.home.as_deref(),
                },
            )
        }

        fn fixes(&self, command: &str, exit_status: i32, cwd: &[u8]) -> Vec<String> {
            self.suggest(command, exit_status, cwd)
                .into_iter()
                .map(|candidate| String::from_utf8(candidate.fix).unwrap())
                .collect()
        }
    }

    #[test]
    fn an_agent_slash_command_in_a_shell_gets_a_note_and_a_real_path_never_does() {
        let world = World::new();
        let hint = world.suggest("/compact", 127, b"/");
        assert_eq!(hint.len(), 1);
        assert!(hint[0].text_only && hint[0].fix.is_empty());
        assert!(
            hint[0].message.contains("agent command"),
            "{}",
            hint[0].message
        );
        let unknown = world.suggest("/frobnicate now", 127, b"/");
        assert!(
            unknown[0].message.contains("slash command"),
            "{}",
            unknown[0].message
        );
        // Real paths and multi-segment paths are the person's own.
        for command in ["/tmp", "/usr/bin/true", "/nosuchdir/x"] {
            assert!(
                world
                    .suggest(command, 127, b"/")
                    .iter()
                    .all(|c| !c.message.contains("slash command")
                        && !c.message.contains("agent command")),
                "{command}"
            );
        }
    }

    #[test]
    fn a_relative_path_typed_from_the_wrong_directory_offers_cd_to_the_ancestor_that_has_it() {
        let world = World::new();
        let root = probe::scratch("engine-path-typed");
        std::fs::create_dir_all(root.join(".worktrees/hints-trial")).unwrap();
        std::fs::create_dir_all(root.join(".worktrees/other/deep")).unwrap();
        let cwd = root.join(".worktrees/other/deep");
        let hint = world.suggest(".worktrees/hints-trial", 127, cwd.as_os_str().as_bytes());
        let target = root.join(".worktrees/hints-trial");
        assert_eq!(hint.len(), 1);
        assert_eq!(
            hint[0].fix,
            [b"cd ".as_slice(), target.as_os_str().as_bytes()].concat()
        );
        assert!(!hint[0].text_only);
        // Nothing found: no guess.
        assert!(world
            .suggest(".worktrees/missing", 127, cwd.as_os_str().as_bytes())
            .iter()
            .all(|c| !c.fix.starts_with(b"cd ")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_subcommand_typed_without_its_tool_gets_the_one_tool_that_takes_it() {
        let mut world = World::new();
        for _ in 0..3 {
            world.vocabulary.record_exit(b"acme sdlc publish", 0, 1);
        }
        assert_eq!(
            world.fixes("sdlc publish", 127, b"/"),
            ["acme sdlc publish"]
        );
        // Two tools take it: no guess between them.
        for _ in 0..3 {
            world.vocabulary.record_exit(b"other sdlc check", 0, 1);
        }
        assert!(!world
            .fixes("sdlc publish", 127, b"/")
            .iter()
            .any(|fix| fix.ends_with("sdlc publish") && fix.len() > "sdlc publish".len()));
    }

    #[test]
    fn a_program_that_worked_before_but_is_not_found_here_is_defined_elsewhere_not_a_typo() {
        let mut world = World::new();
        for _ in 0..5 {
            world.vocabulary.record_exit(b"kk get pods", 0, 1);
        }
        let hint = world.suggest("kk get pods", 127, b"/");
        assert_eq!(hint.len(), 1, "{hint:?}");
        assert!(
            hint[0].text_only && hint[0].message.contains("worked 5 times before"),
            "{}",
            hint[0].message
        );
        // On PATH it is found, so a 127 there is something else: no note.
        world.path = PathIndex::from_names(vec![b"kk".to_vec()]);
        assert!(world
            .suggest("kk get pods", 127, b"/")
            .iter()
            .all(|c| !c.message.contains("worked")));
    }

    #[test]
    fn silence_covers_success_signals_answers_and_full_screen_programs() {
        let world = World::new();
        let quiet = [
            ("git status", 0),
            ("sleep 600", 130),
            ("yes | head", 141),
            ("grep -rn FIXME src", 1),
            ("rg TODO", 1),
            ("diff a b", 1),
            ("test -f x", 1),
            ("[ -f x ]", 1),
            ("git diff --quiet", 1),
            ("git diff --exit-code HEAD", 1),
            ("vim notes", 1),
            ("less log", 2),
            ("fzf", 1),
            ("", 1),
            ("unknownprogram --flag", 1),
        ];
        for (command, exit_status) in quiet {
            assert!(
                !eligible(command.as_bytes(), exit_status, &world.vocabulary),
                "{command} {exit_status}"
            );
        }
        for (command, exit_status) in [
            ("gti status", 127),
            ("./deploy.sh", 126),
            ("git stauts", 1),
            ("grep -rn FIXME src", 2),
            ("git diff", 1),
            ("cat x | cargo biuld", 101),
        ] {
            assert!(
                eligible(command.as_bytes(), exit_status, &world.vocabulary),
                "{command} {exit_status}"
            );
        }
        assert!(!eligible(&[b'x'; MAX_COMMAND + 1], 127, &world.vocabulary));
    }

    #[test]
    fn a_command_that_usually_fails_is_silent() {
        let mut world = World::new();
        for _ in 0..4 {
            world.vocabulary.record(b"make test", false);
        }
        assert!(!eligible(b"make test", 2, &world.vocabulary));
        assert!(eligible(b"make tset", 2, &world.vocabulary));
    }

    #[test]
    fn not_found_prefers_programs_that_worked_then_path() {
        let world = World::new();
        assert_eq!(world.fixes("gti status", 127, b"/"), ["git status"]);
        assert_eq!(world.fixes("gerp -rn x .", 127, b"/"), ["grep -rn x ."]);
        let hint = &world.suggest("gti status", 127, b"/")[0];
        assert_eq!(
            (hint.message.as_str(), hint.source),
            ("did you mean git status?", Source::Rule)
        );
        // One letter is too little to call a typo.
        assert!(world.fixes("k get pods", 127, b"/").is_empty());
        // A pipeline hides which word was not found.
        assert!(world.fixes("cat x | gerp y", 127, b"/").is_empty());
    }

    #[test]
    fn not_installed_names_the_formula_only_when_nothing_is_close() {
        let mut world = World::new();
        let home = probe::scratch("engine-brew");
        let api = home.join(if cfg!(target_os = "macos") {
            "Library/Caches/Homebrew/api/internal"
        } else {
            ".cache/Homebrew/api/internal"
        });
        std::fs::create_dir_all(&api).unwrap();
        std::fs::write(api.join("executables.txt"), "jq:jq\nripgrep:rip\n").unwrap();
        world.home = Some(home.clone());
        if std::env::var_os("HOMEBREW_CACHE").is_none() {
            let hints = world.suggest("rip TODO", 127, b"/");
            assert_eq!(hints.len(), 1);
            assert!(hints[0].text_only && hints[0].fix.is_empty());
            assert_eq!(
                hints[0].message,
                "rip is not installed; brew install ripgrep"
            );
            // Two letters are too few for a formula note.
            assert!(world.suggest("rg TODO", 127, b"/").is_empty());
            assert!(world.fixes("zzqqxx", 127, b"/").is_empty());
        }
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn not_executable_offers_chmod_or_cd() {
        let world = World::new();
        let root = probe::scratch("engine-126");
        std::fs::create_dir(root.join("tools")).unwrap();
        std::fs::write(root.join("deploy.sh"), "").unwrap();
        std::fs::set_permissions(
            root.join("deploy.sh"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let cwd = root.as_os_str().as_bytes();
        assert_eq!(
            world.fixes("./deploy.sh staging", 126, cwd),
            ["chmod +x ./deploy.sh && ./deploy.sh staging"]
        );
        let directory = &world.suggest("./tools", 126, cwd)[0];
        assert_eq!(directory.fix, b"cd ./tools");
        assert_eq!(directory.message, "./tools is a directory");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corrections_answer_the_exact_failure_and_keep_destructive_fixes_one_key() {
        let mut world = World::new();
        world.corrections.add(b"make tset", b"make test", 2, 9);
        world.corrections.add(b"make cleann", b"rm -rf build", 1, 9);
        world.vocabulary.record(b"rm -rf build", true);
        let hint = &world.suggest("make tset", 2, b"/")[0];
        assert_eq!(
            (hint.fix.as_slice(), hint.source),
            (b"make test".as_slice(), Source::Pairs)
        );
        assert_eq!(hint.source.label(), "your history");
        let own = &world.suggest("make cleann", 2, b"/")[0];
        assert!(!own.text_only);
    }

    #[test]
    fn token_fixes_cover_subcommand_flag_path_and_branch() {
        let world = World::new();
        assert_eq!(world.fixes("git stauts", 1, b"/"), ["git status"]);
        // Three prefixes, but `status` clearly leads (9 against 3).
        assert_eq!(world.fixes("git sta", 1, b"/"), ["git status"]);
        let flag = &world.suggest("cargo build --relase", 1, b"/")[0];
        assert_eq!(flag.fix, b"cargo build --release");
        assert_eq!(
            (flag.message.as_str(), flag.source.label()),
            ("did you mean --release?", "your history")
        );

        let root = probe::scratch("engine-tokens");
        std::fs::create_dir_all(root.join("src/components")).unwrap();
        std::fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
        std::fs::write(root.join(".git/refs/heads/main"), "0\n").unwrap();
        let cwd = root.as_os_str().as_bytes();
        let path = &world.suggest("cd src/compnents", 1, cwd)[0];
        assert_eq!(path.fix, b"cd src/components");
        assert_eq!(
            (path.message.as_str(), path.source.label()),
            ("did you mean src/components?", "files")
        );
        let branch = &world.suggest("git checkout mian", 1, cwd)[0];
        assert_eq!(branch.fix, b"git checkout main");
        assert_eq!(
            (branch.message.as_str(), branch.source.label()),
            ("did you mean main?", "git refs")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn destructive_and_root_fixes_are_text_only_and_alone() {
        let world = World::new();
        let root = probe::scratch("engine-rm");
        std::fs::create_dir(root.join("build")).unwrap();
        let mut world = world;
        world.vocabulary.record(b"rm -rf build", true);
        let hints = world.suggest("rm -rf ./biuld", 1, root.as_os_str().as_bytes());
        assert_eq!(hints.len(), 1);
        assert!(hints[0].text_only);
        assert_eq!(hints[0].fix, b"rm -rf ./build");
        assert_eq!(hints[0].message, "did you mean rm -rf ./build?");
        for fix in [
            "sudo cat /etc/sudoers",
            "git reset --hard origin/main",
            "git push --force",
            "git push --force-with-lease=main",
            "dd if=a of=b",
            "echo x >| file",
        ] {
            assert!(destructive(fix.as_bytes()), "{fix}");
        }
        assert!(!destructive(b"git push origin main"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn learned_fixes_answer_before_token_fixes_and_demoted_ones_never_show() {
        let mut world = World::new();
        world
            .learned
            .shown(b"git stauts", 1, b"git stash", Source::History, 1);
        world
            .learned
            .applied(b"git stauts", 1, b"git stash", 1, true, 2);
        world
            .learned
            .applied(b"git stauts", 1, b"git stash", 2, true, 3);
        let hint = &world.suggest("git stauts", 1, b"/")[0];
        assert_eq!(
            (hint.fix.as_slice(), hint.source.label()),
            (b"git stash".as_slice(), "learned")
        );

        world
            .learned
            .shown(b"gti status", 127, b"git status", Source::Rule, 1);
        world
            .learned
            .applied(b"gti status", 127, b"git status", 1, false, 2);
        assert_eq!(
            world
                .learned
                .get(b"gti status", 127, b"git status")
                .unwrap()
                .state,
            State::Demoted
        );
        assert!(world.fixes("gti status", 127, b"/").is_empty());
    }

    #[test]
    fn a_fix_whose_first_word_never_ran_is_not_shown() {
        let mut world = World::new();
        world
            .corrections
            .add(b"make tset | tee log", b"maek test | tee log", 1, 9);
        assert!(world.fixes("make tset | tee log", 2, b"/").is_empty());
        world
            .corrections
            .add(b"make tset | tee log", b"make test | tee log", 1, 9);
        assert_eq!(
            world.fixes("make tset | tee log", 2, b"/"),
            ["make test | tee log"]
        );
    }

    #[test]
    fn a_program_that_is_on_path_or_a_shell_word_is_never_a_typo() {
        let mut world = World::new();
        world.path = PathIndex::from_names(vec![b"sh".to_vec(), b"ssh".to_vec()]);
        // `ssh` is found on PATH, so `sh` is not a correction of it.
        assert!(world.fixes("ssh host", 127, b"/").is_empty());
        // A shell word is never offered in place of a typo.
        world.path = PathIndex::from_names(vec![b"sourc".to_vec()]);
        assert!(world.fixes("source venv", 127, b"/").is_empty());
    }

    #[test]
    fn a_known_subcommand_is_never_replaced_and_a_young_program_is_not_guessed() {
        let mut world = World::new();
        world.vocabulary.record(b"git push origin main", true);
        assert!(world.fixes("git push", 1, b"/").is_empty());
        // `make` has run fewer than five times successfully: no subcommand guess.
        assert!(world.fixes("make tset", 2, b"/").is_empty());
    }

    #[test]
    fn only_a_missing_path_like_word_is_repaired() {
        let world = World::new();
        let root = probe::scratch("engine-paths");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("hugo-theme")).unwrap();
        let cwd = root.as_os_str().as_bytes();
        // No slash, dot or tilde, and not an argument of cd: never a path.
        assert!(world.fixes("task wait:", 1, cwd).is_empty());
        // An existing path is never touched.
        assert!(world.fixes("ls hugo-theme/", 1, cwd).is_empty());
        // A missing one is repaired; cd's first argument counts without a slash.
        assert_eq!(world.fixes("cd srcx", 1, cwd), ["cd src"]);
        assert_eq!(world.fixes("ls srcx/", 1, cwd), ["ls src/"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_local_executable_runs_as_dot_slash_before_any_typo() {
        let world = World::new();
        let root = probe::scratch("engine-local");
        std::fs::write(root.join("neovide"), "").unwrap();
        std::fs::set_permissions(root.join("neovide"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let cwd = root.as_os_str().as_bytes();
        let hint = &world.suggest("neovide notes", 127, cwd)[0];
        assert_eq!(hint.fix, b"./neovide notes");
        assert_eq!(
            (hint.message.as_str(), hint.source),
            ("did you mean ./neovide?", Source::Files)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn one_quoted_string_is_unquoted_only_when_its_program_is_known() {
        let mut world = World::new();
        world.path = PathIndex::from_names(vec![b"qux".to_vec()]);
        assert_eq!(
            world.fixes("\"qux work --wait\"", 127, b"/"),
            ["qux work --wait"]
        );
        assert!(world.fixes("\"nope work\"", 127, b"/").is_empty());
        // A fix that splits a quote pair is never offered.
        assert!(quotes_kept(b"git status", b"gti status"));
        assert!(!quotes_kept(b"echo \"a", b"echo \"a\""));
    }

    #[test]
    fn a_list_fixes_only_its_first_unknown_program() {
        let mut world = World::new();
        for _ in 0..3 {
            world.vocabulary.record(b"auth login", true);
        }
        assert_eq!(
            world.fixes("uth && ssh_desktop", 127, b"/"),
            ["auth && ssh_desktop"]
        );
        assert_eq!(
            world.fixes("git status && uth", 127, b"/"),
            ["git status && auth"]
        );
    }

    /// A world where `git fetch` and `git merge` have worked.
    fn git_world() -> World {
        let mut world = World::new();
        for command in ["git fetch origin", "git merge main"] {
            for _ in 0..3 {
                world.vocabulary.record(command.as_bytes(), true);
            }
        }
        world
    }

    #[test]
    fn a_subcommand_typo_is_fixed_in_the_one_part_of_a_list_that_has_it() {
        let world = git_world();
        let hints = world.suggest("git fetch origin && git mrge --ff origin/main", 1, b"/");
        assert_eq!(hints.len(), 1);
        assert_eq!(
            hints[0].fix,
            b"git fetch origin && git merge --ff origin/main"
        );
        assert_eq!(hints[0].source, Source::History);
        assert_eq!(
            world.fixes("git mrge main ; git fetch origin", 1, b"/"),
            ["git merge main ; git fetch origin"]
        );
        // Any failure status: 2 as well.
        assert_eq!(
            world.fixes("git fetch origin && git mrge main", 2, b"/"),
            ["git fetch origin && git merge main"]
        );
    }

    #[test]
    fn in_a_pipe_only_the_last_part_may_answer() {
        let world = git_world();
        assert_eq!(
            world.fixes("cat notes | git mrge main", 1, b"/"),
            ["cat notes | git merge main"]
        );
        assert!(world.fixes("git mrge main | cat", 1, b"/").is_empty());
        assert!(world
            .fixes("git mrge main | cat | tee log", 1, b"/")
            .is_empty());
        // `||` lets the other side run only on failure: neither side answers.
        assert!(world.fixes("git mrge main || echo no", 1, b"/").is_empty());
        assert!(world.fixes("echo no || git mrge main", 1, b"/").is_empty());
    }

    #[test]
    fn two_parts_answering_is_a_guess_and_so_nothing() {
        let world = git_world();
        assert!(world
            .fixes("git mrge main && git stauts", 1, b"/")
            .is_empty());
        // One wrong part and one right part answers: the right part says nothing.
        assert_eq!(
            world.fixes("git status && git stauts", 1, b"/"),
            ["git status && git status"]
        );
    }

    #[test]
    fn a_list_with_quotes_or_a_substitution_is_left_alone() {
        let world = git_world();
        assert!(world
            .fixes("git fetch origin && git mrge \"x y\"", 1, b"/")
            .is_empty());
        assert!(world
            .fixes("git fetch $(echo o) && git mrge x", 1, b"/")
            .is_empty());
        // A known subcommand in a list is never replaced.
        assert!(world
            .fixes("git fetch origin && git merge x", 1, b"/")
            .is_empty());
        // Nor is a young program guessed at.
        assert!(world.fixes("make tset && make test", 1, b"/").is_empty());
    }

    /// `git` has run only twice, so the subcommand rung holds back; the user has
    /// corrected `git mrge main` by hand in the given sessions.
    fn young_git(sessions: &[u64]) -> World {
        let mut world = World {
            path: PathIndex::from_names(vec![b"git".to_vec()]),
            ..Default::default()
        };
        for command in ["git status", "git status"] {
            world.vocabulary.record(command.as_bytes(), true);
        }
        for (at, session) in sessions.iter().enumerate() {
            world.corrections.teach(
                b"git mrge main",
                b"git merge main",
                1,
                100 + at as i64,
                *session,
            );
        }
        world
    }

    #[test]
    fn two_hand_corrections_in_distinct_sessions_teach_a_word_that_the_subcommand_rung_would_not() {
        let world = young_git(&[1, 2]);
        assert!(world.vocabulary.worked(b"git") < SUBCOMMAND_MIN_RUNS);
        let hints = world.suggest("git mrge --ff origin/main", 1, b"/");
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].fix, b"git merge --ff origin/main");
        assert_eq!(hints[0].source, Source::Word);
        assert_eq!(hints[0].source.label(), "your history");
        // And inside a list, in the one part that has it.
        assert_eq!(
            world.fixes("git status && git mrge --ff x", 1, b"/"),
            ["git status && git merge --ff x"]
        );
        // The same session twice is one voice: not enough for a word some vocabulary knows.
        let mut once = young_git(&[1, 1]);
        once.vocabulary.record(b"mrge deploy", true);
        assert!(once.fixes("git mrge --ff origin/main", 1, b"/").is_empty());
    }

    #[test]
    fn one_correction_admits_a_word_only_when_no_vocabulary_knows_it() {
        let world = young_git(&[1]);
        assert_eq!(
            world.fixes("git mrge --ff x", 1, b"/"),
            ["git merge --ff x"]
        );
        let mut known = young_git(&[1]);
        known.vocabulary.record(b"mrge deploy", true);
        assert!(known.fixes("git mrge --ff x", 1, b"/").is_empty());
        // A second session admits it anyway.
        known
            .corrections
            .teach(b"git mrge x", b"git merge x", 1, 200, 2);
        assert_eq!(
            known.fixes("git mrge --ff x", 1, b"/"),
            ["git merge --ff x"]
        );
    }

    #[test]
    fn a_word_that_has_worked_in_its_role_is_never_replaced() {
        let mut world = young_git(&[1, 2]);
        world.vocabulary.record(b"git mrge main", true);
        assert!(world.fixes("git mrge --ff x", 1, b"/").is_empty());
        // Another program's `mrge` is a different key.
        world
            .corrections
            .teach(b"hg mrge x", b"hg merge x", 1, 100, 1);
        world
            .corrections
            .teach(b"hg mrge y", b"hg merge y", 1, 101, 2);
        world.vocabulary.record(b"hg status", true);
        assert_eq!(world.fixes("hg mrge z", 1, b"/"), ["hg merge z"]);
    }

    #[test]
    fn a_plain_argument_teaches_nothing_and_two_answering_parts_say_nothing() {
        let mut world = young_git(&[1, 2]);
        world
            .corrections
            .teach(b"git checkout mian", b"git checkout main", 1, 100, 1);
        world
            .corrections
            .teach(b"git checkout mian", b"git checkout main", 1, 101, 2);
        assert!(world.corrections.rewrites.len() == 1);
        assert!(world.fixes("git checkout mian --force", 1, b"/").is_empty());
        assert!(world.fixes("git mrge a && git mrge b", 1, b"/").is_empty());
    }

    #[test]
    fn rival_answers_need_a_clear_lead_and_a_program_word_only_fits_127() {
        let mut world = young_git(&[1, 2]);
        for (to, session) in [("mege", 3), ("mege", 4)] {
            world.corrections.teach(
                b"git mrge a",
                format!("git {to} a").as_bytes(),
                1,
                300,
                session,
            );
        }
        // merge 2, mege 2: a tie says nothing.
        world.vocabulary.record(b"git mege", false);
        assert!(world.fixes("git mrge x", 1, b"/").is_empty());
        for session in [5, 6] {
            world
                .corrections
                .teach(b"git mrge a", b"git merge a", 1, 400, session);
        }
        assert_eq!(world.fixes("git mrge x", 1, b"/"), ["git merge x"]);
        // A program word is a fix only when the program was not found.
        let mut tool = World {
            path: PathIndex::from_names(vec![b"kubectl".to_vec()]),
            ..Default::default()
        };
        tool.vocabulary.record(b"kubectl get pods", true);
        tool.corrections
            .teach(b"kubctl get a", b"kubectl get a", 1, 1, 1);
        tool.corrections
            .teach(b"kubctl get b", b"kubectl get b", 1, 2, 2);
        assert_eq!(
            tool.fixes("kubctl get pods", 127, b"/"),
            ["kubectl get pods"]
        );
        assert!(tool.fixes("kubctl get pods", 1, b"/").is_empty());
    }

    fn seeded_world(words: &[&str]) -> World {
        let mut world = World::default();
        world.vocabulary.record(b"git status", true);
        world.path = PathIndex::from_names(vec![b"git".to_vec()]);
        world.seed = Seed::of(&[("git", words)]);
        world
    }

    #[test]
    fn a_seeded_word_is_offered_alone_and_labelled_man() {
        let world = seeded_world(&["merge", "rebase"]);
        let hints = world.suggest("git mrge --ff x", 1, b"/");
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].fix, b"git merge --ff x");
        assert_eq!(
            (hints[0].source, hints[0].source.label()),
            (Source::Man, "man")
        );
        // Two seeded words as close: no answer.
        assert!(seeded_world(&["merge", "mirge"])
            .fixes("git mrge x", 1, b"/")
            .is_empty());
        // In a list, in the one part that has it.
        assert_eq!(
            world.fixes("git status && git mrge x", 1, b"/"),
            ["git status && git merge x"]
        );
    }

    #[test]
    fn a_seeded_word_is_never_replaced_and_a_young_unseeded_program_is_not_guessed() {
        let world = seeded_world(&["merge", "mrg"]);
        assert!(world.fixes("git mrg x", 1, b"/").is_empty());
        // One run is enough for a program the seed lists; none seeded, five are needed.
        let mut plain = World::default();
        plain.vocabulary.record(b"make test", true);
        plain.path = PathIndex::from_names(vec![b"make".to_vec()]);
        assert!(plain.fixes("make tset", 2, b"/").is_empty());
        plain.seed = Seed::of(&[("make", &["test"])]);
        assert_eq!(plain.fixes("make tset", 2, b"/"), ["make test"]);
    }

    #[test]
    fn a_personal_answer_outranks_the_seed() {
        let mut world = seeded_world(&["merge", "stats"]);
        for _ in 0..3 {
            world.vocabulary.record(b"git status", true);
        }
        let hints = world.suggest("git stauts", 1, b"/");
        assert_eq!(
            (hints[0].fix.as_slice(), hints[0].source),
            (&b"git status"[..], Source::History)
        );
    }

    #[test]
    fn a_corrected_typo_is_not_a_program() {
        // `fnordd` ran fine 20 times (zsh corrected it) and exited 127 three times.
        let mut world = World::default();
        for _ in 0..20 {
            world.vocabulary.record_exit(b"fnordd run", 0, 1);
        }
        for _ in 0..3 {
            world.vocabulary.record_exit(b"fnordd run", 127, 1);
        }
        // Not known: it is nothing to fix a typo into, nor to leave alone.
        assert!(!known_program(b"fnordd", &world.evidence_for_test()));
        assert!(world.fixes("fnord run", 127, b"/").is_empty());
        // On PATH, or listed by the seed, it is a program after all.
        world.path = PathIndex::from_names(vec![b"fnordd".to_vec()]);
        assert_eq!(world.fixes("fnord run", 127, b"/"), ["fnordd run"]);
        let mut seeded = World::default();
        seeded.vocabulary.record_exit(b"fnordd run", 0, 1);
        seeded.vocabulary.record_exit(b"fnordd run", 127, 1);
        seeded.seed = Seed::of(&[("fnordd", &["run"])]);
        assert_eq!(seeded.fixes("fnord run", 127, b"/"), ["fnordd run"]);
        // Lenient on the failing side: `fnordd` has worked, so it may be an alias.
        let mut alias = World::default();
        for _ in 0..20 {
            alias.vocabulary.record_exit(b"fnordd run", 0, 1);
        }
        alias.vocabulary.record_exit(b"fnordd run", 127, 1);
        // One 127 in twenty runs is a real program: a fix may target it.
        assert!(known_program(b"fnordd", &alias.evidence_for_test()));
        let mut alias = World::default();
        for _ in 0..20 {
            alias.vocabulary.record_exit(b"fnordd run", 0, 1);
        }
        for _ in 0..3 {
            alias.vocabulary.record_exit(b"fnordd run", 127, 1);
        }
        alias.path = PathIndex::from_names(vec![b"fnordx".to_vec()]);
        assert!(has_run_or_known(b"fnordd", &alias.evidence_for_test()));
        assert!(alias.fixes("fnordd run", 127, b"/").is_empty());
        // Strict on the target side: a typo of `fnordd` is fixed into `fnordx`, never `fnordd`.
        assert_eq!(alias.fixes("fnord run", 127, b"/"), ["fnordx run"]);
        // A program installed later has its 127s before its first success: a real target.
        let mut early = World::default();
        early.vocabulary.record_exit(b"quuxx go", 127, 1);
        for _ in 0..5 {
            early.vocabulary.record_exit(b"quuxx go", 0, 2);
        }
        assert_eq!(early.fixes("quux go", 127, b"/"), ["quuxx go"]);
        // A word whose 127s come after it worked is a corrected typo.
        let mut late = World::default();
        late.vocabulary.record_exit(b"quuxx go", 0, 2);
        for _ in 0..3 {
            late.vocabulary.record_exit(b"quuxx go", 127, 3);
        }
        assert!(late.fixes("quux go", 127, b"/").is_empty());
        // A program that never exited 127 stays known.
        let mut plain = World::default();
        plain.vocabulary.record_exit(b"zorkk go", 0, 1);
        assert_eq!(plain.fixes("zork go", 127, b"/"), ["zorkk go"]);
    }

    #[test]
    fn a_wrapped_program_nothing_knows_is_a_typo_at_any_status_and_the_fix_is_text_only() {
        let world = World::new();
        for (command, status) in [("sudo -u root gti", 1), ("sudo gti status", 1)] {
            assert!(eligible(command.as_bytes(), status, &world.vocabulary));
            let found = world.suggest(command, status, b"/");
            let fixes: Vec<String> = found
                .iter()
                .map(|candidate| String::from_utf8(candidate.fix.clone()).unwrap())
                .collect();
            assert_eq!(
                fixes,
                [command.replace("gti", "git")],
                "the precommand stays byte for byte"
            );
            // sudo is destructive: shown as text, never a key.
            assert!(found[0].text_only);
            assert_eq!(found[0].message, format!("did you mean {}?", fixes[0]));
        }
        // Not widened for the unwrapped: a plain failure of exit 1 is no typo.
        assert!(world.fixes("gti status", 1, b"/").is_empty());
        // Nested wrappers keep every word of the prefix.
        assert_eq!(
            world.fixes("sudo env FOO=1 nice -n 5 gti status", 1, b"/"),
            ["sudo env FOO=1 nice -n 5 git status"]
        );
        // A word the machine knows is not a typo.
        assert!(world.fixes("sudo -u root git status", 1, b"/").is_empty());
    }

    #[test]
    fn nothing_is_judged_when_the_rule_finds_no_program() {
        let world = World::new();
        for command in ["sudo -l", "sudo -Q gti", "sudo -Eu root gti", "env", "sudo"] {
            assert!(
                !eligible(command.as_bytes(), 1, &world.vocabulary),
                "{command}"
            );
            assert!(world.fixes(command, 1, b"/").is_empty(), "{command}");
        }
        // xargs is the program, as before: it is not a wrapper.
        assert!(world.fixes("xargs gti", 1, b"/").is_empty());
        assert!(world
            .fixes("xargs gti", 127, b"/")
            .iter()
            .all(|fix| fix.ends_with(" gti")));
    }

    #[test]
    fn the_program_behind_a_precommand_is_held_to_its_own_silences() {
        let world = World::new();
        for command in ["sudo vim notes", "sudo -u root grep x y", "time grep x y"] {
            assert!(
                !eligible(command.as_bytes(), 1, &world.vocabulary),
                "{command}"
            );
        }
        // A subcommand typo behind sudo is fixed in its place, as unwrapped.
        assert_eq!(world.fixes("sudo git stauts", 1, b"/"), ["sudo git status"]);
        // A wrapped rm is destructive too.
        assert!(destructive(b"env rm -rf x") && destructive(b"timeout 5 dd if=a"));
        assert!(!destructive(b"env git status"));
    }

    #[test]
    fn a_typo_of_a_precommand_is_fixed_by_its_runs() {
        let mut world = World::new();
        for _ in 0..4 {
            world.vocabulary.record(b"sudo -u root ls", true);
        }
        world.vocabulary.record(b"timeout 5 make test", true);
        assert_eq!(world.fixes("sduo ls", 127, b"/"), ["sudo ls"]);
        assert_eq!(world.fixes("tiemout 5 make", 127, b"/"), ["timeout 5 make"]);
    }

    #[test]
    fn behind_a_precommand_that_execs_a_file_only_a_file_on_path_is_a_target() {
        let mut world = World::new();
        for _ in 0..3 {
            world.vocabulary.record(b"zorkk go", true);
        }
        // History knows `zorkk` (an alias or function, say): fine alone, no target behind sudo.
        assert_eq!(world.fixes("zork go", 127, b"/"), ["zorkk go"]);
        for exec in ["sudo", "doas", "env", "nice", "timeout 5", "nohup", "exec"] {
            let command = format!("{exec} zork go");
            assert!(world.fixes(&command, 1, b"/").is_empty(), "{command}");
        }
        assert!(world.fixes("ls && sudo zork go", 127, b"/").is_empty());
        // zsh's own precommands keep the rule.
        for own in ["time", "command", "noglob", "nocorrect", "builtin"] {
            let command = format!("{own} zork go");
            assert_eq!(
                world.fixes(&command, 1, b"/"),
                [format!("{own} zorkk go")],
                "{command}"
            );
        }
        // The same name on PATH is a target.
        world.path =
            PathIndex::from_names(vec![b"git".to_vec(), b"ls".to_vec(), b"zorkk".to_vec()]);
        assert_eq!(world.fixes("sudo zork go", 1, b"/"), ["sudo zorkk go"]);
        assert_eq!(
            world.fixes("ls && sudo zork go", 127, b"/"),
            ["ls && sudo zorkk go"]
        );
    }

    #[test]
    fn behind_a_precommand_a_program_on_path_keeps_the_weight_of_its_history() {
        let mut world = World::new();
        for _ in 0..5 {
            world.vocabulary.record(b"zorkk go", true);
        }
        // Two PATH names one edit from the typo: only history tells them apart.
        world.path = PathIndex::from_names(vec![b"zorkk".to_vec(), b"zorrk".to_vec()]);
        assert_eq!(world.fixes("zorrkk go", 127, b"/"), ["zorkk go"]);
        assert_eq!(
            world.fixes("nice -n 5 zorrkk go", 1, b"/"),
            ["nice -n 5 zorkk go"]
        );
        assert_eq!(world.fixes("env zorrkk go", 127, b"/"), ["env zorkk go"]);
    }
}
