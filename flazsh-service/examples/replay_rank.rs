//! Replay the ranker over a history copy and print counts only (never command text).
//!     cargo run --release -p flazsh-service --example replay_rank -- <history-copy.db> [days] [samples]
use flazsh_service::replay::{evaluate, Options};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = args
        .first()
        .ok_or("usage: replay_rank <history-copy.db> [days] [samples] [features.csv]")?;
    let options = Options {
        days: args.get(1).map_or(Ok(14), |value| value.parse())?,
        samples: args.get(2).map_or(Ok(1000), |value| value.parse())?,
        prefixes: if std::env::var("REPLAY_TOP_LONG").is_ok() {
            (1..=12).collect()
        } else {
            vec![1, 2, 3, 5, 8]
        },
        features: args
            .get(3)
            .filter(|path| *path != "-")
            .map(std::path::PathBuf::from),
        gate: std::env::var("REPLAY_GATE").as_deref() != Ok("0"),
        rows: false,
        windowed: std::env::var("REPLAY_WINDOW").as_deref() != Ok("0"),
        cache: None,
        identity: String::new(),
        stable_sample: false,
        top_long: std::env::var("REPLAY_TOP_LONG")
            .ok()
            .and_then(|value| value.parse().ok()),
    };
    let started = std::time::Instant::now();
    let report = evaluate(std::path::Path::new(path), &options)?;
    println!(
        "holdout runs {} | scored {} | {:.1} s",
        report.holdout_runs,
        report.scored_runs,
        started.elapsed().as_secs_f64()
    );
    if options.top_long.is_some() {
        println!("prefix  cases  ghost  ghost-right  gate-shown  gate-right");
        for (length, stats) in &report.by_prefix {
            println!(
                "{length:>6} {:>6} {:>6} {:>12} {:>11} {:>11}",
                stats.cases, stats.ghosts, stats.ghosts_right, stats.shown, stats.correct
            );
        }
        return Ok(());
    }
    println!("prefix  cases  shown%  correct%  correct-of-shown%  false-show%");
    for (length, stats) in &report.by_prefix {
        let pct = |part: u64, whole: u64| {
            if whole == 0 {
                0.0
            } else {
                100.0 * part as f64 / whole as f64
            }
        };
        println!(
            "{length:>6} {:>6} {:>7.1} {:>9.1} {:>18.1} {:>12.1}",
            stats.cases,
            pct(stats.shown, stats.cases),
            pct(stats.correct, stats.cases),
            pct(stats.correct, stats.shown),
            pct(stats.shown - stats.correct, stats.cases),
        );
    }
    println!(
        "keystrokes saved (first correct prefix): {:.1}% of {} typed",
        if report.typed == 0 {
            0.0
        } else {
            100.0 * report.saved as f64 / report.typed as f64
        },
        report.typed
    );
    Ok(())
}
