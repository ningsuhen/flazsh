//! What has worked before: programs, their subcommands and their long flags,
//! learned from finished runs. Bounded, so a long-lived daemon stays flat.

use crate::outcomes::Role;
use crate::text::{real_program, simple, tokens, MAX_WORD};
use std::collections::HashMap;

/// A word needs this many successes before a thin tenth of 127s marks it a corrected typo:
/// a young program fails often and is no typo.
const CORRECTED_MIN_OK: u32 = 15;
const MAX_PROGRAMS: usize = 4096;
const MAX_SUBCOMMANDS: usize = 256;
const MAX_FLAGS: usize = 64;

/// Programs whose first argument is a file or a directory, never a subcommand.
const FILE_PROGRAMS: &[&str] = &[
    ".", "bat", "cat", "cd", "chmod", "chown", "code", "cp", "du", "echo", "file", "head", "less",
    "ln", "ls", "mkdir", "more", "mv", "nano", "nvim", "open", "rm", "rmdir", "source", "stat",
    "tail", "touch", "vi", "vim", "wc",
];

#[derive(Debug, Default)]
struct Counts {
    ok: u32,
    fail: u32,
    /// Runs that exited 127: the shell did not find the program.
    lost: u32,
    /// History time (ms) of the newest run folded in; 0 when unknown.
    last_seen: i64,
    /// When it first exited 0, and when it last exited 127; 0 when unknown.
    first_ok: i64,
    last_lost: i64,
}

/// One word of the vocabulary as it is stored: a program, a subcommand of one, or
/// a long flag of one (with its subcommand, empty for the program's own flags).
/// A flag keeps no counts: it is there because it worked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordRow {
    /// The program the word belongs to.
    pub program: Box<[u8]>,
    /// Whether the word is a program, a subcommand or a flag.
    pub role: Role,
    /// The subcommand a flag belongs to; empty otherwise.
    pub context: Box<[u8]>,
    /// The program, subcommand or flag text.
    pub word: Box<[u8]>,
    /// Runs that exited 0.
    pub worked: u32,
    /// Runs that exited non-zero other than 127.
    pub failed: u32,
    /// Runs that exited 127: the shell did not find the program.
    pub lost: u32,
    /// History time of the newest run, in unix ms; 0 when unknown.
    pub last_seen: i64,
    /// Unix ms of the first exit 0; 0 when unknown.
    pub first_ok: i64,
    /// Unix ms of the last exit 127; 0 when unknown.
    pub last_lost: i64,
}

#[derive(Debug, Default)]
struct Subcommand {
    name: Box<[u8]>,
    counts: Counts,
    flags: Vec<Box<[u8]>>,
}

#[derive(Debug, Default)]
struct Program {
    counts: Counts,
    flags: Vec<Box<[u8]>>,
    subcommands: Vec<Subcommand>,
}

/// Programs the user has run, with their subcommands, flags and outcome counts.
#[derive(Debug, Default)]
pub struct Vocabulary {
    programs: HashMap<Box<[u8]>, Program>,
}

/// The program, its subcommand if it has one, and its long flags.
pub struct Shape<'a> {
    /// The precommand it runs through, if any: a program that ran, with no words of its own.
    pub wrapper: Option<&'a [u8]>,
    /// The program word.
    pub program: &'a [u8],
    /// The subcommand, if the program has one.
    pub subcommand: Option<&'a [u8]>,
    /// The long flags, by name.
    pub flags: Vec<&'a [u8]>,
}

fn word(text: &[u8]) -> bool {
    !text.is_empty()
        && text.len() <= 32
        && text[0].is_ascii_alphanumeric()
        && text
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.'))
}

/// The name of a long flag: `--release` from `--release` or `--release=x`.
pub fn flag_name(text: &[u8]) -> Option<&[u8]> {
    let name = text.split(|byte| *byte == b'=').next()?;
    (name.len() >= 4 && name.len() <= MAX_WORD && name.starts_with(b"--")).then_some(name)
}

/// Whether the program takes file arguments.
pub fn takes_files(program: &[u8]) -> bool {
    FILE_PROGRAMS.iter().any(|name| name.as_bytes() == program)
}

/// Split a simple command into its program, subcommand and flags; `None` for anything else.
pub fn shape(command: &[u8]) -> Option<Shape<'_>> {
    if !simple(command) {
        return None;
    }
    // The program a precommand runs, not the precommand: `sudo git status` is git's.
    let found = real_program(tokens(command))?;
    let wrapper = tokens(command)
        .next()
        .filter(|first| first.start != found.start)
        .map(|first| first.text)
        .filter(|name| name.len() <= MAX_WORD && word(name));
    let program = Some(found.text).filter(|name| name.len() <= MAX_WORD)?;
    let rest: Vec<&[u8]> = tokens(&command[found.start + found.text.len()..])
        .map(|token| token.text)
        .collect();
    let subcommand = rest
        .first()
        .copied()
        .filter(|text| word(text) && !takes_files(program));
    Some(Shape {
        wrapper,
        program,
        subcommand,
        flags: rest.iter().filter_map(|text| flag_name(text)).collect(),
    })
}

fn remember(flags: &mut Vec<Box<[u8]>>, seen: &[&[u8]]) {
    for flag in seen {
        if flags.len() < MAX_FLAGS && !flags.iter().any(|known| known.as_ref() == *flag) {
            flags.push((*flag).into());
        }
    }
}

impl Vocabulary {
    /// Fold one finished run in. Only successes add words; a failure only counts
    /// against a program or subcommand already known.
    pub fn record(&mut self, command: &[u8], ok: bool) {
        self.fold(command, ok, false, 0);
    }

    /// `record` for a finished run, with its exit status and when it ended: a 127
    /// is counted apart, since the shell may have run a corrected command instead.
    pub fn record_exit(&mut self, command: &[u8], status: i32, when: i64) {
        self.fold(command, status == 0, status == 127, when);
    }

    /// Count one run of a program; `None` when it is not (and may not become) a known one.
    fn count(&mut self, name: &[u8], ok: bool, lost: bool, when: i64) -> Option<&mut Program> {
        if !self.programs.contains_key(name) {
            // A program the shell did not find is remembered as lost, never as worked:
            // that is how a typo that CORRECT ran anyway is told from a program.
            if (!ok && !lost) || self.programs.len() >= MAX_PROGRAMS {
                return None;
            }
            self.programs.insert(name.into(), Program::default());
        }
        let program = self.programs.get_mut(name)?;
        let counts = &mut program.counts;
        counts.last_seen = counts.last_seen.max(when);
        if ok {
            counts.ok = counts.ok.saturating_add(1);
            if counts.first_ok == 0 {
                counts.first_ok = when;
            }
        } else {
            // Not-found runs before the first success are not the command failing.
            if counts.ok > 0 || !lost {
                counts.fail = counts.fail.saturating_add(1);
            }
            counts.lost = counts.lost.saturating_add(u32::from(lost));
            if lost {
                counts.last_lost = counts.last_lost.max(when);
            }
        }
        Some(program)
    }

    fn fold(&mut self, command: &[u8], ok: bool, lost: bool, when: i64) {
        let Some(shape) = shape(command) else {
            return;
        };
        // A precommand ran too (`sudo`): it counts as a program, with no words of its own.
        if let Some(wrapper) = shape.wrapper {
            self.count(wrapper, ok, lost, when);
        }
        let Some(program) = self.count(shape.program, ok, lost, when) else {
            return;
        };
        let Some(name) = shape.subcommand else {
            if ok {
                remember(&mut program.flags, &shape.flags);
            }
            return;
        };
        let known = program
            .subcommands
            .iter()
            .position(|known| known.name.as_ref() == name);
        let at = match known {
            Some(at) => at,
            None if ok && program.subcommands.len() < MAX_SUBCOMMANDS => {
                program.subcommands.push(Subcommand {
                    name: name.into(),
                    ..Default::default()
                });
                program.subcommands.len() - 1
            }
            None => return,
        };
        let subcommand = &mut program.subcommands[at];
        subcommand.counts.last_seen = subcommand.counts.last_seen.max(when);
        if ok {
            subcommand.counts.ok = subcommand.counts.ok.saturating_add(1);
            remember(&mut subcommand.flags, &shape.flags);
        } else {
            subcommand.counts.fail = subcommand.counts.fail.saturating_add(1);
        }
    }

    /// How often a run of this program was not found by the shell.
    pub fn lost(&self, program: &[u8]) -> u32 {
        self.programs
            .get(program)
            .map_or(0, |program| program.counts.lost)
    }

    /// zsh's CORRECT ran a corrected command and history kept the typo: the word
    /// exited 127 as often as 0, or (with 15 or more successes) one time in ten, and
    /// did so after it had already worked. A real program installed later has all its
    /// 127s before its first success; one that fails now and then stays far below
    /// the ratio.
    pub fn corrected(&self, program: &[u8]) -> bool {
        self.corrected_within(program, 10)
    }

    /// `corrected` with the thin-ratio bar set to one 127 in `one_in` successes.
    /// Hiding a suggestion costs a real command its ghost text, so autosuggestions
    /// ask for more (one in eight) than a hint does.
    pub fn corrected_within(&self, program: &[u8], one_in: u32) -> bool {
        self.programs.get(program).is_some_and(|program| {
            let counts = &program.counts;
            counts.lost > 0
                && counts.last_lost >= counts.first_ok
                && (counts.lost >= counts.ok
                    || (counts.ok >= CORRECTED_MIN_OK
                        && counts.lost.saturating_mul(one_in) >= counts.ok))
        })
    }

    /// Every word held, for storing.
    pub fn rows(&self) -> Vec<WordRow> {
        let mut rows = Vec::new();
        for (name, program) in &self.programs {
            let row = |role, context: &[u8], word: &[u8], counts: &Counts| WordRow {
                program: name.clone(),
                role,
                context: context.into(),
                word: word.into(),
                worked: counts.ok,
                failed: counts.fail,
                lost: counts.lost,
                last_seen: counts.last_seen,
                first_ok: counts.first_ok,
                last_lost: counts.last_lost,
            };
            rows.push(row(Role::Program, b"", name, &program.counts));
            for flag in &program.flags {
                rows.push(row(Role::Flag, b"", flag, &Counts::default()));
            }
            for known in &program.subcommands {
                rows.push(row(Role::Subcommand, b"", &known.name, &known.counts));
                for flag in &known.flags {
                    rows.push(row(Role::Flag, &known.name, flag, &Counts::default()));
                }
            }
        }
        rows
    }

    /// Put stored words back, programs and subcommands before the flags they hold.
    /// Bounded as `record` is.
    pub fn restore(&mut self, rows: &[WordRow]) {
        for row in rows.iter().filter(|row| row.role != Role::Flag) {
            self.restore_one(row);
        }
        for row in rows.iter().filter(|row| row.role == Role::Flag) {
            self.restore_one(row);
        }
    }

    fn restore_one(&mut self, row: &WordRow) {
        let counts = Counts {
            ok: row.worked,
            fail: row.failed,
            lost: row.lost,
            last_seen: row.last_seen,
            first_ok: row.first_ok,
            last_lost: row.last_lost,
        };
        if !self.programs.contains_key(&row.program) {
            if self.programs.len() >= MAX_PROGRAMS {
                return;
            }
            self.programs
                .insert(row.program.clone(), Program::default());
        }
        let Some(program) = self.programs.get_mut(&row.program) else {
            return;
        };
        match (row.role, row.context.is_empty()) {
            (Role::Program, _) => program.counts = counts,
            (Role::Subcommand, _) => {
                if let Some(known) = program
                    .subcommands
                    .iter_mut()
                    .find(|known| known.name == row.word)
                {
                    known.counts = counts;
                } else if program.subcommands.len() < MAX_SUBCOMMANDS {
                    program.subcommands.push(Subcommand {
                        name: row.word.clone(),
                        counts,
                        flags: Vec::new(),
                    });
                }
            }
            (Role::Flag, true) => remember(&mut program.flags, &[&row.word]),
            (Role::Flag, false) => {
                if let Some(known) = program
                    .subcommands
                    .iter_mut()
                    .find(|known| known.name == row.context)
                {
                    remember(&mut known.flags, &[&row.word]);
                }
            }
        }
    }

    /// How often this program has succeeded.
    pub fn worked(&self, program: &[u8]) -> u32 {
        self.programs
            .get(program)
            .map_or(0, |program| program.counts.ok)
    }

    /// Programs that have succeeded, each with its success count.
    pub fn programs(&self) -> impl Iterator<Item = (&[u8], u32)> {
        self.programs
            .iter()
            .filter(|(_, program)| program.counts.ok > 0)
            .map(|(name, program)| (name.as_ref(), program.counts.ok))
    }

    /// Subcommands that have succeeded with this program, and how often.
    pub fn subcommands(&self, program: &[u8]) -> impl Iterator<Item = (&[u8], u32)> {
        self.programs
            .get(program)
            .into_iter()
            .flat_map(|program| program.subcommands.iter())
            .map(|known| (known.name.as_ref(), known.counts.ok))
    }

    fn subcommand(&self, program: &[u8], name: &[u8]) -> Option<&Subcommand> {
        self.programs
            .get(program)?
            .subcommands
            .iter()
            .find(|known| known.name.as_ref() == name)
    }

    /// Whether the program has a known subcommand of this name.
    pub fn knows_subcommand(&self, program: &[u8], name: &[u8]) -> bool {
        self.subcommand(program, name).is_some()
    }

    /// Long flags that have succeeded with this program and subcommand.
    pub fn flags(&self, program: &[u8], subcommand: Option<&[u8]>) -> &[Box<[u8]>] {
        match subcommand {
            Some(name) => self
                .subcommand(program, name)
                .map_or(&[], |known| known.flags.as_slice()),
            None => self
                .programs
                .get(program)
                .map_or(&[], |program| program.flags.as_slice()),
        }
    }

    /// The word is one of this program's: a subcommand or a flag it has worked
    /// with, or a program that has worked itself.
    pub fn has_word(&self, program: &[u8], word: &[u8]) -> bool {
        if self.worked(word) > 0 {
            return true;
        }
        let Some(known) = self.programs.get(program) else {
            return false;
        };
        let flag = |flags: &[Box<[u8]>]| flags.iter().any(|flag| flag.as_ref() == word);
        known
            .subcommands
            .iter()
            .any(|sub| sub.name.as_ref() == word || flag(&sub.flags))
            || flag(&known.flags)
    }

    /// A known command that fails at least as often as it works says nothing by failing.
    pub fn usually_fails(&self, program: &[u8], subcommand: Option<&[u8]>) -> bool {
        // An unknown subcommand is likelier a typo than a habit: say nothing of it.
        let counts = match subcommand {
            Some(name) => self.subcommand(program, name).map(|known| &known.counts),
            None => self.programs.get(program).map(|program| &program.counts),
        };
        let Some(counts) = counts else {
            return false;
        };
        counts.ok + counts.fail >= 4 && counts.fail >= counts.ok
    }

    /// Number of programs known.
    pub fn len(&self) -> usize {
        self.programs.len()
    }

    /// Whether no program is known.
    pub fn is_empty(&self) -> bool {
        self.programs.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successes_teach_words_and_failures_never_do() {
        let mut vocabulary = Vocabulary::default();
        vocabulary.record(b"git stauts", false);
        assert_eq!(vocabulary.worked(b"git"), 0);
        vocabulary.record(b"git status", true);
        vocabulary.record(b"git stauts", false);
        vocabulary.record(b"cargo build --release", true);
        vocabulary.record(b"cargo build --relase", false);
        assert!(vocabulary.knows_subcommand(b"git", b"status"));
        assert!(!vocabulary.knows_subcommand(b"git", b"stauts"));
        assert_eq!(
            vocabulary.flags(b"cargo", Some(b"build")),
            [b"--release".to_vec().into_boxed_slice()]
        );
        assert_eq!(vocabulary.worked(b"git"), 1);
    }

    #[test]
    fn file_programs_have_no_subcommands_and_pipelines_teach_nothing() {
        let mut vocabulary = Vocabulary::default();
        vocabulary.record(b"cd src", true);
        vocabulary.record(b"ls | wc -l", true);
        assert_eq!(vocabulary.subcommands(b"cd").count(), 0);
        assert_eq!(vocabulary.worked(b"ls"), 0);
        assert_eq!(vocabulary.len(), 1);
    }

    #[test]
    fn a_command_that_mostly_fails_is_marked() {
        let mut vocabulary = Vocabulary::default();
        vocabulary.record(b"make test", true);
        for _ in 0..3 {
            vocabulary.record(b"make test", false);
        }
        assert!(vocabulary.usually_fails(b"make", Some(b"test")));
        assert!(!vocabulary.usually_fails(b"git", Some(b"status")));
    }

    #[test]
    fn every_list_is_bounded() {
        let mut vocabulary = Vocabulary::default();
        for i in 0..(MAX_PROGRAMS + 50) {
            vocabulary.record(format!("tool{i} run").as_bytes(), true);
        }
        for i in 0..(MAX_SUBCOMMANDS + 50) {
            vocabulary.record(format!("tool0 sub{i} --flag{i}").as_bytes(), true);
        }
        for i in 0..(MAX_FLAGS + 50) {
            vocabulary.record(format!("tool0 sub0 --extra{i}").as_bytes(), true);
        }
        assert_eq!(vocabulary.len(), MAX_PROGRAMS);
        assert_eq!(vocabulary.subcommands(b"tool0").count(), MAX_SUBCOMMANDS);
        assert_eq!(vocabulary.flags(b"tool0", Some(b"sub0")).len(), MAX_FLAGS);
    }

    #[test]
    fn a_precommand_is_not_the_program() {
        let mut vocabulary = Vocabulary::default();
        for _ in 0..3 {
            vocabulary.record(b"sudo -E git status --short", true);
        }
        vocabulary.record(b"sudo -l", true);
        vocabulary.record(b"xargs echo", true);
        assert_eq!(vocabulary.worked(b"git"), 3);
        assert_eq!(vocabulary.worked(b"sudo"), 3);
        assert_eq!(vocabulary.worked(b"xargs"), 1);
        assert!(vocabulary.knows_subcommand(b"git", b"status"));
    }

    #[test]
    fn a_precommand_is_a_program_that_ran_with_no_words_of_its_own() {
        let mut vocabulary = Vocabulary::default();
        for _ in 0..3 {
            vocabulary.record(b"sudo -u root git status --short", true);
        }
        vocabulary.record(b"timeout 5 make test", true);
        assert_eq!(
            (vocabulary.worked(b"sudo"), vocabulary.worked(b"git")),
            (3, 3)
        );
        assert_eq!(vocabulary.worked(b"timeout"), 1);
        assert!(!vocabulary.knows_subcommand(b"sudo", b"-u"));
        assert!(!vocabulary.knows_subcommand(b"sudo", b"git"));
        assert!(vocabulary.knows_subcommand(b"git", b"status"));
    }
}
