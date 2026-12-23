//! What the user's own outcomes taught: for each failure and fix, how often it
//! was shown, applied and ignored; and the correction pairs mined from history.
//! Both tables are bounded.

use crate::outcomes::Outcomes;
use crate::rewrite::Rewrites;
use std::collections::HashMap;

const MAX_SIGNATURES: usize = 4096;
const MAX_FIXES: usize = 8;
/// Unedited applies that exited 0, in this many distinct sessions, promote a fix.
const PROMOTE_SESSIONS: u8 = 2;
/// Shows ignored in a row that demote a fix.
const DEMOTE_IGNORED: u32 = 3;

/// Where an answer came from. The label is what the row shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// A built-in rule for a known failure.
    Rule,
    /// A correction pair mined from the user's history.
    Pairs,
    /// A fix the user's earlier outcomes taught and promoted.
    Learned,
    /// A subcommand or flag that succeeded with this program before.
    History,
    /// A file or directory in the working directory.
    Files,
    /// Git branches and refs of the repository.
    Refs,
    /// A word the user's own corrections taught.
    Word,
    /// A subcommand the machine names (man pages, PATH plugins) and no run has shown.
    Man,
}

impl Source {
    /// The text shown on the hint row for this source.
    pub fn label(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Pairs | Self::History | Self::Word => "your history",
            Self::Man => "man",
            Self::Learned => "learned",
            Self::Files => "files",
            Self::Refs => "git refs",
        }
    }

    /// The stable name stored in the learned table and the log.
    pub fn name(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Pairs => "pairs",
            Self::Learned => "learned",
            Self::History => "history",
            Self::Files => "files",
            Self::Refs => "refs",
            Self::Word => "rewrite",
            Self::Man => "man",
        }
    }

    /// The source with this stored name, if any.
    pub fn parse(name: &str) -> Option<Self> {
        [
            Self::Rule,
            Self::Pairs,
            Self::Learned,
            Self::History,
            Self::Files,
            Self::Refs,
            Self::Word,
            Self::Man,
        ]
        .into_iter()
        .find(|source| source.name() == name)
    }

    /// The fix depends on the directory or repository it was found in, so a
    /// learned copy cannot be replayed elsewhere.
    pub fn local(self) -> bool {
        matches!(self, Self::Files | Self::Refs)
    }
}

/// Whether a learned fix has earned trust from the user's outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Not yet confirmed or rejected.
    Unverified,
    /// Applied unedited and exited 0 in enough distinct sessions.
    Promoted,
    /// Shown and ignored repeatedly; no longer offered.
    Demoted,
}

impl State {
    /// The integer stored in the database for this state.
    pub fn code(self) -> i64 {
        self as i64
    }

    /// The state for a stored code; unknown codes are `Unverified`.
    pub fn from_code(code: i64) -> Self {
        match code {
            1 => Self::Promoted,
            2 => Self::Demoted,
            _ => Self::Unverified,
        }
    }
}

/// One row of the learned table. In S1 the signature is the failed command and
/// the model is empty; a model answer will key on the masked error line and
/// carry its model version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Exit status of the failed command.
    pub exit_status: i32,
    /// Bytes of the failed command (the table key).
    pub signature: Vec<u8>,
    /// Model version that produced the fix; empty for non-model sources.
    pub model: String,
    /// Replacement command bytes.
    pub fix: Vec<u8>,
    /// Where the fix came from.
    pub source: Source,
    /// Times this fix has been shown.
    pub shows: u32,
    /// Unedited applies that exited 0.
    pub ok: u32,
    /// Distinct sessions those came from, counted up to the promotion bar.
    pub sessions: u8,
    /// Session id of the last counted apply, so one session counts once.
    pub ok_session: u64,
    /// Shows ignored in a row; demotes the fix at the bar.
    pub ignored: u32,
    /// Trust state of the fix.
    pub state: State,
    /// Unix epoch milliseconds of the last show or outcome.
    pub last_seen: i64,
}

/// Learned fixes per failed command, bounded in size, plus per-kind outcome tallies.
#[derive(Debug, Default)]
pub struct Learned {
    by_signature: HashMap<Box<[u8]>, Vec<Record>>,
    /// What came of each kind of fix, wherever it showed.
    pub outcomes: Outcomes,
}

impl Learned {
    /// Add a record, replacing a known one for the same failure and fix.
    pub fn insert(&mut self, record: Record) {
        let entries = self
            .by_signature
            .entry(record.signature.as_slice().into())
            .or_default();
        let known = entries
            .iter()
            .position(|old| old.exit_status == record.exit_status && old.fix == record.fix);
        match known {
            Some(at) => entries[at] = record,
            None if entries.len() < MAX_FIXES => entries.push(record),
            None => {}
        }
    }

    fn find(&mut self, signature: &[u8], exit_status: i32, fix: &[u8]) -> Option<&mut Record> {
        self.by_signature
            .get_mut(signature)?
            .iter_mut()
            .find(|record| record.exit_status == exit_status && record.fix == fix)
    }

    /// The record for this exact failure and fix, if any.
    pub fn get(&self, signature: &[u8], exit_status: i32, fix: &[u8]) -> Option<&Record> {
        self.by_signature
            .get(signature)?
            .iter()
            .find(|record| record.exit_status == exit_status && record.fix == fix)
    }

    /// Fixes this exact failure has earned, most confirmed first.
    pub fn promoted(&self, signature: &[u8], exit_status: i32) -> Vec<&Record> {
        let mut found: Vec<&Record> = self
            .by_signature
            .get(signature)
            .into_iter()
            .flatten()
            .filter(|record| record.exit_status == exit_status && record.state == State::Promoted)
            .collect();
        found.sort_by(|a, b| b.ok.cmp(&a.ok).then(b.last_seen.cmp(&a.last_seen)));
        found
    }

    /// Whether this fix was demoted for this failure.
    pub fn demoted(&self, signature: &[u8], exit_status: i32, fix: &[u8]) -> bool {
        self.get(signature, exit_status, fix)
            .is_some_and(|record| record.state == State::Demoted)
    }

    /// Unedited applies of this fix that exited 0: runs that look like a
    /// correction pair in history but were not typed by the user.
    pub fn applied_ok(&self, signature: &[u8], fix: &[u8]) -> u32 {
        self.by_signature
            .get(signature)
            .into_iter()
            .flatten()
            .filter(|record| record.fix == fix)
            .map(|record| record.ok)
            .sum()
    }

    /// The hint was shown. Returns the row to persist, and a signature dropped
    /// to make room, if any.
    pub fn shown(
        &mut self,
        signature: &[u8],
        exit_status: i32,
        fix: &[u8],
        source: Source,
        now: i64,
    ) -> (Option<Record>, Option<Vec<u8>>) {
        let mut evicted = None;
        if !self.by_signature.contains_key(signature) && self.by_signature.len() >= MAX_SIGNATURES {
            let oldest = self
                .by_signature
                .iter()
                .min_by_key(|(_, records)| records.iter().map(|r| r.last_seen).max())
                .map(|(signature, _)| signature.clone());
            if let Some(oldest) = oldest {
                self.by_signature.remove(&oldest);
                evicted = Some(oldest.into_vec());
            }
        }
        if self.find(signature, exit_status, fix).is_none() {
            self.insert(Record {
                exit_status,
                signature: signature.to_vec(),
                model: String::new(),
                fix: fix.to_vec(),
                source,
                shows: 0,
                ok: 0,
                sessions: 0,
                ok_session: 0,
                ignored: 0,
                state: State::Unverified,
                last_seen: now,
            });
        }
        let record = self.find(signature, exit_status, fix).map(|record| {
            record.shows = record.shows.saturating_add(1);
            record.last_seen = now;
            record.clone()
        });
        (record, evicted)
    }

    /// The fix ran unedited and exited with `ok`.
    pub fn applied(
        &mut self,
        signature: &[u8],
        exit_status: i32,
        fix: &[u8],
        session: u64,
        ok: bool,
        now: i64,
    ) -> Option<Record> {
        let record = self.find(signature, exit_status, fix)?;
        record.last_seen = now;
        if ok {
            record.ok = record.ok.saturating_add(1);
            if record.sessions == 0 || record.ok_session != session {
                record.sessions = (record.sessions + 1).min(PROMOTE_SESSIONS);
                record.ok_session = session;
            }
            record.ignored = 0;
            if record.sessions >= PROMOTE_SESSIONS {
                record.state = State::Promoted;
            }
        } else {
            record.state = State::Demoted;
        }
        Some(record.clone())
    }

    /// The hint was shown and the user ran something else.
    pub fn ignored(
        &mut self,
        signature: &[u8],
        exit_status: i32,
        fix: &[u8],
        now: i64,
    ) -> Option<Record> {
        let record = self.find(signature, exit_status, fix)?;
        record.last_seen = now;
        record.ignored = record.ignored.saturating_add(1);
        if record.ignored >= DEMOTE_IGNORED {
            record.state = State::Demoted;
        }
        Some(record.clone())
    }

    /// The user typed this very fix: a fix demoted only for being ignored is
    /// trusted again.
    pub fn forgive(&mut self, signature: &[u8], fix: &[u8]) -> Vec<Record> {
        self.by_signature
            .get_mut(signature)
            .into_iter()
            .flatten()
            .filter(|record| {
                record.fix == fix
                    && record.state == State::Demoted
                    && record.ignored >= DEMOTE_IGNORED
            })
            .map(|record| {
                record.state = State::Unverified;
                record.ignored = 0;
                record.clone()
            })
            .collect()
    }

    /// Number of failed commands with learned fixes.
    pub fn len(&self) -> usize {
        self.by_signature.len()
    }

    /// Whether nothing has been learned.
    pub fn is_empty(&self) -> bool {
        self.by_signature.is_empty()
    }
}

/// One correction the user typed for a failed command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fixed {
    /// The command the user typed instead.
    pub fixed: Box<[u8]>,
    /// Times the user made this correction.
    pub count: u32,
    /// Unix epoch milliseconds of the latest occurrence.
    pub last_seen: i64,
}

/// The user's own corrections: a failed command, then what they typed instead.
#[derive(Debug, Default)]
pub struct Corrections {
    by_failed: HashMap<Box<[u8]>, Vec<Fixed>>,
    /// The words those corrections taught.
    pub rewrites: Rewrites,
}

impl Corrections {
    /// Record a correction `count` times; zero is ignored, and the oldest failure is evicted at the size bound. `last_seen` is unix ms.
    pub fn add(&mut self, failed: &[u8], fixed: &[u8], count: u32, last_seen: i64) {
        if count == 0 {
            return;
        }
        if !self.by_failed.contains_key(failed) && self.by_failed.len() >= MAX_SIGNATURES {
            let oldest = self
                .by_failed
                .iter()
                .min_by_key(|(_, fixes)| fixes.iter().map(|fix| fix.last_seen).max())
                .map(|(failed, _)| failed.clone());
            if let Some(oldest) = oldest {
                self.by_failed.remove(&oldest);
            }
        }
        let fixes = self.by_failed.entry(failed.into()).or_default();
        let known = fixes.iter().position(|old| old.fixed.as_ref() == fixed);
        match known {
            Some(at) => {
                fixes[at].count = fixes[at].count.saturating_add(count);
                fixes[at].last_seen = fixes[at].last_seen.max(last_seen);
            }
            None if fixes.len() < MAX_FIXES => fixes.push(Fixed {
                fixed: fixed.into(),
                count,
                last_seen,
            }),
            None => return,
        }
        fixes.sort_by(|a, b| b.count.cmp(&a.count).then(b.last_seen.cmp(&a.last_seen)));
    }

    /// A correction the user typed by hand in `session`: remembered whole, and
    /// as a word fix if it changed exactly one word. Returns the word it taught.
    pub fn teach(
        &mut self,
        failed: &[u8],
        fixed: &[u8],
        count: u32,
        last_seen: i64,
        session: u64,
    ) -> Option<crate::outcomes::WordKey> {
        self.add(failed, fixed, count, last_seen);
        self.rewrites
            .learn(failed, fixed, count, last_seen, session)
    }

    /// What the user typed after this exact failure, most frequent first.
    pub fn fixes(&self, failed: &[u8]) -> &[Fixed] {
        self.by_failed.get(failed).map_or(&[], Vec::as_slice)
    }

    /// Number of failed commands with recorded corrections.
    pub fn len(&self) -> usize {
        self.by_failed.len()
    }

    /// Whether no corrections are recorded.
    pub fn is_empty(&self) -> bool {
        self.by_failed.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAILED: &[u8] = b"git stauts";
    const FIX: &[u8] = b"git status";

    fn shown(learned: &mut Learned) {
        learned.shown(FAILED, 1, FIX, Source::History, 10);
    }

    #[test]
    fn two_sessions_promote_and_one_session_twice_does_not() {
        let mut learned = Learned::default();
        shown(&mut learned);
        assert!(learned.promoted(FAILED, 1).is_empty());
        learned.applied(FAILED, 1, FIX, 7, true, 11);
        let again = learned.applied(FAILED, 1, FIX, 7, true, 12).unwrap();
        assert_eq!(
            (again.ok, again.sessions, again.state),
            (2, 1, State::Unverified)
        );
        let other = learned.applied(FAILED, 1, FIX, 8, true, 13).unwrap();
        assert_eq!(other.state, State::Promoted);
        assert_eq!(learned.promoted(FAILED, 1)[0].fix, FIX);
        assert!(learned.promoted(FAILED, 2).is_empty());
        assert_eq!(learned.applied_ok(FAILED, FIX), 3);
    }

    #[test]
    fn one_failed_apply_demotes_and_is_not_forgiven() {
        let mut learned = Learned::default();
        shown(&mut learned);
        learned.applied(FAILED, 1, FIX, 7, false, 11);
        assert!(learned.demoted(FAILED, 1, FIX));
        assert!(learned.forgive(FAILED, FIX).is_empty());
        assert!(learned.demoted(FAILED, 1, FIX));
    }

    #[test]
    fn three_ignored_shows_demote_until_the_user_types_the_fix() {
        let mut learned = Learned::default();
        for _ in 0..2 {
            shown(&mut learned);
            learned.ignored(FAILED, 1, FIX, 11);
        }
        assert!(!learned.demoted(FAILED, 1, FIX));
        learned.applied(FAILED, 1, FIX, 7, true, 12);
        for _ in 0..3 {
            learned.ignored(FAILED, 1, FIX, 13);
        }
        assert!(learned.demoted(FAILED, 1, FIX));
        assert_eq!(learned.forgive(FAILED, FIX).len(), 1);
        assert!(!learned.demoted(FAILED, 1, FIX));
    }

    #[test]
    fn the_oldest_signature_makes_room() {
        let mut learned = Learned::default();
        for i in 0..MAX_SIGNATURES as i64 {
            let (_, evicted) = learned.shown(
                format!("cmd {i}").as_bytes(),
                1,
                b"fix",
                Source::Rule,
                i + 1,
            );
            assert!(evicted.is_none());
        }
        let (_, evicted) = learned.shown(b"new", 1, b"fix", Source::Rule, 99_999);
        assert_eq!(evicted, Some(b"cmd 0".to_vec()));
        assert_eq!(learned.len(), MAX_SIGNATURES);
    }

    #[test]
    fn corrections_rank_by_count_then_recency_and_merge() {
        let mut corrections = Corrections::default();
        corrections.add(b"gti status", b"git status", 1, 5);
        corrections.add(b"gti status", b"git stash", 2, 3);
        corrections.add(b"gti status", b"git status", 2, 9);
        let fixes = corrections.fixes(b"gti status");
        assert_eq!(fixes[0].fixed.as_ref(), b"git status");
        assert_eq!((fixes[0].count, fixes[0].last_seen), (3, 9));
        assert_eq!(fixes[1].fixed.as_ref(), b"git stash");
        assert!(corrections.fixes(b"other").is_empty());
    }
}
