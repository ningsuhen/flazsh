//! Durability: kill -9 mid-commit and a torn WAL tail on a temp DB never lose an acked event.
//! The test re-runs its own binary as the writer, so the kill is a real SIGKILL.
use flazsh_history::{Event, EventKind, History};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const SESSION: &str = "power-cut";
const BATCH: u64 = 8;
const ROUNDS: u32 = 6;

fn events(first: u64) -> Vec<Event> {
    (first..first + BATCH)
        .map(|sequence| Event {
            session: SESSION.into(),
            sequence,
            kind: EventKind::Begin {
                command: format!("echo {sequence}").into_bytes(),
                host: b"host".to_vec(),
                directory: b"/project".to_vec(),
                started: sequence as i64 * 1000,
            },
        })
        .collect()
}

/// Child mode: commit forever, print the watermark after each acked commit.
fn write_until_killed(database: &Path) -> ! {
    let mut history = History::open(database).unwrap();
    let mut next = history.watermark(SESSION).unwrap() + 1;
    let mut out = std::io::stdout();
    loop {
        for mark in history.commit(&events(next)).unwrap() {
            writeln!(out, "{}", mark.sequence).unwrap();
            out.flush().unwrap();
        }
        next += BATCH;
    }
}

/// Start the writer, let it ack a few batches plus a random slice of the next, SIGKILL it.
/// Returns the last sequence the writer reported acked.
fn run_and_kill(database: &Path, round: u32) -> u64 {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "writer", "--nocapture", "--ignored"])
        .env("POWER_CUT_DB", database)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    let mut acked = 0;
    let mut seen = 0;
    let mut line = String::new();
    while seen < 5 + round * 3 {
        line.clear();
        assert!(
            lines.read_line(&mut line).unwrap() > 0,
            "writer exited early"
        );
        if let Ok(sequence) = line.trim().parse::<u64>() {
            acked = sequence;
            seen += 1;
        }
    }
    // Land the kill at a different point inside the next commit each round.
    std::thread::sleep(std::time::Duration::from_micros(150 * u64::from(round) * 7));
    child.kill().unwrap();
    child.wait().unwrap();
    // Anything the pipe still holds was acked before the kill.
    while lines.read_line(&mut line).unwrap_or(0) > 0 {
        if let Ok(sequence) = line.trim().parse::<u64>() {
            acked = acked.max(sequence);
        }
        line.clear();
    }
    acked
}

/// A power cut mid-write leaves a partial frame after the last good one.
fn tear_wal(database: &Path, round: u32) {
    let wal = PathBuf::from(format!("{}-wal", database.display()));
    let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(&wal) else {
        return;
    };
    let torn: Vec<u8> = (0..(517 + round as usize * 331))
        .map(|i| (i * 31 + 7) as u8)
        .collect();
    file.write_all(&torn).unwrap();
}

#[test]
#[ignore = "child process of the power-cut test"]
fn writer() {
    write_until_killed(Path::new(&std::env::var("POWER_CUT_DB").unwrap()));
}

#[test]
fn acked_history_survives_kill_and_torn_wal() {
    let directory = std::env::temp_dir().join(format!("flazsh-power-cut-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let database = directory.join("history.db");
    let mut acked = 0;
    for round in 1..=ROUNDS {
        acked = acked.max(run_and_kill(&database, round));
        tear_wal(&database, round);

        let history = History::open(&database).unwrap();
        let integrity: String = history
            .connection()
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok", "round {round}");
        let watermark = history.watermark(SESSION).unwrap();
        assert!(
            watermark >= acked,
            "round {round}: watermark {watermark} < acked {acked}"
        );
        let rows: u64 = history
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM flazsh_events WHERE session=?1",
                [SESSION],
                |r| r.get::<_, i64>(0).map(|n| n as u64),
            )
            .unwrap();
        assert_eq!(
            rows, watermark,
            "round {round}: events are contiguous, none lost or doubled"
        );
        let present: u64 = history
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM flazsh_events WHERE session=?1 AND sequence<=?2",
                rusqlite::params![SESSION, acked as i64],
                |r| r.get::<_, i64>(0).map(|n| n as u64),
            )
            .unwrap();
        assert_eq!(
            present, acked,
            "round {round}: every acked sequence is stored"
        );
    }
    assert!(acked > 0);
    let _ = std::fs::remove_dir_all(directory);
}
