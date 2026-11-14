use flazsh_prompt::{
    background::{GitJob, GitResult, Snapshot},
    cache::Cache,
    DirectoryFacts,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

fn finish(job: GitJob) -> GitResult {
    GitResult {
        directory: job.directory,
        generation: job.generation,
        elapsed: Duration::ZERO,
        result: Ok(Snapshot {
            worktree: None,
            project: None,
            git: None,
            directory: DirectoryFacts::default(),
            has_envrc: false,
        }),
    }
}
#[test]
fn concurrent_shells_share_one_refresh_and_negative_repository_cache() {
    let mut cache = Cache::default();
    let now = Instant::now();
    let mut jobs = Vec::new();
    for _ in 0..300 {
        let value = cache.lookup(Path::new("/project"), now, |job| {
            jobs.push(job);
            true
        });
        assert!(value.stale && value.snapshot.is_none());
    }
    assert_eq!(jobs.len(), 1);
    assert!(cache.complete(finish(jobs.pop().unwrap()), now));
    let value = cache.lookup(Path::new("/project"), now, |_| {
        panic!("fresh cache must not submit")
    });
    assert!(!value.stale && value.snapshot.unwrap().git.is_none());
}
#[test]
fn stale_snapshots_survive_refresh_failure_and_retry_is_rate_limited() {
    let mut cache = Cache::default();
    let now = Instant::now();
    let path = Path::new("/project");
    let mut jobs = Vec::new();
    cache.lookup(path, now, |job| {
        jobs.push(job);
        true
    });
    cache.complete(finish(jobs.pop().unwrap()), now);
    let later = now + Duration::from_secs(3);
    let value = cache.lookup(path, later, |job| {
        jobs.push(job);
        true
    });
    assert!(value.stale && value.snapshot.is_some());
    let mut result = finish(jobs.pop().unwrap());
    result.result = Err("repository temporarily unavailable".into());
    cache.complete(result, later);
    let value = cache.lookup(path, later, |_| panic!("retry too soon"));
    assert!(value.stale && value.snapshot.is_some());
}
#[test]
fn invalidation_rejects_old_generation_and_full_queue_does_not_wedge_entry() {
    let mut cache = Cache::default();
    let now = Instant::now();
    let path = Path::new("/project");
    let mut jobs = Vec::new();
    cache.lookup(path, now, |job| {
        jobs.push(job);
        true
    });
    cache.invalidate(path, now);
    assert!(!cache.complete(finish(jobs.pop().unwrap()), now));
    cache.lookup(path, now, |_| false);
    cache.lookup(path, now, |_| panic!("retry too soon"));
    cache.lookup(path, now + Duration::from_secs(1), |job| {
        jobs.push(job);
        true
    });
    assert_eq!(jobs.len(), 1);
}
#[test]
fn capacity_is_bounded_even_when_all_entries_are_pending() {
    let mut cache = Cache::default();
    let now = Instant::now();
    let mut submitted = 0;
    for index in 0..1000 {
        cache.lookup(Path::new(&format!("/project/{index}")), now, |_| {
            submitted += 1;
            true
        });
    }
    assert_eq!(submitted, 256);
}
#[test]
fn watched_snapshot_ages_silently_and_only_events_mark_it_stale() {
    let mut cache = Cache::default();
    let now = Instant::now();
    let path = Path::new("/project");
    let mut jobs = Vec::new();
    cache.lookup_covered(path, now, false, |job| {
        jobs.push(job);
        true
    });
    cache.complete(finish(jobs.pop().unwrap()), now);
    // Past FRESH_FOR but covered: served as fresh, no refresh, no marker.
    let value = cache.lookup_covered(path, now + Duration::from_secs(10), true, |_| {
        panic!("covered snapshot must not refresh inside the safety interval")
    });
    assert!(!value.stale && value.snapshot.is_some());
    // Safety revalidation runs, but stays unmarked while it is in flight.
    let later = now + Duration::from_secs(40);
    let value = cache.lookup_covered(path, later, true, |job| {
        jobs.push(job);
        true
    });
    assert!(!value.stale && jobs.len() == 1);
    assert!(cache.complete(finish(jobs.pop().unwrap()), later));
    // A real change is stale until its refresh lands.
    cache.invalidate(path, later);
    let value = cache.lookup_covered(path, later, true, |job| {
        jobs.push(job);
        true
    });
    assert!(value.stale && jobs.len() == 1);
    assert!(cache.complete(finish(jobs.pop().unwrap()), later));
    let value = cache.lookup_covered(path, later, true, |_| panic!("fresh"));
    assert!(!value.stale);
}
