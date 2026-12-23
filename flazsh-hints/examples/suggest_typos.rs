//! What hiding known typos does to autosuggestions, on a history copy:
//! `cargo run --release -p flazsh-hints --example suggest_typos -- <history copy>`.
//! Opens the copy read-write (it keeps the word summary there): never pass the live file.
use flazsh_hints::config::Mode;
use flazsh_hints::lane::boot;
use flazsh_hints::probe;
use flazsh_hints::text::printable;
use flazsh_history::suggest::{install_typo_judge, Catalog, Origin, TypoJudge, Usage};
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

fn percentile(sorted: &[u128], p: usize) -> u128 {
    sorted
        .get(sorted.len().saturating_sub(1) * p / 100)
        .copied()
        .unwrap_or(0)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("usage: suggest_typos <history copy>")?;
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut usage = Vec::new();
    let mut statement = conn.prepare(
        "SELECT c.id, c.argv, COUNT(*), MAX(h.start_time), SUM(h.exit_status = 127)
         FROM history h JOIN commands c ON c.id = h.command_id GROUP BY c.id",
    )?;
    let now = 1_800_000_000;
    for row in statement.query_map([], |row| {
        let text = row.get_ref(1)?.as_bytes()?.to_vec();
        let count: i64 = row.get(2)?;
        Ok(Usage {
            command_id: row.get(0)?,
            text: Arc::from(text.as_slice()),
            occurrences: count as u64,
            short_count: 0.0,
            long_count: count as f64,
            last_seen: row.get(3)?,
            origin: Origin::Human,
            not_found: row.get::<_, Option<i64>>(4)?.unwrap_or(0) as u32,
        })
    })? {
        usage.push(row?);
    }
    drop(statement);
    println!("# Suggest typos\n\n- commands: {}", usage.len());
    let by_count: HashMap<Arc<[u8]>, u64> = usage
        .iter()
        .map(|usage| (Arc::clone(&usage.text), usage.occurrences))
        .collect();
    let catalog = Catalog::new(1, now, usage);
    let snapshot = catalog.prepare(1, &[]);

    let started = Instant::now();
    let mut booted = boot(
        Some((path.as_ref(), true)),
        Mode::Show,
        &probe::search_path(),
    );
    let set = booted.brain.typos().expect("a first set");
    println!(
        "- boot {:?}, typo set {} keys",
        started.elapsed(),
        set.len()
    );

    // Distinct commands hidden, by program and typo word (no arguments).
    let mut hidden: HashMap<(Vec<u8>, Vec<u8>), (u64, u64)> = HashMap::new();
    let mut total = (0u64, 0u64);
    for (text, runs) in &by_count {
        if let Some((program, word)) = set.typo_in(text) {
            let entry = hidden.entry((program.to_vec(), word.to_vec())).or_default();
            entry.0 += 1;
            entry.1 += runs;
            total.0 += 1;
            total.1 += runs;
        }
    }
    println!(
        "- distinct commands hidden: {} ({} runs of {} commands)\n",
        total.0,
        total.1,
        by_count.len()
    );
    let mut top: Vec<_> = hidden.into_iter().collect();
    top.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(&b.0)));
    println!("| Program | Typo word | Distinct commands | Runs |\n|---|---|---|---|");
    for ((program, word), (commands, runs)) in top.iter().take(10) {
        println!(
            "| {} | {} | {commands} | {runs} |",
            printable(program),
            printable(word)
        );
    }

    // Query latency: prefixes of real commands, 3 to 12 characters.
    let texts: Vec<&Arc<[u8]>> = by_count.keys().collect();
    let mut prefixes = Vec::new();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    while prefixes.len() < 30_000 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let text = texts[(seed >> 33) as usize % texts.len()];
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let length = 3 + (seed >> 33) as usize % 10;
        if let Some(prefix) = text
            .get(..length)
            .filter(|p| std::str::from_utf8(p).is_ok())
        {
            prefixes.push(prefix.to_vec());
        }
    }
    let run = |label: &str| {
        let mut micros: Vec<u128> = Vec::with_capacity(prefixes.len());
        let mut answered = 0;
        for prefix in &prefixes {
            let clock = Instant::now();
            answered += usize::from(snapshot.suggest(prefix).is_some());
            micros.push(clock.elapsed().as_nanos());
        }
        micros.sort_unstable();
        println!(
            "- {label}: p50 {} ns, p99 {} ns, max {} ns; answered {answered} of {}",
            percentile(&micros, 50),
            percentile(&micros, 99),
            micros.last().copied().unwrap_or(0),
            prefixes.len()
        );
    };
    println!("\n## Suggestion query latency\n");
    install_typo_judge(None);
    run("no judge (before)");
    install_typo_judge(Some(set.clone() as Arc<dyn TypoJudge>));
    run("with judge (after)");
    install_typo_judge(None);
    run("no judge (repeat)");
    install_typo_judge(Some(set as Arc<dyn TypoJudge>));
    run("with judge (repeat)");
    Ok(())
}
