//! Read-only corpus benchmark; this measures compute, not end-to-end terminal RTT.
use flazsh_history::{
    search::{Cursor, Index},
    History,
};
use std::{hint::black_box, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("pass an existing histdb path")?;
    let started = Instant::now();
    let history = History::open_readonly(path)?;
    let commands = history.commands()?;
    let count = commands.len();
    let index = Index::new(1, commands);
    let load_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut suggestions = Vec::with_capacity(30000);
    let mut pages = Vec::with_capacity(3000);
    for i in 0..30000 {
        let query: &[u8] = [
            b"git".as_slice(),
            b"cargo",
            b"cd ",
            b"python",
            b"ls",
            b"nonexistentprefix",
        ][i % 6];
        let started = Instant::now();
        black_box(index.suggest(black_box(query)));
        suggestions.push(started.elapsed().as_nanos());
    }
    for i in 0..3000 {
        let query: &[u8] = [b"git".as_slice(), b"gt", b"cd", b"zzzzzzzz"][i % 4];
        let started = Instant::now();
        black_box(index.search(black_box(query), Cursor::default(), 20));
        pages.push(started.elapsed().as_nanos());
    }
    suggestions.sort_unstable();
    pages.sort_unstable();
    println!("{{\"scope\":\"library_compute_only\",\"unique_commands\":{count},\"load_ms\":{load_ms:.3},\"suggest_p50_us\":{:.3},\"suggest_p99_us\":{:.3},\"search_page_p50_us\":{:.3},\"search_page_p99_us\":{:.3}}}",
        percentile(&suggestions,50),percentile(&suggestions,99),percentile(&pages,50),percentile(&pages,99));
    Ok(())
}

fn percentile(samples: &[u128], percent: usize) -> f64 {
    samples[(samples.len() - 1) * percent / 100] as f64 / 1000.0
}
