//! The snapshot file. Written by daemon capture.
//!
//! Contract the other tasks rely on:
//! - `Store::open(path)` creates the file if missing; WAL, `synchronous=NORMAL`.
//! - `Store::append(&Snapshot)` never blocks the reactor (the daemon calls it from
//!   `spawn_blocking`) and prunes rows older than 90 days.
//! - `Store::read_since(at_ms)` returns snapshots ordered by `at_ms`.
//! - `default_path()` is the file beside the history database.

use crate::model::{Histogram, Snapshot, BUCKETS};
use anyhow::{anyhow, Context};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Rows older than this (relative to the appended snapshot) are pruned.
const RETENTION_MS: i64 = 90 * 24 * 60 * 60 * 1000;
/// Writers share the file with readers (the dashboard); wait briefly rather than fail.
const BUSY_TIMEOUT: Duration = Duration::from_millis(500);

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS snapshots (
    at_ms INTEGER PRIMARY KEY,
    boot_ms INTEGER NOT NULL,
    build TEXT NOT NULL,
    counters TEXT NOT NULL,
    histograms TEXT NOT NULL
)";

/// SQLite-backed time series of [`Snapshot`] rows, one file shared by writer and readers.
pub struct Store {
    connection: Connection,
}

/// The snapshot file beside the history database.
pub fn default_path(history: &Path) -> PathBuf {
    history
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join("flazsh-metrics.db")
}

impl Store {
    /// Opens (creating if needed) the snapshot file at `path` in WAL mode and ensures the schema.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let connection = Connection::open(path)
            .with_context(|| format!("open snapshot file {}", path.display()))?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self { connection })
    }

    /// Replaces a row with the same `at_ms`, then prunes past the retention window.
    pub fn append(&self, snapshot: &Snapshot) -> anyhow::Result<()> {
        self.connection.execute(
            "INSERT OR REPLACE INTO snapshots (at_ms, boot_ms, build, counters, histograms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                snapshot.at_ms,
                snapshot.boot_ms,
                snapshot.build,
                encode_counters(&snapshot.counters),
                encode_histograms(&snapshot.histograms),
            ],
        )?;
        self.connection.execute(
            "DELETE FROM snapshots WHERE at_ms < ?1",
            params![snapshot.at_ms - RETENTION_MS],
        )?;
        Ok(())
    }

    /// Snapshots taken at or after `at_ms`, oldest first. A row that fails to parse is skipped.
    pub fn read_since(&self, at_ms: i64) -> anyhow::Result<Vec<Snapshot>> {
        let mut statement = self.connection.prepare(
            "SELECT at_ms, boot_ms, build, counters, histograms FROM snapshots
             WHERE at_ms >= ?1 ORDER BY at_ms",
        )?;
        let rows = statement.query_map(params![at_ms], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut snapshots = Vec::new();
        for row in rows {
            let (at_ms, boot_ms, build, counters, histograms) = row?;
            if let Ok((counters, histograms)) = decode(&counters, &histograms) {
                snapshots.push(Snapshot {
                    at_ms,
                    boot_ms,
                    build,
                    counters,
                    histograms,
                });
            }
        }
        Ok(snapshots)
    }
}

fn encode_counters(counters: &[(String, u64)]) -> String {
    counters
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn encode_histograms(histograms: &[(String, Histogram)]) -> String {
    histograms
        .iter()
        .map(|(name, histogram)| {
            let buckets = histogram
                .buckets
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            format!("{name}={buckets}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

type Decoded = (Vec<(String, u64)>, Vec<(String, Histogram)>);

fn decode(counters: &str, histograms: &str) -> anyhow::Result<Decoded> {
    let counters = counters
        .split_whitespace()
        .map(|token| {
            let (name, value) = token
                .split_once('=')
                .ok_or_else(|| anyhow!("counter without value"))?;
            Ok((name.to_owned(), value.parse()?))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let histograms = histograms
        .split_whitespace()
        .map(|token| {
            let (name, values) = token
                .split_once('=')
                .ok_or_else(|| anyhow!("histogram without buckets"))?;
            let parsed = values
                .split(',')
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>()?;
            let buckets: [u64; BUCKETS] = parsed
                .try_into()
                .map_err(|_| anyhow!("histogram {name} has the wrong bucket count"))?;
            Ok((name.to_owned(), Histogram { buckets }))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok((counters, histograms))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> PathBuf {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("metrics-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory.join("flazsh-metrics.db")
    }

    fn snapshot(at_ms: i64) -> Snapshot {
        let mut histogram = Histogram::default();
        histogram.buckets[3] = 7;
        histogram.buckets[BUCKETS - 1] = 1;
        Snapshot {
            at_ms,
            boot_ms: 1_000,
            build: "abc123def456".into(),
            counters: vec![("refreshes".into(), 4), ("git_jobs".into(), 9)],
            histograms: vec![("refresh".into(), histogram)],
        }
    }

    #[test]
    fn round_trips_every_field() {
        let path = temp_db("round-trip");
        let store = Store::open(&path).unwrap();
        let written = snapshot(5_000);
        store.append(&written).unwrap();
        assert_eq!(store.read_since(0).unwrap(), vec![written]);
        assert!(store.read_since(5_001).unwrap().is_empty());
    }

    #[test]
    fn prunes_rows_past_retention() {
        let path = temp_db("prune");
        let store = Store::open(&path).unwrap();
        store.append(&snapshot(1_000)).unwrap();
        store.append(&snapshot(RETENTION_MS + 2_000)).unwrap();
        let kept = store.read_since(0).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].at_ms, RETENTION_MS + 2_000);
    }

    #[test]
    fn skips_unparsable_rows() {
        let path = temp_db("unparsable");
        let store = Store::open(&path).unwrap();
        store.append(&snapshot(1_000)).unwrap();
        store
            .connection
            .execute(
                "INSERT INTO snapshots VALUES (2000, 1000, 'x', 'refreshes=oops', '')",
                [],
            )
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO snapshots VALUES (3000, 1000, 'x', '', 'refresh=1,2')",
                [],
            )
            .unwrap();
        store.append(&snapshot(4_000)).unwrap();
        let ats: Vec<i64> = store
            .read_since(0)
            .unwrap()
            .iter()
            .map(|s| s.at_ms)
            .collect();
        assert_eq!(ats, vec![1_000, 4_000]);
    }

    #[test]
    fn default_path_sits_beside_history() {
        assert_eq!(
            default_path(Path::new("/var/state/history.db")),
            PathBuf::from("/var/state/flazsh-metrics.db")
        );
    }
}
