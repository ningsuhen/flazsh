//! Known typos, for autosuggestions: a command that holds one is never offered as
//! ghost text, whatever its exit codes were (a good command can exit non-zero).
//! Judged by what the hints know, not by how runs ended:
//!
//! - a word with an admitted word fix, in its role, that has never worked there
//!   (`mrge` as git's subcommand);
//! - a program word that is a corrected typo (`exti`) and nothing else knows.
//!
//! The set is immutable and small (at most the 4,096 word keys and the corrected
//! programs, about 40 bytes each). The compute thread builds a new one when
//! something that feeds it changes and publishes it whole; a query reads it with
//! no lock and no allocation.

use crate::engine::{has_run_or_known, known_program, Evidence};
use crate::outcomes::Role;
use crate::text::{real_program, tokens, Closest};
use crate::vocab::takes_files;
use flazsh_history::suggest::TypoJudge;
use std::collections::HashSet;

/// A corrected typo, for hiding, exited 127 at least once in this many successes.
const HIDE_ONE_IN: u32 = 8;

/// `role`, program, a zero, word: longest in practice 1 + 64 + 1 + 64.
const KEY: usize = 192;

/// Known typos with their programs and roles, for hiding autosuggestions of them.
#[derive(Debug, Default)]
pub struct TypoSet {
    keys: HashSet<Box<[u8]>>,
}

fn key<'b>(buffer: &'b mut [u8; KEY], role: Role, program: &[u8], word: &[u8]) -> Option<&'b [u8]> {
    let length = 2 + program.len() + word.len();
    if length > KEY {
        return None;
    }
    buffer[0] = role as u8;
    buffer[1..=program.len()].copy_from_slice(program);
    buffer[program.len() + 1] = 0;
    buffer[program.len() + 2..length].copy_from_slice(word);
    Some(&buffer[..length])
}

/// A bare word: a path, an emoji or punctuation is a thing the person ran, not a typo.
fn plain_name(word: &[u8]) -> bool {
    word.len() >= 3
        && word[0].is_ascii_alphanumeric()
        && word
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// A corrected typo is a typo of something: a program that works, a word or two
/// away. A tool that merely fails now and then (not installed on every host) is not near one.
fn near_a_program(word: &[u8], evidence: &Evidence<'_>) -> bool {
    let mut closest = Closest::new(word);
    for (name, _) in evidence.vocabulary.programs() {
        if !evidence.vocabulary.corrected(name) {
            closest.offer(name, 1);
        }
    }
    for name in evidence.path.names() {
        closest.offer(name, 1);
    }
    !closest.is_empty()
}

impl TypoSet {
    /// Build the set from the user's corrections, the vocabulary and the path.
    pub fn build(evidence: &Evidence<'_>) -> Self {
        let mut set = Self::default();
        let vocabulary = evidence.vocabulary;
        for (word, answers) in evidence.corrections.rewrites.iter() {
            let (program, from) = (&word.program, &word.from);
            let known = vocabulary.has_word(program, from);
            let admitted = answers.iter().any(|answer| answer.distinct >= 2 || !known);
            let never_worked = match word.role {
                Role::Subcommand => {
                    !vocabulary.knows_subcommand(program, from)
                        && !evidence.seed.knows(program, from)
                }
                Role::Flag => !known,
                Role::Program => !has_run_or_known(from, evidence),
            };
            if admitted && never_worked {
                set.add(word.role, program, from);
            }
        }
        for (name, _) in vocabulary.programs() {
            if vocabulary.corrected_within(name, HIDE_ONE_IN)
                && !known_program(name, evidence)
                && plain_name(name)
                && near_a_program(name, evidence)
            {
                set.add(Role::Program, name, name);
            }
        }
        set
    }

    fn add(&mut self, role: Role, program: &[u8], word: &[u8]) {
        let mut buffer = [0; KEY];
        if let Some(key) = key(&mut buffer, role, program, word) {
            self.keys.insert(key.into());
        }
    }

    /// Number of typo keys.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether the set has no typo.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn has(&self, role: Role, program: &[u8], word: &[u8]) -> bool {
        let mut buffer = [0; KEY];
        key(&mut buffer, role, program, word).is_some_and(|key| self.keys.contains(key))
    }

    /// One command of a list: its program, its subcommand, its long flags.
    fn part_typo<'c>(&self, part: &'c [u8]) -> Option<(&'c [u8], &'c [u8])> {
        // An assignment or a group is not a plain command: say nothing of it.
        let first = tokens(part).next()?.text;
        if first.contains(&b'=') || matches!(first[0], b'(' | b'{' | b'!' | b'#') {
            return None;
        }
        // The program a precommand runs (`sudo -u root gti`), then its arguments.
        let found = real_program(tokens(part))?;
        let program = found.text;
        let words = tokens(&part[found.start + program.len()..]).map(|token| token.text);
        if self.has(Role::Program, program, program) {
            return Some((program, program));
        }
        for (at, word) in words.enumerate() {
            if at == 0 && !word.starts_with(b"-") && !takes_files(program) {
                if self.has(Role::Subcommand, program, word) {
                    return Some((program, program));
                }
            } else if word.starts_with(b"--") {
                let name = word.split(|byte| *byte == b'=').next().unwrap_or(word);
                if self.has(Role::Flag, program, name) {
                    return Some((program, program));
                }
            }
        }
        None
    }

    /// The program and the word that make a command hold a typo, for reports.
    pub fn typo_in<'c>(&self, command: &'c [u8]) -> Option<(&'c [u8], &'c [u8])> {
        if self.keys.is_empty() {
            return None;
        }
        if command.iter().any(|byte| matches!(byte, b'"' | b'\'')) {
            return self.part_typo(command);
        }
        let (mut start, mut at) = (0, 0);
        while at < command.len() {
            let width = match command[at] {
                b'&' if command.get(at + 1) == Some(&b'&') => 2,
                b'|' if command.get(at + 1) == Some(&b'|') => 2,
                b';' | b'|' => 1,
                _ => {
                    at += 1;
                    continue;
                }
            };
            if let Some(found) = self.part_typo(&command[start..at]) {
                return Some(found);
            }
            at += width;
            start = at;
        }
        self.part_typo(&command[start..])
    }
}

impl TypoJudge for TypoSet {
    /// Any part of the command holding a known typo. A quoted string is not split
    /// (an operator inside quotes is text), so it is read as one command.
    fn holds_typo(&self, command: &[u8]) -> bool {
        self.typo_in(command).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learned::{Corrections, Learned};
    use crate::probe::PathIndex;
    use crate::seed::Seed;
    use crate::vocab::Vocabulary;

    struct World {
        vocabulary: Vocabulary,
        corrections: Corrections,
        learned: Learned,
        path: PathIndex,
        seed: Seed,
    }

    impl World {
        fn new() -> Self {
            let mut vocabulary = Vocabulary::default();
            for _ in 0..6 {
                vocabulary.record_exit(b"git merge main", 0, 1);
                vocabulary.record_exit(b"git status", 0, 1);
            }
            Self {
                vocabulary,
                corrections: Corrections::default(),
                learned: Learned::default(),
                path: PathIndex::from_names(vec![b"git".to_vec()]),
                seed: Seed::default(),
            }
        }

        fn set(&self) -> TypoSet {
            TypoSet::build(&Evidence {
                vocabulary: &self.vocabulary,
                corrections: &self.corrections,
                learned: &self.learned,
                path: &self.path,
                seed: &self.seed,
                home: None,
            })
        }
    }

    fn held(set: &TypoSet, command: &str) -> bool {
        set.holds_typo(command.as_bytes())
    }

    #[test]
    fn an_admitted_word_fix_hides_commands_with_the_word_and_nothing_else() {
        let mut world = World::new();
        world
            .corrections
            .teach(b"git mrge main", b"git merge main", 1, 10, 1);
        // `mrge` is in no vocabulary: one correction admits it.
        let set = world.set();
        assert!(held(&set, "git mrge main"));
        assert!(held(&set, "git mrge --ff origin/main"));
        assert!(held(&set, "git fetch origin && git mrge x"));
        assert!(held(&set, "git mrge x | cat"));
        assert!(!held(&set, "git merge main"));
        assert!(!held(&set, "git status"));
        // Another program's `mrge`, an argument named `mrge`, a quoted string: not the role.
        assert!(!held(&set, "hg mrge main"));
        assert!(!held(&set, "git checkout mrge"));
        assert!(!held(&set, "echo \"git mrge\""));
    }

    #[test]
    fn a_word_fix_not_yet_admitted_hides_nothing() {
        let mut world = World::new();
        // `mrge` is known to a vocabulary and has one session: not admitted.
        world.vocabulary.record_exit(b"mrge deploy", 0, 1);
        world
            .corrections
            .teach(b"git mrge main", b"git merge main", 1, 10, 1);
        assert!(world.set().is_empty());
        assert!(!held(&world.set(), "git mrge main"));
        // A second session admits it; a word that has worked in its role never hides.
        world
            .corrections
            .teach(b"git mrge x", b"git merge x", 1, 11, 2);
        assert!(held(&world.set(), "git mrge main"));
        world.vocabulary.record_exit(b"git mrge main", 0, 12);
        assert!(!held(&world.set(), "git mrge main"));
    }

    #[test]
    fn a_corrected_typo_program_is_hidden_unless_something_knows_it() {
        let mut world = World::new();
        // `fnord` is the program it is a typo of.
        for _ in 0..9 {
            world.vocabulary.record_exit(b"fnord run", 0, 1);
        }
        for _ in 0..20 {
            world.vocabulary.record_exit(b"fnordd run", 0, 1);
        }
        for _ in 0..3 {
            world.vocabulary.record_exit(b"fnordd run", 127, 2);
        }
        assert!(held(&world.set(), "fnordd run"));
        assert!(held(&world.set(), "git status && fnordd run"));
        assert!(!held(&world.set(), "git status"));
        world.path = PathIndex::from_names(vec![b"git".to_vec(), b"fnordd".to_vec()]);
        assert!(!held(&world.set(), "fnordd run"));
        // Not a typo of anything, a path, or an emoji: a tool that fails now and then.
        let mut tools = World::new();
        for name in ["zzqx", "./scripts/run.sh"] {
            for _ in 0..20 {
                tools
                    .vocabulary
                    .record_exit(format!("{name} go").as_bytes(), 0, 1);
            }
            for _ in 0..3 {
                tools
                    .vocabulary
                    .record_exit(format!("{name} go").as_bytes(), 127, 2);
            }
        }
        assert!(tools.vocabulary.corrected(b"zzqx"));
        assert!(tools.set().is_empty());
    }

    #[test]
    fn flags_are_judged_by_role_too() {
        let mut world = World::new();
        world
            .corrections
            .teach(b"cargo build --relase", b"cargo build --release", 1, 10, 1);
        let set = world.set();
        assert!(held(&set, "cargo build --relase"));
        assert!(held(&set, "cargo build --relase=1 -q"));
        assert!(!held(&set, "cargo build --release"));
    }

    #[test]
    fn a_wrapped_typo_is_hidden_like_an_unwrapped_one() {
        let mut world = World::new();
        world
            .corrections
            .teach(b"git mrge main", b"git merge main", 1, 10, 1);
        world
            .corrections
            .teach(b"gti status", b"git status", 1, 10, 2);
        let set = world.set();
        assert!(held(&set, "sudo git mrge main"));
        assert!(held(&set, "sudo -E -u root git mrge --ff x"));
        assert!(held(&set, "timeout 5 git mrge main && ls"));
        assert!(held(&set, "sudo -u root gti"));
        assert!(!held(&set, "sudo git merge main"));
        assert!(!held(&set, "sudo -u root git status"));
        // Nothing judged: no program found, an assignment, or a program that is not a wrapper.
        assert!(!held(&set, "sudo -l"));
        assert!(!held(&set, "sudo -Eu root gti"));
        assert!(!held(&set, "xargs git mrge"));
    }
}
