//! Prompt render budget as a test: a cached render stays under 0.25 ms p50 and 2.5 ms
//! p99. Compute only. Debug builds get a 20x wider ceiling; release holds the
//! stated numbers.
use flazsh_prompt::{
    render,
    types::{LoadLevel, Request},
    DirectoryFacts,
};
use std::{
    hint::black_box,
    time::{Duration, Instant},
};

#[test]
fn prompt_render_meets_p50_and_p99_budget() {
    let request = Request {
        pwd: "/project/src/module".into(),
        term_width: 120,
        ..Default::default()
    };
    let mut samples: Vec<Duration> = (0..2000)
        .map(|_| {
            let started = Instant::now();
            black_box(render::render(
                black_box(&request),
                "dev",
                0.5,
                LoadLevel::Normal,
                None,
                false,
                DirectoryFacts::default(),
            ));
            started.elapsed()
        })
        .collect();
    samples.sort_unstable();
    let at = |pct: usize| samples[(samples.len() - 1) * pct / 100];
    let k: u32 = if cfg!(debug_assertions) { 20 } else { 1 };
    assert!(
        at(50) <= Duration::from_micros(250) * k,
        "prompt p50 {:?} over budget (0.25 ms x{k})",
        at(50)
    );
    assert!(
        at(99) <= Duration::from_micros(2500) * k,
        "prompt p99 {:?} over budget (2.5 ms x{k})",
        at(99)
    );
}
