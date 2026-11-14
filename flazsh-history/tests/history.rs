use flazsh_history::{
    search::{Cursor, Index},
    Event, EventKind, GapReason, History, RecordingGap,
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

struct Database(PathBuf);
impl Database {
    fn new() -> Self {
        static ID: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "flazsh-history-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        Self(directory.join("history.db"))
    }
    fn open(&self) -> History {
        History::open(&self.0).unwrap()
    }
}
impl Drop for Database {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

fn begin(sequence: u64, command: &[u8]) -> Event {
    Event {
        session: "shell-one".into(),
        sequence,
        kind: EventKind::Begin {
            command: command.to_vec(),
            host: b"test-host".to_vec(),
            directory: b"/project".to_vec(),
            started: sequence as i64 * 1000,
        },
    }
}
fn end(sequence: u64, begin_sequence: u64) -> Event {
    Event {
        session: "shell-one".into(),
        sequence,
        kind: EventKind::End {
            begin_sequence,
            exit_status: 17,
            finished: 20000,
        },
    }
}

fn gap(first: u64, last: u64) -> RecordingGap {
    RecordingGap {
        session: "shell-one".into(),
        first,
        last,
        reason: GapReason::RetryBufferOverflow,
    }
}

#[test]
fn audited_overflow_gap_is_replay_safe_reopens_and_future_recording_recovers() {
    let database = Database::new();
    let mut history = database.open();
    history
        .commit(&[begin(1, b"before overflow"), end(2, 1)])
        .unwrap();
    let lost = gap(3, 130);
    assert_eq!(history.record_gap(&lost).unwrap().watermark, 130);
    assert_eq!(history.record_gap(&lost).unwrap().gap, lost);
    drop(history);
    let mut history = database.open();
    assert_eq!(history.record_gap(&lost).unwrap().watermark, 130);
    assert_eq!(
        history
            .commit(&[begin(131, b"after overflow"), end(132, 131)])
            .unwrap()[0]
            .sequence,
        132
    );
    assert_eq!(history.record_gap(&lost).unwrap().watermark, 132);
    let connection = rusqlite::Connection::open(&database.0).unwrap();
    let audit: (i64, i64, String) = connection
        .query_row(
            "SELECT first_sequence,last_sequence,reason FROM flazsh_gaps",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(audit, (3, 130, "retry-buffer-overflow".into()));
    for (table, count) in [("history", 2), ("flazsh_events", 4), ("flazsh_gaps", 1)] {
        assert_eq!(
            connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            count
        );
    }
    assert_eq!(history.commands().unwrap().len(), 2);
}

#[test]
fn gap_rejects_actual_data_overlap_noncontiguous_start_and_conflicting_replay() {
    let database = Database::new();
    let mut history = database.open();
    history
        .commit(&[begin(3, b"already persisted out of order")])
        .unwrap();
    assert!(history.record_gap(&gap(1, 3)).is_err());
    assert_eq!(history.watermark("shell-one").unwrap(), 0);
    assert!(history.record_gap(&gap(2, 2)).is_err());
    assert_eq!(history.record_gap(&gap(1, 2)).unwrap().watermark, 3);
    assert!(history.record_gap(&gap(1, 1)).is_err());
    let mut changed_reason = gap(1, 2);
    changed_reason.reason = GapReason::OversizedEvent;
    assert!(history.record_gap(&changed_reason).is_err());
    assert!(history.record_gap(&gap(2, 4)).is_err());
    assert!(history.record_gap(&gap(5, 5)).is_err());
    assert!(history.commit(&[end(4, 1)]).is_err());
    assert_eq!(history.watermark("shell-one").unwrap(), 3);
    assert_eq!(history.record_gap(&gap(1, 2)).unwrap().watermark, 3);
}

#[test]
fn event_or_outcome_targeting_recorded_loss_rolls_back_entire_batch() {
    let database = Database::new();
    let mut history = database.open();
    history.record_gap(&gap(1, 2)).unwrap();
    assert!(history
        .commit(&[begin(3, b"must rollback"), begin(2, b"lost event replay")])
        .is_err());
    assert!(history.commands().unwrap().is_empty());
    assert!(history
        .commit(&[begin(3, b"must also rollback"), end(4, 1)])
        .is_err());
    assert!(history.commands().unwrap().is_empty());
    assert_eq!(history.watermark("shell-one").unwrap(), 2);
    assert_eq!(
        history
            .commit(&[begin(3, b"valid recovery"), end(4, 3)])
            .unwrap()[0]
            .sequence,
        4
    );
}

#[test]
fn gap_bounds_are_checked_and_huge_loss_is_constant_width_without_overflow() {
    let database = Database::new();
    let mut history = database.open();
    for invalid in [
        gap(0, 1),
        gap(2, 1),
        gap(1, i64::MAX as u64 + 1),
        gap(u64::MAX, u64::MAX),
        RecordingGap {
            session: String::new(),
            ..gap(1, 1)
        },
        RecordingGap {
            session: "x".repeat(129),
            ..gap(1, 1)
        },
    ] {
        assert!(history.record_gap(&invalid).is_err());
    }
    assert_eq!(history.watermark("shell-one").unwrap(), 0);
    let huge = gap(1, i64::MAX as u64);
    assert_eq!(
        history.record_gap(&huge).unwrap().watermark,
        i64::MAX as u64
    );
    assert_eq!(
        history.record_gap(&huge).unwrap().watermark,
        i64::MAX as u64
    );
    assert!(history
        .record_gap(&gap(i64::MAX as u64, i64::MAX as u64))
        .is_err());
    assert!(history.commit(&[begin(1, b"never persisted")]).is_err());
    assert!(history.commands().unwrap().is_empty());
}

#[test]
fn commit_walk_honors_preexisting_audited_ranges_after_a_conservative_cursor_restore() {
    let database = Database::new();
    let mut history = database.open();
    let first = begin(1, b"first");
    history.commit(std::slice::from_ref(&first)).unwrap();
    history.record_gap(&gap(2, 5)).unwrap();
    let connection = rusqlite::Connection::open(&database.0).unwrap();
    connection
        .execute(
            "UPDATE flazsh_sessions SET watermark=0 WHERE token='shell-one'",
            [],
        )
        .unwrap();
    assert_eq!(
        history.commit(&[first, begin(6, b"sixth")]).unwrap()[0].sequence,
        6
    );
}

#[test]
fn readonly_and_failed_gap_commit_never_advance_or_leave_partial_audit() {
    let database = Database::new();
    let mut history = database.open();
    let mut readonly = History::open_readonly(&database.0).unwrap();
    assert!(readonly.record_gap(&gap(1, 10)).is_err());
    assert_eq!(history.watermark("shell-one").unwrap(), 0);
    let connection = rusqlite::Connection::open(&database.0).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_gap_watermark BEFORE UPDATE OF watermark ON flazsh_sessions BEGIN SELECT RAISE(ABORT,'injected storage failure'); END;").unwrap();
    assert!(history.record_gap(&gap(1, 10)).is_err());
    assert_eq!(history.watermark("shell-one").unwrap(), 0);
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM flazsh_gaps", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM flazsh_sessions", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    connection
        .execute_batch("DROP TRIGGER reject_gap_watermark")
        .unwrap();
    assert_eq!(history.record_gap(&gap(1, 10)).unwrap().watermark, 10);
}

#[test]
fn durable_replay_after_reopen_has_no_loss_or_duplicate() {
    let database = Database::new();
    let events = vec![begin(1, b"print 'one\ntwo\tthree'"), end(2, 1)];
    {
        let mut history = database.open();
        assert_eq!(history.commit(&events).unwrap()[0].sequence, 2);
    }
    let mut history = database.open();
    assert_eq!(history.watermark("shell-one").unwrap(), 2);
    assert_eq!(history.commit(&events).unwrap()[0].sequence, 2);
    let connection = rusqlite::Connection::open(&database.0).unwrap();
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM history", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    let outcome: (i32, i64) = connection
        .query_row("SELECT exit_status,duration FROM history", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(outcome, (17, 19));
    assert_eq!(
        history.commands().unwrap()[0].text,
        b"print 'one\ntwo\tthree'"
    );
}

#[test]
fn watermark_advances_only_across_contiguous_events() {
    let database = Database::new();
    let mut history = database.open();
    assert_eq!(
        history.commit(&[begin(2, b"second")]).unwrap()[0].sequence,
        0
    );
    assert_eq!(
        history.commit(&[begin(1, b"first")]).unwrap()[0].sequence,
        2
    );
}

#[test]
fn conflicting_replay_rolls_back_entire_batch() {
    let database = Database::new();
    let mut history = database.open();
    history.commit(&[begin(1, b"first")]).unwrap();
    assert!(history
        .commit(&[begin(2, b"must roll back"), begin(1, b"changed replay")])
        .is_err());
    assert_eq!(history.watermark("shell-one").unwrap(), 1);
    assert_eq!(history.commands().unwrap().len(), 1);
}

#[test]
fn separate_occurrences_are_preserved_while_dictionary_is_deduplicated() {
    let database = Database::new();
    let mut history = database.open();
    history
        .commit(&[begin(1, b"same"), begin(2, b"same")])
        .unwrap();
    let connection = rusqlite::Connection::open(&database.0).unwrap();
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM history", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(history.commands().unwrap().len(), 1);
}

#[test]
fn arbitrary_command_bytes_are_preserved_in_legacy_text_schema() {
    let database = Database::new();
    let mut history = database.open();
    history.commit(&[begin(1, b"echo \xff\0\n\t")]).unwrap();
    assert_eq!(history.commands().unwrap()[0].text, b"echo \xff\0\n\t");
    let connection = rusqlite::Connection::open(&database.0).unwrap();
    assert_eq!(
        connection
            .query_row("SELECT typeof(argv) FROM commands", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "text"
    );
}

#[test]
fn outcomes_target_exact_command_and_reject_duplicate_outcomes() {
    let database = Database::new();
    let mut history = database.open();
    history
        .commit(&[begin(1, b"first"), begin(2, b"second"), end(3, 1)])
        .unwrap();
    assert!(history.commit(&[end(4, 1)]).is_err());
    assert!(history.commit(&[end(4, 99)]).is_err());
    assert_eq!(history.watermark("shell-one").unwrap(), 3);
}

#[test]
fn shared_snapshot_survives_new_history_and_pages_without_duplicates() {
    let database = Database::new();
    let mut history = database.open();
    history
        .commit(&[
            begin(1, b"git status"),
            begin(2, b"great result"),
            begin(3, b"git diff"),
        ])
        .unwrap();
    let frozen = Index::new(1, history.commands().unwrap());
    assert_eq!(frozen.suggest(b"git").unwrap().as_ref(), b"git diff");
    history.commit(&[begin(4, b"git log")]).unwrap();
    assert_eq!(frozen.suggest(b"git").unwrap().as_ref(), b"git diff");
    let mut cursor = Cursor::default();
    let mut seen = Vec::new();
    loop {
        let page = frozen.search(b"gt", cursor, 1);
        assert_eq!(page.generation, 1);
        seen.extend(page.commands.into_iter().map(|text| text.to_vec()));
        if let Some(next) = page.next {
            cursor = next;
        } else {
            break;
        }
    }
    assert_eq!(
        seen,
        vec![
            b"git diff".to_vec(),
            b"great result".to_vec(),
            b"git status".to_vec()
        ]
    );
}

#[test]
fn millisecond_wire_times_preserve_second_based_histdb_queries() {
    let database = Database::new();
    let mut history = database.open();
    let mut event = begin(1, b"precise clock");
    if let EventKind::Begin { started, .. } = &mut event.kind {
        *started = 1999;
    }
    let mut finished = end(2, 1);
    if let EventKind::End { finished, .. } = &mut finished.kind {
        *finished = 2001;
    }
    history.commit(&[event, finished]).unwrap();
    let connection = rusqlite::Connection::open(&database.0).unwrap();
    let times:(i64,i64,i64,i64)=connection.query_row(
        "SELECT start_time,duration,started_ms,finished_ms FROM history JOIN flazsh_timing ON history.id=history_id",[],
        |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))
    ).unwrap();
    assert_eq!(times, (1, 0, 1999, 2001));
}

fn assert_same_usage(left: &flazsh_history::Corpus, right: &flazsh_history::Corpus) {
    let summary = |corpus: &flazsh_history::Corpus| -> Vec<(i64, Vec<u8>, u64, i64)> {
        corpus
            .usage()
            .iter()
            .map(|usage| {
                (
                    usage.command_id,
                    usage.text.to_vec(),
                    usage.occurrences,
                    usage.last_seen,
                )
            })
            .collect()
    };
    assert_eq!(summary(left), summary(right));
    for (left, right) in left.usage().iter().zip(right.usage()) {
        // Appended rows are scored at their own start time, full loads per day bucket.
        assert!((left.short_count - right.short_count).abs() <= 1e-4 * right.short_count);
        assert!((left.long_count - right.long_count).abs() <= 1e-4 * right.long_count);
    }
}

#[test]
fn incremental_corpus_matches_a_full_load_and_reloads_after_deletes() {
    let database = Database::new();
    let mut history = database.open();
    history
        .commit(&[begin(1, b"git status"), begin(2, b"cargo test")])
        .unwrap();
    let reader = History::open_readonly(&database.0).unwrap();
    let mut corpus = reader.corpus(100).unwrap();
    assert!(
        !reader.advance(&mut corpus, 100).unwrap(),
        "nothing appended"
    );
    history
        .commit(&[begin(3, b"git status"), begin(4, b"ls -la")])
        .unwrap();
    assert!(reader.advance(&mut corpus, 200_000).unwrap());
    assert_eq!(corpus.scored_at(), 200_000);
    assert_same_usage(&corpus, &reader.corpus(200_000).unwrap());
    rusqlite::Connection::open(&database.0)
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys=OFF;
             DELETE FROM history WHERE command_id=(SELECT id FROM commands WHERE argv='git status');",
        )
        .unwrap();
    assert!(
        reader.advance(&mut corpus, 200_000).unwrap(),
        "deletes reload"
    );
    assert_same_usage(&corpus, &reader.corpus(200_000).unwrap());
    assert!(corpus
        .usage()
        .iter()
        .all(|usage| &*usage.text != b"git status"));
}
