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
    let summary = |corpus: &flazsh_history::Corpus| -> Vec<(i64, Vec<u8>, u64, i64, u32)> {
        corpus
            .usage()
            .iter()
            .map(|usage| {
                (
                    usage.command_id,
                    usage.text.to_vec(),
                    usage.occurrences,
                    usage.last_seen,
                    usage.not_found,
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

fn finish(sequence: u64, begin_sequence: u64, exit_status: i32) -> Event {
    Event {
        session: "shell-one".into(),
        sequence,
        kind: EventKind::End {
            begin_sequence,
            exit_status,
            finished: 20000,
        },
    }
}

#[test]
fn forget_erases_settled_runs_keeps_replayable_and_running_ones_and_readers_reload() {
    let database = Database::new();
    let mut history = database.open();
    history
        .commit(&[
            begin(1, b"exitr"),
            finish(2, 1, 127),
            begin(3, b"exit"),
            finish(4, 3, 0),
            begin(5, b"exitr"),
        ])
        .unwrap();
    // Sequence 6 is outstanding, so 7 and 8 sit above the watermark.
    history
        .commit(&[begin(7, b"exitr"), finish(8, 7, 127)])
        .unwrap();
    let reader = History::open_readonly(&database.0).unwrap();
    let mut corpus = reader.corpus(100).unwrap();
    let runs = history.command_runs().unwrap();
    let texts: Vec<_> = runs.iter().map(|run| run.text.as_slice()).collect();
    assert_eq!(texts, [&b"exitr"[..], b"exit"], "most recent first");
    assert_eq!((runs[0].runs, runs[0].not_found), (3, 2));
    let typo = runs[0].id;

    let forgotten = history.forget(&[typo]).unwrap();
    assert_eq!(
        (forgotten.commands, forgotten.runs, forgotten.kept),
        (0, 1, 2),
        "the running and the replayable run stay"
    );
    // The running command's END still finds its BEGIN; the watermark closes.
    let watermarks = history.commit(&[finish(6, 5, 127)]).unwrap();
    assert_eq!(watermarks[0].sequence, 8);
    let forgotten = history.forget(&[typo]).unwrap();
    assert_eq!(
        (forgotten.commands, forgotten.runs, forgotten.kept),
        (1, 2, 0)
    );
    assert_eq!(history.forget(&[typo]).unwrap(), Default::default());

    let runs = history.command_runs().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!((runs[0].text.as_slice(), runs[0].runs), (&b"exit"[..], 1));
    assert!(reader.advance(&mut corpus, 100).unwrap(), "deletes reload");
    assert!(corpus.usage().iter().all(|usage| &*usage.text != b"exitr"));
    // A new run of the same text records normally after its row was erased.
    history.commit(&[begin(9, b"exitr")]).unwrap();
    assert_eq!(history.command_runs().unwrap().len(), 2);
}

#[test]
fn a_late_127_reaches_the_corpus_incrementally_and_after_a_full_load() {
    let database = Database::new();
    let mut history = database.open();
    let reader = History::open_readonly(&database.0).unwrap();
    let not_found = |corpus: &flazsh_history::Corpus, text: &[u8]| {
        let usage = corpus.usage().iter().find(|usage| &*usage.text == text);
        usage.map(|usage| (usage.occurrences, usage.not_found))
    };
    history
        .commit(&[begin(1, b"git status"), finish(2, 1, 0)])
        .unwrap();
    let mut corpus = reader.corpus(100).unwrap();
    // The typo's BEGIN lands before its END: folded while its status is unknown.
    history.commit(&[begin(3, b"cladue")]).unwrap();
    assert!(reader.advance(&mut corpus, 100).unwrap());
    assert_eq!(not_found(&corpus, b"cladue"), Some((1, 0)));
    // A full load taken now must also remember the unfinished run.
    let mut reloaded = reader.corpus(100).unwrap();
    history.commit(&[finish(4, 3, 127)]).unwrap();
    assert!(reader.advance(&mut corpus, 100).unwrap(), "END settles it");
    assert!(reader.advance(&mut reloaded, 100).unwrap());
    assert_eq!(not_found(&corpus, b"cladue"), Some((1, 1)));
    assert_same_usage(&corpus, &reader.corpus(100).unwrap());
    assert_same_usage(&reloaded, &corpus);
    assert!(!reader.advance(&mut corpus, 100).unwrap(), "settled once");
    // A run that finishes normally changes nothing it need not.
    history.commit(&[begin(5, b"git status")]).unwrap();
    assert!(reader.advance(&mut corpus, 100).unwrap());
    history.commit(&[finish(6, 5, 1)]).unwrap();
    assert!(!reader.advance(&mut corpus, 100).unwrap());
    assert_eq!(not_found(&corpus, b"git status"), Some((2, 0)));
    // Once it runs for real, the command is found again.
    history
        .commit(&[begin(7, b"cladue"), finish(8, 7, 0)])
        .unwrap();
    assert!(reader.advance(&mut corpus, 100).unwrap());
    assert_eq!(not_found(&corpus, b"cladue"), Some((2, 1)));
    assert_same_usage(&corpus, &reader.corpus(100).unwrap());
}

#[test]
fn a_wal_grown_behind_a_reader_shrinks_back_under_the_limit_with_every_row_kept() {
    let database = Database::new();
    let mut history = database.open();
    let wal = database.0.with_extension("db-wal");
    let command = vec![b'x'; 16 * 1024];
    let mut sequence = 0;
    let mut write = |history: &mut History, count: u64| {
        for _ in 0..count {
            sequence += 2;
            history
                .commit(&[begin(sequence - 1, &command), end(sequence, sequence - 1)])
                .unwrap();
        }
    };
    // A reader holds a snapshot, so no checkpoint can reset the WAL meanwhile.
    let reader = rusqlite::Connection::open(&database.0).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM history", [], |row| row.get(0))
        .unwrap();
    write(&mut history, 400);
    let grown = std::fs::metadata(&wal).unwrap().len();
    assert!(grown > flazsh_history::WAL_LIMIT_BYTES as u64, "{grown}");
    reader.execute_batch("COMMIT").unwrap();
    drop(reader);
    // The file has other writers (the utility ledger, the hints store), and the
    // writer that restarts the log truncates it to its own limit. So the writes
    // after the release go through another counted connection, not History.
    let other =
        flazsh_history::Lean::new(rusqlite::Connection::open(&database.0).unwrap()).unwrap();
    other
        .execute_batch("CREATE TABLE IF NOT EXISTS ledger(blob BLOB)")
        .unwrap();
    for _ in 0..300 {
        other
            .execute("INSERT INTO ledger(blob) VALUES(zeroblob(16384))", [])
            .unwrap();
    }
    let after = std::fs::metadata(&wal).unwrap().len();
    assert!(
        after <= flazsh_history::WAL_LIMIT_BYTES as u64,
        "{after} after {grown}"
    );
    drop(history);
    let reopened = rusqlite::Connection::open(&database.0).unwrap();
    let rows: i64 = reopened
        .query_row("SELECT count(*) FROM history", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 400);
}

/// The history file holds every command typed: owner-only, whatever the umask, like zsh's own.
#[test]
fn history_files_are_owner_only_new_or_inherited_and_a_read_only_file_stays_read_only() {
    use std::os::unix::fs::PermissionsExt;
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let chmod = |path: &std::path::Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    let sibling = |database: &Database, suffix: &str| {
        let mut name = database.0.clone().into_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };

    // A new database, its WAL and its shared memory, under the usual 022 umask.
    let fresh = Database::new();
    let mut history = fresh.open();
    history.commit(&[begin(1, b"export TOKEN=secret")]).unwrap();
    for suffix in ["", "-wal", "-shm"] {
        assert_eq!(
            mode(&sibling(&fresh, suffix)),
            0o600,
            "new history.db{suffix}"
        );
    }
    drop(history);

    // Files an older daemon left world-readable are tightened by the next open.
    let old = Database::new();
    let history = old.open();
    for suffix in ["", "-wal", "-shm"] {
        chmod(&sibling(&old, suffix), 0o644);
    }
    let again = old.open();
    for suffix in ["", "-wal", "-shm"] {
        assert_eq!(
            mode(&sibling(&old, suffix)),
            0o600,
            "old history.db{suffix}"
        );
    }
    drop((history, again));

    // Owner bits are never added: a read-only file stays read-only.
    chmod(&old.0, 0o444);
    let _ = History::open(&old.0);
    assert_eq!(mode(&old.0), 0o400);
    chmod(&old.0, 0o600);

    // A path that names a directory by mistake is not a history file: its mode stays.
    let directory = old.0.parent().unwrap();
    chmod(directory, 0o755);
    assert!(History::open(directory).is_err());
    assert_eq!(mode(directory), 0o755);
}

#[test]
fn forgotten_text_is_in_no_page_of_the_database_or_its_wal() {
    let database = Database::new();
    let mut history = database.open();
    history
        .commit(&[
            begin(1, b"export TOKEN=forgotten-words-xker"),
            finish(2, 1, 0),
            begin(3, b"ls"),
            finish(4, 3, 0),
        ])
        .unwrap();
    let id = history.command_runs().unwrap()[1].id;
    history.forget(&[id]).unwrap();
    for suffix in ["", "-wal"] {
        let mut name = database.0.as_os_str().to_owned();
        name.push(suffix);
        let bytes = std::fs::read(&name).unwrap_or_default();
        assert!(
            !bytes.windows(17).any(|w| w == b"forgotten-words-x"),
            "marker left in {suffix:?}"
        );
    }
}

#[test]
fn negative_timestamp_is_named_not_an_overflow() {
    let database = Database::new();
    let mut history = database.open();
    let mut early = begin(1, b"ls");
    if let EventKind::Begin { started, .. } = &mut early.kind {
        *started = -5;
    }
    let error = history.commit(&[early]).unwrap_err().to_string();
    assert!(error.contains("negative timestamp"), "{error}");
    let mut late = end(2, 1);
    if let EventKind::End { finished, .. } = &mut late.kind {
        *finished = -1;
    }
    let error = history.commit(&[late]).unwrap_err().to_string();
    assert!(error.contains("negative timestamp"), "{error}");
}

/// Rows stamped ahead of the reader's clock (client clock ahead, NTP step back) are folded
/// in at once and scored as if run now: `advance` used to skip them and then move past their
/// ids, so they stayed out of Up/Down, completion and search until a restart.
#[test]
fn future_started_rows_reach_the_corpus_at_once() {
    let database = Database::new();
    let mut history = database.open();
    history.commit(&[begin(1, b"git status")]).unwrap();
    let reader = History::open_readonly(&database.0).unwrap();
    let now = 100;
    let mut corpus = reader.corpus(now).unwrap();
    // Started at 105 s, 110 s and 150 s: all ahead of the reader's 100 s.
    let at = |sequence: u64, command: &[u8], seconds: i64| {
        let mut event = begin(sequence, command);
        if let EventKind::Begin { started, .. } = &mut event.kind {
            *started = seconds * 1000;
        }
        event
    };
    history
        .commit(&[at(2, b"cargo test", 105), at(3, b"make lint", 110)])
        .unwrap();
    history.commit(&[at(4, b"cargo test", 150)]).unwrap();
    assert!(reader.advance(&mut corpus, now).unwrap());
    let texts = |corpus: &flazsh_history::Corpus| -> Vec<Vec<u8>> {
        corpus.usage().iter().map(|u| u.text.to_vec()).collect()
    };
    assert_eq!(
        texts(&corpus),
        vec![
            b"cargo test".to_vec(),
            b"git status".to_vec(),
            b"make lint".to_vec()
        ]
    );
    for usage in corpus.usage() {
        // Scored at age zero at most: never more than one full count per run.
        assert!(
            usage.short_count <= usage.occurrences as f64 + 1e-9,
            "{usage:?}"
        );
    }
    assert!(!reader.advance(&mut corpus, 200).unwrap(), "nothing new");
    let full = reader.corpus(now).unwrap();
    assert_eq!(texts(&full), texts(&corpus), "a restart sees the same rows");
}
