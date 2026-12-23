//! Idempotent local utility counters: no command, prefix, output or key bytes.
use crate::{Context, Error};
use flazsh_history::feedback::{Feedback, Metrics};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UtilityEvent {
    EligibleCommand,
    Episode(Feedback),
}
const MAX_LABELS: i64 = 1024;
pub(crate) struct LocalStore {
    connection: flazsh_history::Lean,
}
pub(crate) struct Record<'a> {
    pub session: &'a str,
    pub event_id: u64,
    pub event: &'a UtilityEvent,
}
impl LocalStore {
    pub fn open(path: &Path) -> Result<Self, Error> {
        let connection = flazsh_history::Lean::new(Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?)?;
        connection.execute_batch("PRAGMA synchronous=FULL; PRAGMA fullfsync=ON;
            CREATE TABLE IF NOT EXISTS flazsh_context_labels(project_root BLOB PRIMARY KEY,project_type TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS flazsh_utility_events(session TEXT NOT NULL,event_id INTEGER NOT NULL,payload BLOB NOT NULL,eligible INTEGER NOT NULL,shown INTEGER NOT NULL,useful INTEGER NOT NULL,saved INTEGER NOT NULL,corrections INTEGER NOT NULL,cancelled INTEGER NOT NULL,PRIMARY KEY(session,event_id));
            CREATE TABLE IF NOT EXISTS flazsh_gate_impressions(session TEXT NOT NULL,event_id INTEGER NOT NULL,permille INTEGER NOT NULL,PRIMARY KEY(session,event_id));")?;
        Ok(Self { connection })
    }
    /// Make room for one label. A full table used to refuse every new project root with Busy,
    /// failing CONTEXT there for good; worktrees are created and deleted constantly. Drop labels
    /// whose directory is gone; if every root still exists, drop the oldest.
    fn prune_labels(&self) -> Result<(), Error> {
        use std::os::unix::ffi::OsStrExt;
        // One transaction: this runs on the writer, and per-row commits are one fsync each.
        let transaction = self.connection.unchecked_transaction()?;
        let roots: Vec<Vec<u8>> = transaction
            .prepare("SELECT project_root FROM flazsh_context_labels")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let mut removed = 0;
        for root in roots {
            if !Path::new(std::ffi::OsStr::from_bytes(&root)).exists() {
                removed += transaction.execute(
                    "DELETE FROM flazsh_context_labels WHERE project_root=?1",
                    [root],
                )?;
            }
        }
        if removed == 0 {
            transaction.execute(
                "DELETE FROM flazsh_context_labels WHERE rowid=(SELECT MIN(rowid) FROM flazsh_context_labels)",
                [],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }
    pub fn label(&self, context: &Context) -> Result<bool, Error> {
        if let Some(kind) = &context.project_type {
            let root = crate::context::normalized_root(
                context.project_root.as_ref().unwrap_or(&context.directory),
            );
            let previous = self
                .connection
                .query_row(
                    "SELECT project_type FROM flazsh_context_labels WHERE project_root=?1",
                    [root],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            if previous.as_ref() == Some(kind) {
                return Ok(false);
            }
            let exists = previous.is_some();
            let count: i64 = self.connection.query_row(
                "SELECT COUNT(*) FROM flazsh_context_labels",
                [],
                |row| row.get(0),
            )?;
            if !exists && count >= MAX_LABELS {
                self.prune_labels()?;
            }
            self.connection.execute("INSERT INTO flazsh_context_labels(project_root,project_type) VALUES(?1,?2) ON CONFLICT(project_root) DO UPDATE SET project_type=excluded.project_type",params![root,kind])?;
        }
        Ok(context.project_type.is_some())
    }
    pub fn record(
        &mut self,
        session: &str,
        event_id: u64,
        event: &UtilityEvent,
    ) -> Result<(), Error> {
        self.record_batch(&[Record {
            session,
            event_id,
            event,
        }])
    }
    /// One FULL/fullfsync transaction for consecutive already-admitted counts.
    /// A conflict anywhere rolls back every new row; callers can then isolate
    /// their original records without changing replay/accounting semantics.
    pub fn record_batch(&mut self, records: &[Record<'_>]) -> Result<(), Error> {
        if records.len() > 128 {
            return Err(Error::Invalid("utility batch exceeds 128 events"));
        }
        for record in records {
            validate(record.session, record.event_id, record.event)?;
        }
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for record in records {
            let Record {
                session,
                event_id,
                event,
            } = record;
            let payload = payload(event);
            let previous = transaction
                .query_row(
                    "SELECT payload FROM flazsh_utility_events WHERE session=?1 AND event_id=?2",
                    params![session, *event_id as i64],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .optional()?;
            if let Some(previous) = previous {
                if previous != payload {
                    return Err(Error::Invalid("conflicting utility replay"));
                }
                continue;
            }
            let mut metrics = Metrics::default();
            match event {
                UtilityEvent::EligibleCommand => metrics.eligible_command(),
                UtilityEvent::Episode(feedback) => metrics.observe(feedback),
            }
            // The show gate's estimate when this ghost was shown, to check it against
            // what was accepted. Absent after a daemon restart; never part of the replay key.
            if let UtilityEvent::Episode(feedback) = event {
                let shown = &feedback.impression;
                let key = flazsh_history::suggest::ShownKey {
                    command_id: shown.candidate_id,
                    catalog_generation: shown.catalog_generation,
                    context_generation: shown.context_generation,
                    prefix_chars: shown.prefix_chars,
                };
                if let Some(permille) = flazsh_history::suggest::shown_estimate(&key) {
                    transaction.execute(
                        "INSERT OR IGNORE INTO flazsh_gate_impressions(session,event_id,permille) VALUES(?1,?2,?3)",
                        params![session, *event_id as i64, i64::from(permille)],
                    )?;
                }
            }
            transaction.execute("INSERT INTO flazsh_utility_events(session,event_id,payload,eligible,shown,useful,saved,corrections,cancelled) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![session,*event_id as i64,payload,metrics.eligible_commands as i64,metrics.shown_episodes as i64,metrics.useful_executed_accepts as i64,metrics.estimated_saved_keys,metrics.correction_actions as i64,metrics.cancelled_episodes as i64])?;
        }
        transaction.commit()?;
        Ok(())
    }
}
pub(crate) fn metrics(connection: &Connection) -> Result<Metrics, Error> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='flazsh_utility_events')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(Metrics::default());
    }
    Ok(connection.query_row("SELECT COALESCE(SUM(eligible),0),COALESCE(SUM(shown),0),COALESCE(SUM(useful),0),COALESCE(SUM(saved),0),COALESCE(SUM(corrections),0),COALESCE(SUM(cancelled),0) FROM flazsh_utility_events",[],|row|Ok(Metrics {eligible_commands:row.get::<_,i64>(0)?.max(0) as u64,shown_episodes:row.get::<_,i64>(1)?.max(0) as u64,useful_executed_accepts:row.get::<_,i64>(2)?.max(0) as u64,estimated_saved_keys:row.get(3)?,correction_actions:row.get::<_,i64>(4)?.max(0) as u64,cancelled_episodes:row.get::<_,i64>(5)?.max(0) as u64}))?)
}
pub(crate) fn validate(session: &str, event_id: u64, event: &UtilityEvent) -> Result<(), Error> {
    if session.is_empty() || session.len() > 128 || event_id == 0 || event_id > i64::MAX as u64 {
        return Err(Error::Invalid("utility event identity"));
    }
    if let UtilityEvent::Episode(feedback) = event {
        let shown = &feedback.impression;
        let expected = if feedback.executed_begin_sequence.is_some() {
            i64::from(feedback.retained_chars)
                - i64::from(feedback.accept_actions)
                - i64::from(feedback.correction_actions)
        } else {
            0
        };
        if shown.prefix_chars >= shown.candidate_chars
            || shown.shown_at_ms < 0
            || feedback.accepted_chars > shown.candidate_chars - shown.prefix_chars
            || feedback.retained_chars > feedback.accepted_chars
            || feedback.estimated_saved_keys != expected
            || (feedback.executed_begin_sequence.is_none() && feedback.retained_chars != 0)
            || feedback
                .executed_begin_sequence
                .is_some_and(|sequence| sequence == 0 || sequence > i64::MAX as u64)
        {
            return Err(Error::Invalid("inconsistent utility accounting"));
        }
    }
    Ok(())
}
fn payload(event: &UtilityEvent) -> Vec<u8> {
    let mut payload = vec![];
    match event {
        UtilityEvent::EligibleCommand => payload.push(0),
        UtilityEvent::Episode(feedback) => {
            payload.push(1);
            let shown = &feedback.impression;
            for value in [
                shown.episode_id,
                shown.candidate_id as u64,
                shown.policy_version,
                shown.catalog_generation,
                shown.context_generation,
                u64::from(shown.prefix_chars),
                u64::from(shown.candidate_chars),
                shown.shown_at_ms as u64,
                u64::from(feedback.accepted_chars),
                u64::from(feedback.retained_chars),
                u64::from(feedback.accept_actions),
                u64::from(feedback.correction_actions),
                feedback.executed_begin_sequence.unwrap_or(0),
                feedback.estimated_saved_keys as u64,
            ] {
                payload.extend_from_slice(&value.to_le_bytes());
            }
        }
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use flazsh_history::feedback::{Episode, Impression};
    use std::sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    };
    fn store() -> LocalStore {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!(
            "utility-batch-{}-{}.sqlite",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        drop(flazsh_history::History::open(&path).unwrap());
        LocalStore::open(&path).unwrap()
    }
    fn labels(store: &LocalStore) -> i64 {
        store
            .connection
            .query_row("SELECT COUNT(*) FROM flazsh_context_labels", [], |row| {
                row.get(0)
            })
            .unwrap()
    }
    fn typed(root: &std::path::Path) -> Context {
        use std::os::unix::ffi::OsStrExt;
        let mut context = Context::directory(root.as_os_str().as_bytes().to_vec());
        context.project_type = Some("rust".into());
        context
    }
    #[test]
    fn a_full_label_table_prunes_instead_of_refusing_a_new_project() {
        use std::os::unix::ffi::OsStrExt;
        let store = store();
        store.connection.execute_batch("BEGIN").unwrap();
        for i in 0..MAX_LABELS {
            store
                .connection
                .execute(
                    "INSERT INTO flazsh_context_labels VALUES(?1,'rust')",
                    [format!("/gone/worktree-{i}").into_bytes()],
                )
                .unwrap();
        }
        store.connection.execute_batch("COMMIT").unwrap();
        let live = std::env::temp_dir().join(format!("flazsh-label-{}", std::process::id()));
        std::fs::create_dir_all(live.join("oldest")).unwrap();
        assert!(
            store.label(&typed(&live)).unwrap(),
            "a new root is labelled, not refused"
        );
        assert_eq!(labels(&store), 1, "every label of a deleted root is pruned");
        // Every root still exists: the oldest label makes room.
        store
            .connection
            .execute_batch("DELETE FROM flazsh_context_labels; BEGIN")
            .unwrap();
        for i in 0..MAX_LABELS {
            let root = live.join(format!("r{i}"));
            std::fs::create_dir_all(&root).unwrap();
            store
                .connection
                .execute(
                    "INSERT INTO flazsh_context_labels VALUES(?1,'rust')",
                    [root.as_os_str().as_bytes()],
                )
                .unwrap();
        }
        store.connection.execute_batch("COMMIT").unwrap();
        assert!(store.label(&typed(&live.join("oldest"))).unwrap());
        assert_eq!(labels(&store), MAX_LABELS);
        let first: Option<Vec<u8>> = store
            .connection
            .query_row(
                "SELECT project_root FROM flazsh_context_labels WHERE project_root=?1",
                [live.join("r0").as_os_str().as_bytes()],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert!(first.is_none(), "the oldest label was dropped");
        std::fs::remove_dir_all(live).unwrap();
    }
    fn episode() -> UtilityEvent {
        let mut episode = Episode::shown(Impression {
            episode_id: 1,
            candidate_id: 1,
            policy_version: 2,
            catalog_generation: 1,
            context_generation: 0,
            prefix_chars: 4,
            candidate_chars: 12,
            shown_at_ms: 1,
        })
        .unwrap();
        episode.accept(8);
        UtilityEvent::Episode(episode.finish(Some(1), 8))
    }
    fn record(id: u64, event: &UtilityEvent) -> Record<'_> {
        Record {
            session: "fixture",
            event_id: id,
            event,
        }
    }
    #[test]
    fn an_impression_is_stored_with_the_gate_estimate_it_was_shown_with() {
        use flazsh_history::suggest::Suggestion;
        let shown = Suggestion {
            command_id: 31_337_001,
            text: std::sync::Arc::from(&b"cargo test --workspace"[..]),
            catalog_generation: 9,
            context_generation: 4,
            policy_version: flazsh_history::suggest::POLICY_VERSION,
            score: 9.0,
            gap: 4.0,
            candidates: 2,
            contextual: true,
        };
        assert!(shown.confident(b"carg"));
        let expected = (shown.show_probability(b"carg") * 1000.0).round() as i64;
        let impression = |candidate_id| Impression {
            episode_id: 1,
            candidate_id,
            policy_version: flazsh_history::suggest::POLICY_VERSION,
            catalog_generation: 9,
            context_generation: 4,
            prefix_chars: 4,
            candidate_chars: 22,
            shown_at_ms: 1,
        };
        let finished = |candidate_id| {
            let mut episode = Episode::shown(impression(candidate_id)).unwrap();
            episode.accept(18);
            UtilityEvent::Episode(episode.finish(Some(1), 18))
        };
        let mut store = store();
        store.record("gate", 1, &finished(31_337_001)).unwrap();
        // A ghost this process never showed (e.g. before a restart) is stored without one.
        store.record("gate", 2, &finished(31_337_002)).unwrap();
        let rows: Vec<(i64, i64)> = store
            .connection
            .prepare("SELECT event_id,permille FROM flazsh_gate_impressions ORDER BY event_id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![(1, expected)]);
    }
    #[test]
    fn utility_batch_is_atomic_and_replay_exact_including_conflicts_within_batch() {
        let mut store = store();
        let eligible = UtilityEvent::EligibleCommand;
        let episode = episode();
        store.record("fixture", 1, &eligible).unwrap();
        assert!(store
            .record_batch(&[record(2, &eligible), record(1, &episode)])
            .is_err());
        assert_eq!(metrics(&store.connection).unwrap().eligible_commands, 1);
        let batch = [
            record(2, &eligible),
            record(2, &eligible),
            record(3, &episode),
        ];
        store.record_batch(&batch).unwrap();
        let expected = Metrics {
            eligible_commands: 2,
            shown_episodes: 1,
            useful_executed_accepts: 1,
            estimated_saved_keys: 7,
            ..Metrics::default()
        };
        assert_eq!(metrics(&store.connection).unwrap(), expected);
        store.record_batch(&batch).unwrap();
        assert_eq!(metrics(&store.connection).unwrap(), expected);
        assert!(store
            .record_batch(&[record(4, &eligible), record(4, &episode)])
            .is_err());
        assert_eq!(metrics(&store.connection).unwrap(), expected);
    }
    #[test]
    fn utility_batch_storage_failure_rolls_back_and_retains_full_durability_settings() {
        let mut store = store();
        let eligible = UtilityEvent::EligibleCommand;
        assert_eq!(
            store
                .connection
                .query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            store
                .connection
                .query_row("PRAGMA fullfsync", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        store.connection.execute_batch("CREATE TRIGGER fail_count BEFORE INSERT ON flazsh_utility_events WHEN NEW.event_id=2 BEGIN SELECT RAISE(ABORT,'injected write failure'); END;").unwrap();
        assert!(store
            .record_batch(&[record(1, &eligible), record(2, &eligible)])
            .is_err());
        assert_eq!(metrics(&store.connection).unwrap(), Metrics::default());
        store
            .connection
            .execute_batch("DROP TRIGGER fail_count")
            .unwrap();
        store
            .record_batch(&[record(1, &eligible), record(2, &eligible)])
            .unwrap();
        assert_eq!(metrics(&store.connection).unwrap().eligible_commands, 2);
        let oversized: Vec<_> = (3..=131).map(|id| record(id, &eligible)).collect();
        assert!(store.record_batch(&oversized).is_err());
        assert_eq!(metrics(&store.connection).unwrap().eligible_commands, 2);
    }
    #[test]
    fn queued_utility_failure_retries_original_callers_in_order_without_false_acks() {
        let mut store = store();
        let eligible = UtilityEvent::EligibleCommand;
        store.record("fixture", 1, &eligible).unwrap();
        let queued = Arc::new(AtomicUsize::new(0));
        let mut batch = Vec::new();
        let mut replies = Vec::new();
        for (event_id, event) in [(2, eligible.clone()), (1, episode()), (3, eligible)] {
            let request = crate::Request::RecordUtility {
                session: "fixture".into(),
                event_id,
                event,
            };
            let bytes = crate::validate(&request).unwrap() + std::mem::size_of::<crate::Pending>();
            queued.fetch_add(bytes, Ordering::AcqRel);
            let (reply, receive) = tokio::sync::oneshot::channel();
            batch.push(crate::Pending {
                cancellation: None,
                request,
                reply,
                permit: crate::QueuePermit {
                    bytes,
                    queued: Arc::clone(&queued),
                },
            });
            replies.push(receive);
        }
        crate::utility_queued(Some(&mut store), batch);
        let mut replies = replies.into_iter();
        assert!(matches!(
            replies.next().unwrap().blocking_recv().unwrap(),
            Ok(crate::Response::UtilityRecorded)
        ));
        assert!(matches!(
            replies.next().unwrap().blocking_recv().unwrap(),
            Err(Error::Invalid("conflicting utility replay"))
        ));
        assert!(matches!(
            replies.next().unwrap().blocking_recv().unwrap(),
            Ok(crate::Response::UtilityRecorded)
        ));
        assert_eq!(metrics(&store.connection).unwrap().eligible_commands, 3);
        assert_eq!(metrics(&store.connection).unwrap().shown_episodes, 0);
        assert_eq!(queued.load(Ordering::Acquire), 0);
    }
}
