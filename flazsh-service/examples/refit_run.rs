//! One refit over a history copy, as the daemon runs it; prints the summary and the time.
//! It writes `<history>.gate*` beside the copy, so never point it at the live history.
//!     cargo run --release -p flazsh-service --example refit_run -- <history-copy.db>
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: refit_run <history-copy.db>")?;
    let started = std::time::Instant::now();
    let decision = flazsh_service::refit::run(std::path::Path::new(&path), 0)?;
    println!(
        "{} | {:.1} s",
        decision.summary(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
