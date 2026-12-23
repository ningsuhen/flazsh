//! Suggestion latency budget as a test: suggestion at most 1 ms p50 and 5 ms p99 with 300
//! clients querying one prepared snapshot. Compute only (no socket), a few thousand
//! queries, so it is cheap and stays on in CI. Debug builds run about 20x slower
//! than release, so they get a proportionally wider ceiling; release holds the
//! stated numbers.
use flazsh_history::suggest::{Catalog, Origin, Usage};
use std::{
    hint::black_box,
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CLIENTS: usize = 300;
const QUERIES_PER_CLIENT: usize = 10;
const COMMANDS: usize = 20_000;

fn scale() -> u32 {
    if cfg!(debug_assertions) {
        20
    } else {
        1
    }
}

fn corpus(now: i64) -> Vec<Usage> {
    let words = [
        "git", "cargo", "cd", "ls", "python", "docker", "kubectl", "ssh",
    ];
    (0..COMMANDS)
        .map(|i| {
            let count = 1 + (i % 17) as u64;
            Usage {
                command_id: i as i64,
                text: Arc::from(
                    format!(
                        "{} sub{} --flag{} path/{i}",
                        words[i % words.len()],
                        i % 31,
                        i % 7
                    )
                    .as_bytes(),
                ),
                occurrences: count,
                short_count: count as f64,
                long_count: count as f64,
                last_seen: now - (i % 5000) as i64,
                origin: Origin::Human,
                not_found: 0,
            }
        })
        .collect()
}

fn percentile(sorted: &[Duration], pct: usize) -> Duration {
    sorted[(sorted.len() - 1) * pct / 100]
}

#[test]
fn suggestion_meets_p50_and_p99_budget_at_300_clients() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let snapshot = Arc::new(Catalog::new(1, now, corpus(now)).prepare(1, &[]));
    let prefixes: [&[u8]; 6] = [b"gi", b"cargo ", b"cd s", b"py", b"docker s", b"ss"];
    let handles: Vec<_> = (0..CLIENTS)
        .map(|client| {
            let snapshot = Arc::clone(&snapshot);
            thread::spawn(move || {
                (0..QUERIES_PER_CLIENT)
                    .map(|n| {
                        let prefix = prefixes[(client + n) % prefixes.len()];
                        let started = Instant::now();
                        black_box(snapshot.suggest(black_box(prefix)));
                        started.elapsed()
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let mut samples: Vec<Duration> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    samples.sort_unstable();
    let (p50, p99) = (percentile(&samples, 50), percentile(&samples, 99));
    let k = scale();
    assert!(
        p50 <= Duration::from_millis(1) * k,
        "suggestion p50 {p50:?} over budget (1 ms x{k})"
    );
    assert!(
        p99 <= Duration::from_millis(5) * k,
        "suggestion p99 {p99:?} over budget (5 ms x{k})"
    );
}
