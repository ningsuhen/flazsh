//! What the compute thread knows: per-session runs, the vocabulary, the user's
//! corrections and the learned fixes, all in memory. No I/O but the engine's
//! bounded reads: persistence leaves as `Effects` for the store thread.
//!
//! A hint is offered only for a fresh failure: a BEGIN with its END, then the
//! prompt that follows (or the prompt first: its exit status closes the open
//! run, and the late END only records it). An empty Enter repeats `$?` with no BEGIN, so it gets
//! no hint. The outcome is inferred from the session's next BEGIN (its text
//! equals a candidate: applied unedited) and END (its exit status).

use crate::config::Mode;
use crate::engine::{eligible, suggest_all, Candidate, Evidence};
use crate::learned::{Corrections, Learned, Record};
use crate::log::{self, Line};
use crate::outcomes::{Key, Tally};
use crate::probe::PathIndex;
use crate::row::{render, Row};
use crate::seed::Seed;
use crate::typos::TypoSet;
use crate::vocab::Vocabulary;
use flazsh_history::pairs::{correction_pairs, Run};
use flazsh_history::suggest::TypoJudge;
use std::collections::HashMap;
use std::path::PathBuf;

/// The key words fade once the user has applied this many hints.
pub const FADE_AFTER: u64 = 5;
/// More concurrent shells than this are not tracked (a bound, not a target).
const MAX_SESSIONS: usize = 4096;

/// A finished run of one session.
#[derive(Debug, Clone)]
struct Done {
    text: Vec<u8>,
    cwd: Vec<u8>,
    status: i32,
    started: i64,
    finished: i64,
}

struct Open {
    sequence: u64,
    text: Vec<u8>,
    cwd: Vec<u8>,
    started: i64,
}

/// The hint on show for a session's last failure.
struct Live {
    id: u64,
    session: u64,
    failure: Done,
    candidates: Vec<Candidate>,
    /// The candidate on show, or armed after a wrap.
    index: usize,
    seen: Vec<bool>,
    shown: bool,
    time: i64,
}

/// A hint waiting for the run that follows it to finish.
struct Awaiting {
    live: Live,
    sequence: u64,
    next: Vec<u8>,
    /// The candidate the next run was, if it was one.
    applied: Option<usize>,
}

#[derive(Default)]
struct Session {
    open: Option<Open>,
    last_failed: Option<Done>,
    fresh: bool,
    /// The open run a prompt already answered before its END arrived.
    answered: Option<u64>,
    live: Option<Live>,
    awaiting: Option<Awaiting>,
    /// Fixes the last prompt left out for their kind's outcomes.
    muted: Vec<Candidate>,
}

/// What a prompt carries: F10–F13 and the row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    /// 0 for a text-only hint: the client has nothing to apply.
    pub id: u64,
    /// Candidate fix bytes the client applies; empty for a text-only hint.
    pub fix: Vec<u8>,
    /// 1-based; 0 for a text-only hint.
    pub index: usize,
    /// Number of candidates in this hint.
    pub count: usize,
    /// The rendered hint row shown below the prompt.
    pub row: String,
}

/// HINT_RESULT: `index` 0 means the user's own text (wrapped), with candidate 1 armed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Next {
    /// Hint id the client echoes back; 0 for a text-only hint.
    pub id: u64,
    /// Candidate now on show (0 is the user's own text).
    pub index: usize,
    /// Number of candidates in this hint.
    pub count: usize,
    /// Fix bytes to apply for the candidate now on show.
    pub fix: Vec<u8>,
    /// The rendered hint row for the candidate now on show.
    pub row: String,
}

/// What the brain wants persisted, drained by the caller after each call.
#[derive(Debug, Default)]
pub struct Effects {
    /// Learned-hint records to persist.
    pub records: Vec<Record>,
    /// Outcome tallies changed, as they now stand.
    pub outcomes: Vec<(Key, Tally)>,
    /// Hint lines to append to the hints log.
    pub lines: Vec<Line>,
    /// New total of hints the user has applied, when it changed.
    pub applied_total: Option<u64>,
}

impl Effects {
    /// Whether there is nothing to persist.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
            && self.outcomes.is_empty()
            && self.lines.is_empty()
            && self.applied_total.is_none()
    }
}

/// The hints state machine: per-session runs, live hints and learned evidence, with no I/O of its own.
pub struct Brain {
    mode: Mode,
    vocabulary: Vocabulary,
    corrections: Corrections,
    learned: Learned,
    path: PathIndex,
    seed: Seed,
    home: Option<PathBuf>,
    applied_total: u64,
    /// The known typos last published, and whether something since may have changed them.
    typos: std::sync::Arc<TypoSet>,
    typos_dirty: bool,
    next_id: u64,
    sessions: HashMap<u64, Session>,
    effects: Effects,
}

impl Brain {
    /// Build a brain from what boot loaded; `applied_total` is hints applied so far (a count).
    pub fn new(
        mode: Mode,
        vocabulary: Vocabulary,
        corrections: Corrections,
        learned: Learned,
        path: PathIndex,
        home: Option<PathBuf>,
        applied_total: u64,
    ) -> Self {
        Self {
            mode,
            vocabulary,
            corrections,
            learned,
            path,
            seed: Seed::default(),
            home,
            applied_total,
            typos: std::sync::Arc::default(),
            typos_dirty: true,
            next_id: 0,
            sessions: HashMap::new(),
            effects: Effects::default(),
        }
    }

    /// The machine's own words, read at boot off the hot path.
    pub fn set_seed(&mut self, seed: Seed) {
        self.seed = seed;
    }

    /// A new set of known typos for autosuggestions, when something that feeds it has
    /// changed since the last one (the first call always has one). Only in `show`: shadow
    /// and off change nothing the person sees.
    pub fn typos(&mut self) -> Option<std::sync::Arc<TypoSet>> {
        if self.mode != Mode::Show || !std::mem::take(&mut self.typos_dirty) {
            return None;
        }
        let evidence = Evidence {
            vocabulary: &self.vocabulary,
            corrections: &self.corrections,
            learned: &self.learned,
            path: &self.path,
            seed: &self.seed,
            home: self.home.as_deref(),
        };
        self.typos = std::sync::Arc::new(TypoSet::build(&evidence));
        Some(std::sync::Arc::clone(&self.typos))
    }

    /// Drain the pending effects for the caller to persist.
    pub fn take_effects(&mut self) -> Effects {
        std::mem::take(&mut self.effects)
    }

    /// Number of shell sessions currently tracked.
    pub fn sessions(&self) -> usize {
        self.sessions.len()
    }

    fn session(&mut self, session: u64) -> Option<&mut Session> {
        if !self.sessions.contains_key(&session) && self.sessions.len() >= MAX_SESSIONS {
            return None;
        }
        Some(self.sessions.entry(session).or_default())
    }

    /// Record that `session` began running `command` in `cwd`; `started` is unix ms.
    pub fn begin(&mut self, session: u64, sequence: u64, command: &[u8], cwd: &[u8], started: i64) {
        let Some(state) = self.session(session) else {
            return;
        };
        state.open = Some(Open {
            sequence,
            text: command.to_vec(),
            cwd: cwd.to_vec(),
            started,
        });
        // Typing by hand a fix that was muted for being ignored trusts its kind again.
        let muted = std::mem::take(&mut state.muted);
        for candidate in muted.iter().filter(|candidate| candidate.fix == command) {
            for key in &candidate.keys {
                if let Some(tally) = self.learned.outcomes.forgive(key, started) {
                    self.effects.outcomes.push((key.clone(), tally));
                }
            }
        }
        let Some(state) = self.sessions.get_mut(&session) else {
            return;
        };
        let Some(live) = state.live.take() else {
            return;
        };
        let applied = live
            .candidates
            .iter()
            .position(|candidate| !candidate.text_only && candidate.fix == command);
        if applied.is_none() {
            // Shown and ignored; typing a fix by hand that was demoted for being ignored restores it.
            let signature = trimmed(&live.failure.text);
            let mut records = Vec::new();
            for (at, candidate) in live.candidates.iter().enumerate() {
                if live.seen[at] {
                    records.extend(self.learned.ignored(
                        signature,
                        live.failure.status,
                        &candidate.fix,
                        started,
                    ));
                    for key in &candidate.keys {
                        let tally = self.learned.outcomes.ignored(key, started);
                        self.effects.outcomes.push((key.clone(), tally));
                    }
                }
            }
            records.extend(self.learned.forgive(signature, command));
            self.effects.records.extend(records);
        }
        if let Some(state) = self.sessions.get_mut(&session) {
            state.awaiting = Some(Awaiting {
                live,
                sequence,
                next: command.to_vec(),
                applied,
            });
        }
    }

    /// Record the end of the run begun at `begin_sequence`, with its exit `status`; `finished` is unix ms.
    pub fn end(&mut self, session: u64, begin_sequence: u64, status: i32, finished: i64) {
        let Some(state) = self.sessions.get_mut(&session) else {
            return;
        };
        let Some(run) = state.open.take_if(|open| open.sequence == begin_sequence) else {
            return;
        };
        let done = Done {
            text: run.text,
            cwd: run.cwd,
            status,
            started: run.started,
            finished,
        };
        let awaiting = state
            .awaiting
            .take_if(|awaiting| awaiting.sequence == begin_sequence);
        let failed_before = state.last_failed.take();
        let answered = state.answered.take_if(|at| *at == begin_sequence).is_some();
        state.fresh = status != 0 && !answered;
        state.last_failed = (status != 0).then(|| done.clone());
        self.vocabulary.record_exit(&done.text, status, finished);
        // A not-found run can make a corrected typo; a success of a command the set holds
        // typos in says one of them is not.
        if status == 127 || (status == 0 && self.typos.holds_typo(&done.text)) {
            self.typos_dirty = true;
        }

        let applied = awaiting.as_ref().is_some_and(|a| a.applied.is_some());
        // A correction the user made by hand; a hint they applied is learned, not mined.
        if let (0, Some(failed), false) = (status, &failed_before, applied) {
            let (a, b) = (session.to_le_bytes(), session.to_le_bytes());
            let runs = [run_of(failed, &a), run_of(&done, &b)];
            for pair in correction_pairs(&runs) {
                let taught = self.corrections.teach(
                    &pair.failed,
                    &pair.fixed,
                    pair.count,
                    pair.last_seen,
                    session,
                );
                // The user typed this very word fix: one muted only for being ignored is trusted again.
                if let Some(word) = taught {
                    self.typos_dirty = true;
                    let key = Key::Word(word);
                    if let Some(tally) = self.learned.outcomes.forgive(&key, finished) {
                        self.effects.outcomes.push((key, tally));
                    }
                }
            }
        }
        if let Some(awaiting) = awaiting {
            self.settle(session, awaiting, status, finished);
        }
    }

    fn settle(&mut self, session: u64, awaiting: Awaiting, status: i32, now: i64) {
        let Awaiting {
            live,
            next,
            applied,
            ..
        } = awaiting;
        if let Some(at) = applied {
            let ok = status == 0;
            let record = self.learned.applied(
                trimmed(&live.failure.text),
                live.failure.status,
                &live.candidates[at].fix,
                session,
                ok,
                now,
            );
            self.effects.records.extend(record);
            for key in &live.candidates[at].keys {
                let tally = self.learned.outcomes.applied(key, ok, now);
                self.effects.outcomes.push((key.clone(), tally));
            }
            if ok {
                self.applied_total = self.applied_total.saturating_add(1);
                self.effects.applied_total = Some(self.applied_total);
            }
        }
        self.effects.lines.push(line_of(
            &live,
            Some(log::Outcome {
                next,
                applied: applied.is_some(),
                exit_status: status,
            }),
        ));
    }

    /// The prompt after a run. Some only for a fresh, eligible failure.
    pub fn prompt(&mut self, session: u64, status: i32, columns: usize, now: i64) -> Option<Shown> {
        if self.mode == Mode::Off {
            return None;
        }
        // Mutes lift after a month unseen; the store gets a clean record for each.
        for key in self.learned.outcomes.expire(now) {
            self.effects
                .outcomes
                .push((key, crate::outcomes::Tally::default()));
        }
        let state = self.sessions.get_mut(&session)?;
        // The client keeps one history frame in flight, so a quick command's END
        // usually lands after this prompt. PROMPT_CONTEXT carries the same exit
        // status: answer from the open run now, and let its END only record it.
        let early = state
            .open
            .as_ref()
            .filter(|open| status != 0 && state.answered != Some(open.sequence))
            .map(|open| {
                let done = Done {
                    text: open.text.clone(),
                    cwd: open.cwd.clone(),
                    status,
                    started: open.started,
                    finished: now,
                };
                (open.sequence, done)
            });
        let failure = match early {
            Some((sequence, done)) => {
                state.answered = Some(sequence);
                state.fresh = false;
                done
            }
            None => {
                if !std::mem::take(&mut state.fresh) {
                    return None;
                }
                state
                    .last_failed
                    .clone()
                    .filter(|done| done.status == status)?
            }
        };
        if !eligible(&failure.text, status, &self.vocabulary) {
            return None;
        }
        let evidence = Evidence {
            vocabulary: &self.vocabulary,
            corrections: &self.corrections,
            learned: &self.learned,
            path: &self.path,
            seed: &self.seed,
            home: self.home.as_deref(),
        };
        let found = suggest_all(&failure.text, status, &failure.cwd, &evidence);
        let (candidates, muted) = (found.shown, found.muted);
        if let Some(state) = self.sessions.get_mut(&session) {
            state.muted = muted;
        }
        if candidates.is_empty() {
            return None;
        }
        self.next_id += 1;
        let mut live = Live {
            id: self.next_id,
            session,
            failure,
            seen: vec![false; candidates.len()],
            candidates,
            index: 0,
            shown: self.mode == Mode::Show,
            time: now,
        };
        let shown = live.shown.then(|| self.show(&mut live, 0, columns, now));
        if let Some(state) = self.sessions.get_mut(&session) {
            state.live = Some(live);
        }
        shown
    }

    /// HINT_NEXT: advance to the next candidate; after the last, wrap to the
    /// user's own text with candidate 1 armed. None for an unknown or stale id.
    pub fn next(&mut self, session: u64, id: u64, columns: usize, now: i64) -> Option<Next> {
        let mut live = self.sessions.get_mut(&session)?.live.take()?;
        if live.id != id || !live.shown || live.candidates[live.index].text_only {
            self.sessions.get_mut(&session)?.live = Some(live);
            return None;
        }
        let count = live.candidates.len();
        let (index, wrapped) = if live.index + 1 < count {
            (live.index + 1, false)
        } else {
            (0, true)
        };
        let shown = self.show(&mut live, index, columns, now);
        let next = Next {
            id,
            index: if wrapped { 0 } else { shown.index },
            count,
            fix: shown.fix,
            row: shown.row,
        };
        self.sessions.get_mut(&session)?.live = Some(live);
        Some(next)
    }

    fn show(&mut self, live: &mut Live, index: usize, columns: usize, now: i64) -> Shown {
        live.index = index;
        let candidate = &live.candidates[index];
        if !live.seen[index] {
            live.seen[index] = true;
            let (record, _evicted) = self.learned.shown(
                trimmed(&live.failure.text),
                live.failure.status,
                &candidate.fix,
                candidate.source,
                now,
            );
            self.effects.records.extend(record);
            for key in &candidate.keys {
                let tally = self.learned.outcomes.shown(key, now);
                self.effects.outcomes.push((key.clone(), tally));
            }
        }
        let count = live.candidates.len();
        let row = render(&Row {
            message: &candidate.message,
            label: candidate.source.label(),
            key: !candidate.text_only && self.applied_total < FADE_AFTER,
            index: index + 1,
            count,
            columns,
        });
        let applicable = !candidate.text_only;
        Shown {
            id: if applicable { live.id } else { 0 },
            fix: if applicable {
                candidate.fix.clone()
            } else {
                Vec::new()
            },
            index: if applicable { index + 1 } else { 0 },
            count: if applicable { count } else { 0 },
            row,
        }
    }

    /// The shell is gone: its pending line is written without an outcome.
    pub fn drop_session(&mut self, session: u64) {
        let Some(state) = self.sessions.remove(&session) else {
            return;
        };
        let live = state.awaiting.map(|a| a.live).or(state.live);
        if let Some(live) = live.filter(|live| live.shown || self.mode == Mode::Shadow) {
            self.effects.lines.push(line_of(&live, None));
        }
    }
}

/// What the daemon needs to start serving: the brain, and the connection the
/// store thread persists through (None: read-only history, or tables unusable).
pub struct Booted {
    /// The brain to serve from.
    pub brain: Brain,
    /// Connection to persist through; `None` when the history is read-only or its tables are unusable.
    pub connection: Option<flazsh_history::Lean>,
    /// Things worth a warning in the daemon log.
    pub notes: Vec<String>,
}

/// History rows the start-up scan reads, newest first.
pub const SCAN_ROWS: usize = 50_000;

/// Open the history, load what was learned, scan recent history. Run off the
/// hot path; anything that fails leaves hints running on what they could read.
pub fn boot(db: Option<(&std::path::Path, bool)>, mode: Mode, path: &std::ffi::OsStr) -> Booted {
    let mut notes = Vec::new();
    let mut learned = Learned::default();
    let mut vocabulary = Vocabulary::default();
    let mut corrections = Corrections::default();
    let mut applied = 0;
    let mut connection = None;
    if let Some((path, writable)) = db {
        match crate::store::open(path, writable) {
            Ok(mut conn) => {
                let ready = !writable || crate::store::create(&conn).is_ok();
                if !ready {
                    notes.push(
                        "hints tables could not be created; learned fixes are not kept".into(),
                    );
                }
                match crate::store::load(&conn) {
                    Ok(loaded) => {
                        notes.extend(
                            loaded
                                .skipped
                                .iter()
                                .map(|skip| format!("skipped learned {skip}")),
                        );
                        for record in loaded.records {
                            learned.insert(record);
                        }
                    }
                    Err(error) => notes.push(format!("learned fixes unreadable: {error}")),
                }
                match crate::store::load_outcomes(&conn) {
                    Ok(loaded) => {
                        notes.extend(
                            loaded
                                .skipped
                                .iter()
                                .map(|skip| format!("skipped outcome {skip}")),
                        );
                        for (key, tally) in loaded.rows {
                            learned.outcomes.insert(key, tally);
                        }
                    }
                    Err(error) => notes.push(format!("outcomes unreadable: {error}")),
                }
                applied = crate::store::counter(&conn, "applied").unwrap_or(0);
                match crate::scan::scan(&conn, SCAN_ROWS, &learned) {
                    Ok((seen, mined)) => (vocabulary, corrections) = (seen, mined),
                    Err(error) => notes.push(format!("history scan failed: {error}")),
                }
                // The words come from the whole history, summarized once and kept current.
                match summarize(&mut conn, writable && ready, &learned, &mut notes) {
                    Ok(Some((words, fixes))) => (vocabulary, corrections.rewrites) = (words, fixes),
                    Ok(None) => {}
                    Err(error) => notes.push(format!("word summary failed: {error}")),
                }
                connection = (writable && ready).then_some(conn);
            }
            Err(error) => notes.push(format!("history not opened for hints: {error}")),
        }
    }
    let brain = Brain::new(
        mode,
        vocabulary,
        corrections,
        learned,
        PathIndex::scan(path),
        crate::probe::home(),
        applied,
    );
    let mut seed = Seed::from_man(&crate::seed::man_dirs());
    seed.merge(Seed::from_path(path));
    let mut brain = brain;
    brain.set_seed(seed);
    Booted {
        brain,
        connection,
        notes,
    }
}

/// The vocabulary and word fixes of the whole history. A stored summary is read and
/// brought up to date from the highest row it covers; with none, or one that cannot
/// be read, or one ahead of the history, every row is mined once and the summary
/// stored. Read-only history keeps nothing: it mines the last `SCAN_ROWS` rows.
pub(crate) fn summarize(
    conn: &mut rusqlite::Connection,
    keep: bool,
    learned: &Learned,
    notes: &mut Vec<String>,
) -> rusqlite::Result<Option<(Vocabulary, crate::rewrite::Rewrites)>> {
    let newest: i64 = conn.query_row("SELECT COALESCE(MAX(id), 0) FROM history", [], |row| {
        row.get(0)
    })?;
    let mut vocabulary = Vocabulary::default();
    let mut rewrites = crate::rewrite::Rewrites::default();
    let mut from = if keep {
        0
    } else {
        newest.saturating_sub(SCAN_ROWS as i64)
    };
    if keep {
        match crate::store::load_words(conn) {
            Ok(Some(stored)) if stored.through <= newest => {
                vocabulary.restore(&stored.rows);
                for (key, rewrite) in stored.fixes {
                    rewrites.restore(key, rewrite);
                }
                from = stored.through;
            }
            Ok(Some(_)) => notes.push("word summary is ahead of the history: rebuilt".into()),
            Ok(None) => {}
            Err(error) => notes.push(format!("word summary unreadable, rebuilt: {error}")),
        }
    }
    let mined = crate::scan::mine_words(conn, from, learned, &mut vocabulary, &mut rewrites)?;
    if keep && (mined.rows > 0 || from == 0) {
        if let Err(error) =
            crate::store::save_words(conn, &vocabulary, &rewrites, mined.through.max(from))
        {
            notes.push(format!("word summary not kept: {error}"));
        }
    }
    Ok(Some((vocabulary, rewrites)))
}

fn trimmed(command: &[u8]) -> &[u8] {
    crate::text::trim(command)
}

fn run_of<'a>(done: &'a Done, session: &'a [u8]) -> Run<'a> {
    Run {
        session,
        started: done.started,
        finished: done.finished,
        cwd: &done.cwd,
        text: &done.text,
        exit_status: done.status,
    }
}

fn line_of(live: &Live, outcome: Option<log::Outcome>) -> Line {
    Line {
        time: live.time,
        session: live.session,
        exit_status: live.failure.status,
        command: live.failure.text.clone(),
        candidates: live
            .candidates
            .iter()
            .map(|candidate| log::Candidate {
                fix: candidate.fix.clone(),
                label: candidate.source.label(),
            })
            .collect(),
        shown: live.shown,
        outcome,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `git status` leads `git sta` clearly (16 runs against 4 and 2): one decisive candidate.
    fn brain(mode: Mode) -> Brain {
        let mut vocabulary = Vocabulary::default();
        for (command, runs) in [
            (&b"git status"[..], 16),
            (&b"git stash"[..], 4),
            (&b"git stage"[..], 2),
        ] {
            for _ in 0..runs {
                vocabulary.record(command, true);
            }
        }
        Brain::new(
            mode,
            vocabulary,
            Corrections::default(),
            Learned::default(),
            PathIndex::from_names(vec![b"git".to_vec()]),
            None,
            0,
        )
    }

    /// The same history plus three corrections the user made for `git sta`: three candidates,
    /// most often made first.
    fn brain_many(mode: Mode) -> Brain {
        let mut brain = brain(mode);
        for (fixed, count) in [
            (&b"git status"[..], 3),
            (&b"git stash"[..], 2),
            (&b"git stage"[..], 1),
        ] {
            brain.corrections.add(b"git sta", fixed, count, 9);
        }
        brain
    }

    fn run(brain: &mut Brain, sequence: u64, command: &[u8], status: i32, at: i64) {
        brain.begin(1, sequence, command, b"/", at);
        brain.end(1, sequence, status, at + 100);
    }

    #[test]
    fn a_fresh_failure_gets_a_row_and_an_empty_enter_does_not() {
        let mut brain = brain(Mode::Show);
        run(&mut brain, 1, b"git sta", 1, 1000);
        let shown = brain.prompt(1, 1, 120, 1200).expect("hint");
        assert_eq!((shown.index, shown.count), (1, 1));
        assert_eq!(shown.fix, b"git status");
        assert!(shown.row.contains("Ctrl+Space apply"));
        assert!(!shown.row.contains("1/1"), "{}", shown.row);
        // Enter on an empty line: the prompt asks again with the same status, no BEGIN.
        assert_eq!(brain.prompt(1, 1, 120, 1300), None);
    }

    #[test]
    fn a_prompt_before_the_end_answers_from_the_open_run_once() {
        // The client sends one history frame at a time: a quick failure's END
        // arrives after its prompt.
        let mut brain = brain(Mode::Show);
        brain.begin(1, 1, b"git sta", b"/", 1000);
        let shown = brain.prompt(1, 1, 120, 1001).expect("hint before the END");
        assert_eq!((shown.index, shown.count), (1, 1));
        brain.end(1, 1, 1, 1002);
        // The late END records the run but does not make it fresh again.
        assert_eq!(brain.prompt(1, 1, 120, 1300), None);
        // A success at the open run's prompt gets nothing.
        brain.begin(1, 2, b"git status", b"/", 2000);
        assert_eq!(brain.prompt(1, 0, 120, 2001), None);
        brain.end(1, 2, 0, 2002);
        assert_eq!(brain.prompt(1, 0, 120, 2100), None);
    }

    #[test]
    fn off_and_shadow_never_show_and_off_computes_nothing() {
        let mut off = brain(Mode::Off);
        run(&mut off, 1, b"git sta", 1, 1000);
        assert_eq!(off.prompt(1, 1, 120, 1200), None);
        assert!(off.take_effects().is_empty());
        let mut shadow = brain_many(Mode::Shadow);
        run(&mut shadow, 1, b"git sta", 1, 1000);
        assert_eq!(shadow.prompt(1, 1, 120, 1200), None);
        run(&mut shadow, 2, b"git status", 0, 2000);
        let effects = shadow.take_effects();
        assert_eq!(effects.lines.len(), 1);
        assert!(!effects.lines[0].shown);
        assert_eq!(effects.lines[0].candidates.len(), 3);
    }

    #[test]
    fn next_cycles_and_wraps_to_the_users_own_text_with_candidate_one_armed() {
        let mut brain = brain_many(Mode::Show);
        run(&mut brain, 1, b"git sta", 1, 1000);
        let shown = brain.prompt(1, 1, 120, 1200).unwrap();
        assert_eq!((shown.index, shown.count), (1, 3));
        assert_eq!(shown.fix, b"git status");
        assert!(shown.row.contains("Ctrl+Space apply | 1/3"));
        let second = brain.next(1, shown.id, 120, 1300).unwrap();
        assert_eq!((second.index, &second.fix[..]), (2, &b"git stash"[..]));
        assert!(second.row.contains("2/3"));
        let third = brain.next(1, shown.id, 120, 1400).unwrap();
        assert_eq!((third.index, &third.fix[..]), (3, &b"git stage"[..]));
        let wrapped = brain.next(1, shown.id, 120, 1500).unwrap();
        assert_eq!((wrapped.index, &wrapped.fix), (0, &shown.fix));
        assert!(wrapped.row.contains("1/3"));
        // After the wrap the next press applies candidate 1 locally; the one after advances to 2.
        let again = brain.next(1, shown.id, 120, 1600).unwrap();
        assert_eq!(again.index, 2);
        assert_eq!(brain.next(1, shown.id + 9, 120, 1700), None);
    }

    #[test]
    fn applying_a_candidate_unedited_is_learned_and_not_mined_as_a_correction() {
        let mut brain = brain(Mode::Show);
        run(&mut brain, 1, b"git sta", 1, 1000);
        let fix = brain.prompt(1, 1, 120, 1200).unwrap().fix;
        brain.take_effects();
        brain.begin(1, 2, &fix, b"/", 3000);
        brain.end(1, 2, 0, 3100);
        let effects = brain.take_effects();
        assert_eq!(effects.applied_total, Some(1));
        assert!(effects.records.iter().any(|r| r.fix == fix && r.ok == 1));
        let outcome = effects.lines[0].outcome.as_ref().unwrap();
        assert!((outcome.applied, outcome.exit_status) == (true, 0));
        assert!(brain.corrections.fixes(b"git sta").is_empty());
    }

    #[test]
    fn a_correction_typed_by_hand_is_mined_and_the_shown_hints_count_as_ignored() {
        let mut brain = brain(Mode::Show);
        run(&mut brain, 1, b"git stauts", 1, 1000);
        brain.prompt(1, 1, 120, 1200).unwrap();
        run(&mut brain, 2, b"git staus", 0, 3000);
        assert_eq!(brain.corrections.fixes(b"git stauts").len(), 1);
        let effects = brain.take_effects();
        let outcome = effects.lines[0].outcome.as_ref().unwrap();
        assert!(!outcome.applied);
        assert!(effects.records.iter().any(|r| r.ignored == 1));
    }

    #[test]
    fn the_key_words_fade_after_five_applied_hints() {
        let mut brain = brain_many(Mode::Show);
        brain.applied_total = FADE_AFTER;
        run(&mut brain, 1, b"git sta", 1, 1000);
        let shown = brain.prompt(1, 1, 120, 1200).unwrap();
        assert!(!shown.row.contains("Ctrl+Space"));
        assert!(shown.row.contains("1/3"));
    }

    #[test]
    fn a_dropped_session_writes_its_pending_line_without_an_outcome() {
        let mut brain = brain(Mode::Show);
        run(&mut brain, 1, b"git sta", 1, 1000);
        brain.prompt(1, 1, 120, 1200).unwrap();
        brain.drop_session(1);
        let effects = brain.take_effects();
        assert_eq!(effects.lines.len(), 1);
        assert!(effects.lines[0].outcome.is_none());
        assert_eq!(brain.sessions(), 0);
    }

    /// A hint on `command` (status 1), then `then` run in its place with `status`.
    fn show_then(brain: &mut Brain, at: u64, command: &[u8], then: &[u8], status: i32) -> bool {
        run(brain, at, command, 1, at as i64 * 1000);
        let shown = brain.prompt(1, 1, 120, at as i64 * 1000 + 200).is_some();
        run(brain, at + 1, then, status, at as i64 * 1000 + 500);
        shown
    }

    /// Eight different commands with the same kind of fix, each shown and ignored.
    fn ignore_eight(brain: &mut Brain) {
        for n in 0..8u64 {
            let typo = format!("git stauts {n}");
            assert!(
                show_then(brain, 1 + n * 2, typo.as_bytes(), b"ls", 0),
                "{typo}"
            );
        }
    }

    #[test]
    fn a_kind_of_fix_is_muted_by_its_record_for_every_command() {
        let mut brain = brain(Mode::Show);
        // Three ignored shows are not a record: the kind still speaks.
        for (at, typo) in [(1, "git stauts"), (3, "git statsu"), (5, "git sttaus")] {
            assert!(
                show_then(&mut brain, at, typo.as_bytes(), b"ls", 0),
                "{typo}"
            );
        }
        let mut brain = self::brain(Mode::Show);
        ignore_eight(&mut brain);
        // Eight shown, none applied: a ninth command, never seen, gets nothing.
        assert!(!show_then(&mut brain, 40, b"git statuss", b"ls", 0));
        let key = crate::outcomes::Key::Rung {
            source: crate::learned::Source::History,
            program: b"git"[..].into(),
        };
        let tally = brain.learned.outcomes.get(&key).unwrap();
        assert_eq!((tally.shown, tally.ok, tally.muted), (8, 0, true));
        let effects = brain.take_effects();
        assert!(effects
            .outcomes
            .iter()
            .any(|(changed, tally)| *changed == key && tally.muted));
    }

    #[test]
    fn typing_the_muted_fix_by_hand_trusts_its_kind_again() {
        let mut brain = brain(Mode::Show);
        ignore_eight(&mut brain);
        // Muted: no hint, but the fix it would have offered is typed by hand.
        assert!(!show_then(&mut brain, 40, b"git statuss", b"git status", 0));
        assert!(show_then(&mut brain, 42, b"git sttaus", b"ls", 0));
    }

    #[test]
    fn one_applied_fix_that_fails_is_a_strike_not_a_mute() {
        let mut brain = brain(Mode::Show);
        assert!(show_then(&mut brain, 1, b"git stauts", b"git status", 3));
        // The fix may be right and the command fail for another reason.
        assert!(show_then(&mut brain, 3, b"git statsu", b"ls", 0));
    }

    fn run_in(brain: &mut Brain, session: u64, sequence: u64, command: &[u8], status: i32) {
        let at = sequence as i64 * 1000;
        brain.begin(session, sequence, command, b"/", at);
        brain.end(session, sequence, status, at + 100);
    }

    #[test]
    fn a_live_hand_correction_taught_in_two_sessions_fixes_the_next_different_command() {
        let mut brain = brain(Mode::Show);
        for (session, sequence) in [(1, 1), (2, 3)] {
            run_in(&mut brain, session, sequence, b"git mrge main", 1);
            run_in(&mut brain, session, sequence + 1, b"git merge main", 0);
        }
        assert_eq!(brain.corrections.rewrites.len(), 1);
        brain.take_effects();
        run_in(&mut brain, 3, 5, b"git mrge --ff origin/main", 1);
        let shown = brain.prompt(3, 1, 120, 6000).expect("a word fix");
        assert_eq!(shown.fix, b"git merge --ff origin/main");
        let effects = brain.take_effects();
        assert!(effects
            .records
            .iter()
            .any(|record| record.source == crate::learned::Source::Word));
    }

    #[test]
    fn an_applied_hint_never_teaches_a_word() {
        let mut brain = brain(Mode::Show);
        run_in(&mut brain, 1, 1, b"git stauts", 1);
        let fix = brain.prompt(1, 1, 120, 1200).unwrap().fix;
        run_in(&mut brain, 1, 2, &fix, 0);
        assert!(brain.corrections.rewrites.is_empty());
        // The same words typed by hand do teach.
        run_in(&mut brain, 1, 3, b"git stauts", 1);
        run_in(&mut brain, 1, 4, b"git status", 0);
        assert_eq!(brain.corrections.rewrites.len(), 1);
    }

    #[test]
    fn a_word_fix_ignored_three_times_is_muted_in_a_different_command_too() {
        let mut brain = brain(Mode::Show);
        for (session, sequence) in [(1, 1), (2, 3)] {
            run_in(&mut brain, session, sequence, b"git mrge main", 1);
            run_in(&mut brain, session, sequence + 1, b"git merge main", 0);
        }
        for (sequence, command) in [
            (5, &b"git mrge --ff a"[..]),
            (7, b"git mrge --no-ff b"),
            (9, b"git mrge --squash c"),
        ] {
            run_in(&mut brain, 3, sequence, command, 1);
            assert!(brain
                .prompt(3, 1, 120, sequence as i64 * 1000 + 200)
                .is_some());
            run_in(&mut brain, 3, sequence + 1, b"ls", 0);
        }
        let key = crate::outcomes::Key::Word(crate::outcomes::WordKey {
            program: b"git"[..].into(),
            role: crate::outcomes::Role::Subcommand,
            from: b"mrge"[..].into(),
        });
        assert!(brain.learned.outcomes.muted(&key));
        run_in(&mut brain, 3, 11, b"git mrge --rebase d", 1);
        brain.take_effects();
        // The word fix is muted everywhere; the subcommand rung may still speak, as itself.
        let shown = brain
            .prompt(3, 1, 120, 11_200)
            .expect("the next rung answers");
        assert_eq!(shown.fix, b"git merge --rebase d");
        let sources: Vec<_> = brain
            .take_effects()
            .records
            .iter()
            .map(|record| record.source)
            .collect();
        assert_eq!(sources, [crate::learned::Source::History]);
    }

    #[test]
    fn known_typos_are_published_when_a_word_is_admitted_and_only_in_show() {
        let mut lane = brain(Mode::Show);
        assert!(
            lane.typos().unwrap().is_empty(),
            "the first set is always published"
        );
        assert!(lane.typos().is_none(), "nothing changed");
        run_in(&mut lane, 1, 1, b"git mrge main", 1);
        run_in(&mut lane, 1, 2, b"git merge main", 0);
        let set = lane.typos().expect("a hand correction taught a word");
        assert!(set.holds_typo(b"git mrge --ff x") && !set.holds_typo(b"git merge x"));
        // A success of a command the set holds a typo in clears it on the next build.
        run_in(&mut lane, 1, 3, b"git mrge main", 0);
        assert!(!lane.typos().unwrap().holds_typo(b"git mrge x"));
        for mode in [Mode::Shadow, Mode::Off] {
            assert!(brain(mode).typos().is_none());
        }
    }

    #[test]
    fn a_wrapped_typo_gets_a_text_only_hint_at_status_one() {
        let mut lane = brain(Mode::Show);
        run(&mut lane, 1, b"sudo -u root gti status", 1, 1000);
        let shown = lane.prompt(1, 1, 120, 1200).expect("a hint at status 1");
        assert!(
            shown.row.contains("did you mean sudo -u root git status?"),
            "{}",
            shown.row
        );
        assert!(!shown.row.contains("Ctrl+Space apply"), "{}", shown.row);
    }

    #[test]
    fn a_stale_end_changes_nothing() {
        let mut brain = brain(Mode::Show);
        brain.begin(1, 5, b"git sta", b"/", 1000);
        brain.end(1, 4, 1, 1100);
        // Run 5 is still open: its own END closes it and makes it fresh.
        brain.end(1, 5, 1, 1150);
        assert!(brain.prompt(1, 1, 120, 1200).is_some());
        assert_eq!(brain.prompt(1, 1, 120, 1300), None);
    }
}

#[cfg(test)]
mod boot_bench {
    /// `HINTS_BENCH_WRITE=1` boots writable (keeps the word summary).
    /// `HINTS_BENCH_DB=<history copy> cargo test -p flazsh-hints --release -- --ignored boot_time --nocapture`
    #[test]
    #[ignore]
    fn boot_time() {
        let db =
            std::path::PathBuf::from(std::env::var_os("HINTS_BENCH_DB").expect("HINTS_BENCH_DB"));
        let started = std::time::Instant::now();
        let booted = super::boot(
            Some((&db, std::env::var_os("HINTS_BENCH_WRITE").is_some())),
            super::Mode::Show,
            &crate::probe::search_path(),
        );
        eprintln!("boot {:?}; notes {:?}", started.elapsed(), booted.notes);
        eprintln!(
            "vocabulary {} corrections {} learned {}",
            booted.brain.vocabulary.len(),
            booted.brain.corrections.len(),
            booted.brain.learned.len()
        );
    }
}
