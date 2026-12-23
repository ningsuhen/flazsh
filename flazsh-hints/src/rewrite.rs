//! Word fixes: what a fix the user typed by hand teaches about one word. A pair
//! that changes exactly one literal word (`git mrge` to `git merge`) says that,
//! for that program, in that role, the wrong word means the right one. Nothing
//! else teaches: not what a hint applied, not a plain argument.
//!
//! Bounded: 4,096 keys, the lowest count then the oldest evicted; a key unused
//! for 90 days expires. A key holds at most four rival answers, a few dozen
//! bytes each: well under half a megabyte at the bound.

use crate::outcomes::{Role, WordKey};
use crate::text::{distance, parts, plain_word, program_at, simple, Token};
use crate::vocab::takes_files;
use std::collections::HashMap;

/// Most word keys kept; past it the lowest-count, oldest key is evicted (a count).
pub const MAX_KEYS: usize = 4096;
const MAX_RIVALS: usize = 4;
/// A key unused for this long (history is in milliseconds) is forgotten.
const EXPIRE_MS: i64 = 90 * 86_400_000;
/// The wrong word is at most this many edits from the right one.
const MAX_EDITS: usize = 2;
/// A shorter wrong word is too likely to be a different word.
const MIN_FROM: usize = 3;

/// One answer to a wrong word, and what backs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    /// The word the wrong word became.
    pub to: Box<[u8]>,
    /// Times the user made this correction.
    pub count: u32,
    /// The first two distinct sessions that made this correction.
    pub sessions: [u64; 2],
    /// Number of distinct sessions seen, capped at 2.
    pub distinct: u8,
    /// Unix epoch milliseconds of the latest occurrence.
    pub last_seen: i64,
}

/// Word fixes per key, with up to four rival answers each; bounded and expiring.
#[derive(Debug, Default)]
pub struct Rewrites {
    by_key: HashMap<WordKey, Vec<Rewrite>>,
    /// The newest time any correction carried: expiry counts from it.
    latest: i64,
    swept: i64,
}

fn unusual(command: &[u8]) -> bool {
    command
        .iter()
        .any(|byte| matches!(byte, b'"' | b'\'' | b'`' | b'\n' | b'\\') || byte.is_ascii_control())
        || crate::text::memmem(command, b"$(").is_some()
}

/// The one word a correction changed, as the key it teaches and what it became.
/// `None` unless exactly one literal word differs, by at most two edits, in a
/// role that is a program, a subcommand or a long flag.
pub fn word_change(failed: &[u8], fixed: &[u8]) -> Option<(WordKey, Box<[u8]>)> {
    if unusual(failed) || unusual(fixed) {
        return None;
    }
    let (before, after): (Vec<Token<'_>>, Vec<Token<'_>>) = (
        crate::text::tokens(failed).collect(),
        crate::text::tokens(fixed).collect(),
    );
    if before.len() != after.len() {
        return None;
    }
    let mut changed = before.iter().zip(&after).filter(|(a, b)| a.text != b.text);
    let (Some((from, to)), None) = (changed.next(), changed.next()) else {
        return None;
    };
    let (from_text, to_text) = (from.text, to.text);
    if from_text.len() < MIN_FROM
        || !plain_word(from_text)
        || !plain_word(to_text)
        || distance(from_text, to_text, MAX_EDITS).is_none()
    {
        return None;
    }
    // Which part of a list it sits in, and which word of that part.
    let part = parts(failed)
        .into_iter()
        .find(|part| part.from <= from.start && from.start < part.to)?;
    if !simple(&failed[part.from..part.to]) {
        return None;
    }
    let words = part.words(failed);
    let at = words.iter().position(|word| word.start == from.start)?;
    // The program a precommand runs; a word of the precommand itself teaches nothing.
    let first = program_at(&words)?;
    let program = words[first].text;
    let flag = |word: &[u8]| word.starts_with(b"--") && word.len() >= 4;
    let role = if at < first {
        return None;
    } else if at == first {
        Role::Program
    } else if flag(from_text) && flag(to_text) {
        Role::Flag
    } else if at == first + 1 && !from_text.starts_with(b"-") && !to_text.starts_with(b"-") {
        if takes_files(program) {
            return None;
        }
        Role::Subcommand
    } else {
        return None;
    };
    Some((
        WordKey {
            program: program.into(),
            role,
            from: from_text.into(),
        },
        to_text.into(),
    ))
}

impl Rewrites {
    /// Fold in a correction the user typed by hand, from `session`. Returns the
    /// key it taught, if it taught one.
    pub fn learn(
        &mut self,
        failed: &[u8],
        fixed: &[u8],
        count: u32,
        last_seen: i64,
        session: u64,
    ) -> Option<WordKey> {
        if count == 0 {
            return None;
        }
        let (key, to) = word_change(failed, fixed)?;
        self.latest = self.latest.max(last_seen);
        self.sweep();
        if !self.by_key.contains_key(&key) {
            self.make_room();
        }
        let rivals = self.by_key.entry(key.clone()).or_default();
        let at = match rivals.iter().position(|old| old.to == to) {
            Some(at) => at,
            None if rivals.len() < MAX_RIVALS => {
                rivals.push(Rewrite {
                    to,
                    count: 0,
                    sessions: [0; 2],
                    distinct: 0,
                    last_seen,
                });
                rivals.len() - 1
            }
            None => return Some(key),
        };
        let rewrite = &mut rivals[at];
        rewrite.count = rewrite.count.saturating_add(count);
        rewrite.last_seen = rewrite.last_seen.max(last_seen);
        let seen = &rewrite.sessions[..usize::from(rewrite.distinct)];
        if rewrite.distinct < 2 && !seen.contains(&session) {
            rewrite.sessions[usize::from(rewrite.distinct)] = session;
            rewrite.distinct += 1;
        }
        Some(key)
    }

    /// Put a stored answer back as it was.
    pub fn restore(&mut self, key: WordKey, rewrite: Rewrite) {
        self.latest = self.latest.max(rewrite.last_seen);
        if !self.by_key.contains_key(&key) {
            self.make_room();
        }
        let rivals = self.by_key.entry(key).or_default();
        if rivals.len() < MAX_RIVALS && !rivals.iter().any(|old| old.to == rewrite.to) {
            rivals.push(rewrite);
        }
    }

    /// Drop keys unused for 90 days, at most once a day of history time.
    fn sweep(&mut self) {
        if self.latest - self.swept < 86_400_000 {
            return;
        }
        self.swept = self.latest;
        let cutoff = self.latest - EXPIRE_MS;
        self.by_key.retain(|_, rivals| {
            rivals.retain(|rival| rival.last_seen >= cutoff);
            !rivals.is_empty()
        });
    }

    fn make_room(&mut self) {
        if self.by_key.len() < MAX_KEYS {
            return;
        }
        let weakest = self
            .by_key
            .iter()
            .min_by_key(|(_, rivals)| {
                (
                    rivals.iter().map(|r| r.count).sum::<u32>(),
                    rivals.iter().map(|r| r.last_seen).max(),
                )
            })
            .map(|(key, _)| key.clone());
        if let Some(weakest) = weakest {
            self.by_key.remove(&weakest);
        }
    }

    /// What this word has been corrected to, most often first; nothing expired.
    pub fn answers(&self, key: &WordKey) -> Vec<&Rewrite> {
        let cutoff = self.latest - EXPIRE_MS;
        let mut found: Vec<&Rewrite> = self
            .by_key
            .get(key)
            .into_iter()
            .flatten()
            .filter(|rival| rival.last_seen >= cutoff)
            .collect();
        found.sort_by(|a, b| b.count.cmp(&a.count).then(b.last_seen.cmp(&a.last_seen)));
        found
    }

    /// Every key with its answers, in no order.
    pub fn iter(&self) -> impl Iterator<Item = (&WordKey, &[Rewrite])> {
        self.by_key
            .iter()
            .map(|(key, rivals)| (key, rivals.as_slice()))
    }

    /// Number of keys held.
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// Whether no key is held.
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(program: &str, role: Role, from: &str) -> WordKey {
        WordKey {
            program: program.as_bytes().into(),
            role,
            from: from.as_bytes().into(),
        }
    }

    #[test]
    fn one_literal_word_changed_names_its_role() {
        let change = |failed: &str, fixed: &str| word_change(failed.as_bytes(), fixed.as_bytes());
        assert_eq!(
            change("git mrge main", "git merge main"),
            Some((key("git", Role::Subcommand, "mrge"), b"merge"[..].into()))
        );
        assert_eq!(
            change(
                "git fetch o && git mrge --ff x",
                "git fetch o && git merge --ff x"
            ),
            Some((key("git", Role::Subcommand, "mrge"), b"merge"[..].into()))
        );
        assert_eq!(
            change("cargo build --relase", "cargo build --release"),
            Some((
                key("cargo", Role::Flag, "--relase"),
                b"--release"[..].into()
            ))
        );
        assert_eq!(
            change("gti status", "git status"),
            Some((key("gti", Role::Program, "gti"), b"git"[..].into()))
        );
    }

    #[test]
    fn arguments_quotes_globs_and_big_changes_teach_nothing() {
        let change = |failed: &str, fixed: &str| word_change(failed.as_bytes(), fixed.as_bytes());
        // A plain argument.
        assert_eq!(change("git checkout mian", "git checkout main"), None);
        assert_eq!(change("cat notse.txt", "cat notes.txt"), None);
        // Two words changed; a word of three edits; a short wrong word.
        assert_eq!(change("git mrge mian", "git merge main"), None);
        assert_eq!(change("git ctt", "git commit"), None);
        assert_eq!(change("gt status", "git status"), None);
        // Quotes and substitutions anywhere; a glob; an assignment.
        assert_eq!(change("git mrge \"a b\"", "git merge \"a b\""), None);
        assert_eq!(change("git mrge $(x)", "git merge $(x)"), None);
        assert_eq!(change("git mr*e", "git merge"), None);
        // A file program has no subcommand.
        assert_eq!(change("ls -la", "ls -lb"), None);
        assert_eq!(change("cd srcc", "cd src"), None);
    }

    #[test]
    fn sessions_count_distinct_and_rivals_are_ordered() {
        let mut rewrites = Rewrites::default();
        let learn = |rewrites: &mut Rewrites, to: &str, session| {
            rewrites.learn(
                b"git mrge main",
                format!("git {to} main").as_bytes(),
                1,
                100,
                session,
            )
        };
        learn(&mut rewrites, "merge", 1);
        learn(&mut rewrites, "merge", 1);
        let wrong = key("git", Role::Subcommand, "mrge");
        assert_eq!(rewrites.answers(&wrong)[0].distinct, 1);
        learn(&mut rewrites, "merge", 2);
        learn(&mut rewrites, "merge", 3);
        learn(&mut rewrites, "mege", 4);
        let answers = rewrites.answers(&wrong);
        assert_eq!(
            (
                answers[0].to.as_ref(),
                answers[0].count,
                answers[0].distinct
            ),
            (&b"merge"[..], 4, 2)
        );
        assert_eq!(answers[1].to.as_ref(), b"mege");
    }

    #[test]
    fn the_table_is_bounded_and_old_keys_expire() {
        let mut rewrites = Rewrites::default();
        for n in 0..MAX_KEYS + 30 {
            rewrites.learn(
                format!("tool wxy{n:04}").as_bytes(),
                format!("tool wxz{n:04}").as_bytes(),
                1,
                1000 + n as i64,
                1,
            );
        }
        assert_eq!(rewrites.len(), MAX_KEYS);
        let mut rewrites = Rewrites::default();
        rewrites.learn(b"git mrge x", b"git merge x", 1, 1000, 1);
        let wrong = key("git", Role::Subcommand, "mrge");
        assert_eq!(rewrites.answers(&wrong).len(), 1);
        // Ninety-one days later, any other correction sweeps it out.
        rewrites.learn(b"git stauts", b"git status", 1, 1000 + 91 * 86_400_000, 1);
        assert!(rewrites.answers(&wrong).is_empty());
        assert_eq!(rewrites.len(), 1);
    }

    #[test]
    fn a_word_behind_a_precommand_teaches_for_the_program() {
        let key = |failed: &str, fixed: &str| {
            word_change(failed.as_bytes(), fixed.as_bytes())
                .map(|(key, to)| (key.program, key.role, key.from, to))
        };
        let (program, role, from, to) = key("sudo -u root gti", "sudo -u root git").unwrap();
        assert_eq!(
            (program.as_ref(), role, from.as_ref(), to.as_ref()),
            (&b"gti"[..], Role::Program, &b"gti"[..], &b"git"[..])
        );
        let (program, role, ..) = key("sudo git mrge main", "sudo git merge main").unwrap();
        assert_eq!((program.as_ref(), role), (&b"git"[..], Role::Subcommand));
        // A change inside the precommand itself teaches nothing.
        assert!(key("sudo -u root git status", "sudo -u rot git status").is_none());
        assert!(key("sudo git status", "sudp git status").is_none());
    }
}
