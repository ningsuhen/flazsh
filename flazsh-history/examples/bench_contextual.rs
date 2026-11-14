//! Offline compute benchmark only. Reads live history without writing/exporting it.
use flazsh_history::{suggest::Catalog, History};
use std::{
    hint::black_box,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("pass an existing histdb path")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let started = Instant::now();
    let history = History::open_readonly(path)?;
    let usage = history.suggestion_usage(now, None)?;
    let count = usage.len();
    let catalog = Catalog::new(1, now, usage);
    let snapshot = catalog.prepare(1, &[]);
    let prepare_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut samples = Vec::with_capacity(30000);
    let mut offered = 0;
    for i in 0..30000 {
        let query = [b"cl".as_slice(), b"git", b"cargo", b"cd ", b"python", b"ls"][i % 6];
        let started = Instant::now();
        offered += usize::from(black_box(snapshot.suggest(black_box(query))).is_some());
        samples.push(started.elapsed().as_nanos());
    }
    samples.sort_unstable();
    println!("{{\"scope\":\"contextual_library_compute_only\",\"commands\":{count},\"prepare_ms\":{prepare_ms:.3},\"query_p50_us\":{:.3},\"query_p99_us\":{:.3},\"offered_queries\":{offered},\"queries\":30000}}",
        samples[(samples.len()-1)*50/100] as f64/1000.0,samples[(samples.len()-1)*99/100] as f64/1000.0);
    Ok(())
}
