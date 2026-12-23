//! What came of the hints shown, counted per kind of fix rather than per exact
//! command, so that muting a fix that failed or was ignored mutes it wherever it
//! would show. Two keys: a word fix (program, role, wrong word) and a rung with a
//! program (`your history` for git). Bounded; the lowest count, then the oldest, goes first.

use crate::learned::Source;
use std::collections::HashMap;

/// Most outcome keys kept; past it the weakest unmuted one is evicted (a count).
pub const MAX_KEYS: usize = 4096;
/// Shows ignored in a row that mute a word fix.
const MUTE_IGNORED: u32 = 3;
/// A kind of fix (rung, program) is judged on its record, never on one event:
/// muted once shown this often with fewer than one in five applied and run ok.
const RUNG_MIN_SHOWN: u32 = 8;
const RUNG_MIN_OK_IN: u32 = 5;
/// Every mute lifts after this long unseen (ms): habits and tools change.
pub const MUTE_EXPIRES: i64 = 30 * 86_400_000;
/// How often the expiry sweep runs (ms).
const SWEEP_EVERY: i64 = 3_600_000;

/// Which word of a command a word fix replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Role {
    /// The command word itself.
    Program,
    /// A subcommand of the program.
    Subcommand,
    /// A flag of the program.
    Flag,
}

impl Role {
    /// The stable name stored in the outcomes table.
    pub fn name(self) -> &'static str {
        match self {
            Self::Program => "program",
            Self::Subcommand => "subcommand",
            Self::Flag => "flag",
        }
    }

    /// The role with this stored name, if any.
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Program, Self::Subcommand, Self::Flag]
            .into_iter()
            .find(|role| role.name() == name)
    }
}

/// Identifies a word fix: which wrong word was replaced, in which role, for which program.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WordKey {
    /// The program the word belongs to.
    pub program: Box<[u8]>,
    /// Which word of the command was replaced.
    pub role: Role,
    /// The wrong word that was replaced.
    pub from: Box<[u8]>,
}

/// What a tally is kept for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Key {
    /// A kind of fix, for one program.
    Rung {
        /// The answering rung.
        source: Source,
        /// The program the fix was for.
        program: Box<[u8]>,
    },
    /// A word fix.
    Word(WordKey),
}

/// The rungs whose answers depend on a program's own words or surroundings,
/// and so are worth tracking as a kind: the exact-text sources have records of their own.
pub fn tracked(source: Source) -> bool {
    matches!(
        source,
        Source::History | Source::Files | Source::Refs | Source::Word | Source::Man
    )
}

/// Counts of what came of one kind of fix.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    /// Times shown.
    pub shown: u32,
    /// Applied unedited and exited 0.
    pub ok: u32,
    /// Applied unedited and exited non-zero.
    pub fail: u32,
    /// Shows ignored since the last success.
    pub ignored: u32,
    /// Whether the kind is muted and no longer shown.
    pub muted: bool,
    /// Unix epoch milliseconds of the last show or outcome; mutes expire from it.
    pub last_seen: i64,
}

impl Tally {
    /// At least two applied fixes failed, and more failed than worked: a hand-typed
    /// fix does not undo that (only expiry does). One failure is a strike, not a
    /// verdict: the fix may be right and the command fail for another reason.
    fn failed(&self) -> bool {
        self.fail >= 2 && self.fail > self.ok
    }

    /// A kind of fix whose record is poor.
    fn poor(&self) -> bool {
        self.shown >= RUNG_MIN_SHOWN && self.ok.saturating_mul(RUNG_MIN_OK_IN) < self.shown
    }
}

/// Tallies per kind of fix, bounded by `MAX_KEYS`.
#[derive(Debug, Default)]
pub struct Outcomes {
    by_key: HashMap<Key, Tally>,
    swept_at: i64,
}

impl Outcomes {
    /// Store a tally, evicting the weakest key when full.
    pub fn insert(&mut self, key: Key, tally: Tally) {
        if !self.by_key.contains_key(&key) {
            self.make_room();
        }
        self.by_key.insert(key, tally);
    }

    fn make_room(&mut self) {
        if self.by_key.len() < MAX_KEYS {
            return;
        }
        // A muted key is the point of keeping any: evict an unmuted one first.
        let weakest = self
            .by_key
            .iter()
            .min_by_key(|(_, tally)| (tally.muted, tally.shown, tally.last_seen))
            .map(|(key, _)| key.clone());
        if let Some(weakest) = weakest {
            self.by_key.remove(&weakest);
        }
    }

    fn tally(&mut self, key: &Key, now: i64) -> &mut Tally {
        if !self.by_key.contains_key(key) {
            self.make_room();
        }
        let tally = self.by_key.entry(key.clone()).or_default();
        tally.last_seen = now;
        tally
    }

    /// The tally for a key, if any.
    pub fn get(&self, key: &Key) -> Option<&Tally> {
        self.by_key.get(key)
    }

    /// Whether this kind of fix is muted.
    pub fn muted(&self, key: &Key) -> bool {
        self.by_key.get(key).is_some_and(|tally| tally.muted)
    }

    /// Count one show of this kind at `now` (unix ms) and return its tally.
    pub fn shown(&mut self, key: &Key, now: i64) -> Tally {
        let tally = self.tally(key, now);
        tally.shown = tally.shown.saturating_add(1);
        *tally
    }

    /// The fix ran unedited and exited with `ok`. A word fix is muted once its
    /// failures outnumber its successes twice over; a kind of fix only by its record.
    pub fn applied(&mut self, key: &Key, ok: bool, now: i64) -> Tally {
        let word = matches!(key, Key::Word(_));
        let tally = self.tally(key, now);
        if ok {
            tally.ok = tally.ok.saturating_add(1);
            tally.ignored = 0;
        } else {
            tally.fail = tally.fail.saturating_add(1);
        }
        tally.muted = if word { tally.failed() } else { tally.poor() };
        *tally
    }

    /// Shown, and the user ran something else. Three in a row mute a word fix; a
    /// kind of fix is muted only by its record.
    pub fn ignored(&mut self, key: &Key, now: i64) -> Tally {
        let word = matches!(key, Key::Word(_));
        let tally = self.tally(key, now);
        tally.ignored = tally.ignored.saturating_add(1);
        tally.muted = if word {
            tally.muted || tally.ignored >= MUTE_IGNORED
        } else {
            tally.poor()
        };
        *tally
    }

    /// Lift every mute unseen for `MUTE_EXPIRES`, at most once an hour. A muted key
    /// is never shown, so its `last_seen` is when it was muted. Returns the keys freed.
    pub fn expire(&mut self, now: i64) -> Vec<Key> {
        if now - self.swept_at < SWEEP_EVERY {
            return Vec::new();
        }
        self.swept_at = now;
        let stale: Vec<Key> = self
            .by_key
            .iter()
            .filter(|(_, tally)| tally.muted && now - tally.last_seen > MUTE_EXPIRES)
            .map(|(key, _)| key.clone())
            .collect();
        for key in &stale {
            self.by_key.remove(key);
        }
        stale
    }

    /// The user typed this very fix: a key muted only for being ignored is trusted again.
    pub fn forgive(&mut self, key: &Key, now: i64) -> Option<Tally> {
        let word = matches!(key, Key::Word(_));
        let tally = self.by_key.get_mut(key)?;
        if !tally.muted || (word && tally.failed()) {
            return None;
        }
        // A kind of fix starts a fresh record; its old one would mute it again.
        if !word {
            *tally = Tally::default();
        }
        tally.muted = false;
        tally.ignored = 0;
        tally.last_seen = now;
        Some(*tally)
    }

    /// Number of keys tallied.
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// Whether no key is tallied.
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rung() -> Key {
        Key::Rung {
            source: Source::History,
            program: b"git"[..].into(),
        }
    }

    fn word() -> Key {
        Key::Word(WordKey {
            program: b"git"[..].into(),
            role: Role::Subcommand,
            from: b"mrge"[..].into(),
        })
    }

    #[test]
    fn one_failed_apply_is_a_strike_and_failures_that_outnumber_successes_mute() {
        let mut outcomes = Outcomes::default();
        let key = word();
        outcomes.applied(&key, false, 1);
        assert!(
            !outcomes.muted(&key),
            "one failure is a strike, not a verdict"
        );
        outcomes.applied(&key, true, 2);
        outcomes.applied(&key, true, 3);
        outcomes.applied(&key, false, 4);
        assert!(!outcomes.muted(&key), "2 failures against 2 successes");
        outcomes.applied(&key, false, 5);
        assert!(outcomes.muted(&key), "3 failures against 2 successes");
        assert!(
            outcomes.forgive(&key, 6).is_none(),
            "a hand-typed fix does not undo failures"
        );
    }

    #[test]
    fn three_ignored_in_a_row_mute_a_word_fix_a_success_resets_and_forgiving_restores() {
        let mut outcomes = Outcomes::default();
        let key = word();
        for now in 1..=2 {
            outcomes.ignored(&key, now);
        }
        outcomes.applied(&key, true, 3);
        for now in 4..=5 {
            outcomes.ignored(&key, now);
        }
        assert!(!outcomes.muted(&key));
        outcomes.ignored(&key, 6);
        assert!(outcomes.muted(&key));
        let restored = outcomes.forgive(&key, 7).unwrap();
        assert_eq!((restored.muted, restored.ignored), (false, 0));
    }

    #[test]
    fn a_kind_of_fix_is_muted_by_its_record_never_by_one_event() {
        let mut outcomes = Outcomes::default();
        let key = rung();
        outcomes.shown(&key, 1);
        outcomes.applied(&key, false, 2);
        for now in 3..=5 {
            outcomes.ignored(&key, now);
        }
        assert!(
            !outcomes.muted(&key),
            "a failure and three ignores are not a record"
        );
        for now in 6..=12 {
            outcomes.shown(&key, now);
            outcomes.ignored(&key, now);
        }
        assert!(outcomes.muted(&key), "8 shown, none applied and ok");
        // Typed by hand: a fresh record, which the next event does not mute.
        assert_eq!(outcomes.forgive(&key, 10).unwrap().shown, 0);
        outcomes.ignored(&key, 11);
        assert!(!outcomes.muted(&key));
    }

    #[test]
    fn mutes_lift_after_a_month_unseen_and_the_sweep_runs_at_most_hourly() {
        let mut outcomes = Outcomes::default();
        let key = word();
        for now in 1..=3 {
            outcomes.ignored(&key, now);
        }
        assert!(outcomes.muted(&key));
        assert!(outcomes.expire(MUTE_EXPIRES).is_empty(), "not a month yet");
        assert!(
            outcomes.expire(MUTE_EXPIRES + 10).is_empty(),
            "swept under an hour ago"
        );
        assert_eq!(
            outcomes.expire(MUTE_EXPIRES + SWEEP_EVERY),
            vec![key.clone()]
        );
        assert!(!outcomes.muted(&key));
    }

    #[test]
    fn the_table_is_bounded_and_keeps_muted_keys() {
        let mut outcomes = Outcomes::default();
        let word = |n: usize| {
            Key::Word(WordKey {
                program: b"git"[..].into(),
                role: Role::Subcommand,
                from: format!("w{n}").into_bytes().into(),
            })
        };
        outcomes.applied(&word(0), false, 1);
        outcomes.applied(&word(0), false, 2);
        for n in 1..MAX_KEYS + 20 {
            outcomes.shown(&word(n), n as i64 + 10);
        }
        assert_eq!(outcomes.len(), MAX_KEYS);
        assert!(outcomes.muted(&word(0)));
    }

    #[test]
    fn only_the_token_rungs_are_tracked_as_kinds() {
        assert!(tracked(Source::History) && tracked(Source::Word));
        assert!(!tracked(Source::Pairs) && !tracked(Source::Learned) && !tracked(Source::Rule));
    }
}
