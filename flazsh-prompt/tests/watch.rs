use flazsh_prompt::{
    background::{collect, sample_system},
    cache::Service,
    types::Request,
    watch::{self, Invalidation, Plan},
};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.tmp");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(format!(
            "native-watch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
    fn repository(&self) -> git2::Repository {
        let repo = git2::Repository::init(&self.0).unwrap();
        std::fs::create_dir(self.0.join("src")).unwrap();
        std::fs::write(self.0.join("src/tracked"), "initial").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("src/tracked")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("fixture", "fixture@example.invalid").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "fixture", &tree, &[])
            .unwrap();
        drop(tree);
        repo
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn wait(label: &str, mut test: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !test() {
        assert!(
            Instant::now() < deadline,
            "native watcher deadline exceeded: {label}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_stats(label: &str, handle: &watch::Handle, test: impl Fn(watch::Stats) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let stats = handle.stats();
        if test(stats) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "native watcher deadline exceeded: {label}; {stats:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn native_file_and_index_changes_share_one_worktree_registration() {
    let fixture = Fixture::new();
    let repo = fixture.repository();
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    handle.register(Plan::discover(&fixture.0, Some(&fixture.0)));
    handle.register(Plan::discover(&fixture.0.join("src"), Some(&fixture.0)));
    wait("phase-38", || {
        handle.stats().worktrees == 1 && handle.stats().directories >= 1
    });
    if cfg!(target_os = "macos") {
        wait("phase-39", || handle.covered(&fixture.0));
    }
    handle.drain();
    std::fs::write(fixture.0.join("src/tracked"), "modified").unwrap();
    wait("worktree edit notification", || {
        handle
            .drain()
            .iter()
            .any(|event| matches!(event, Invalidation::Worktree(path) if path == &fixture.0))
    });
    assert_eq!(collect(&fixture.0).unwrap().git.unwrap().unstaged, 1);
    let mut index = repo.index().unwrap();
    index.add_path(Path::new("src/tracked")).unwrap();
    index.write().unwrap();
    wait("phase-45", || {
        handle
            .drain()
            .iter()
            .any(|event| matches!(event, Invalidation::Worktree(path) if path == &fixture.0))
    });
    assert_eq!(collect(&fixture.0).unwrap().git.unwrap().staged, 1);
    assert_eq!(handle.stats().worktrees, 1);
    assert!(handle.stats().directories <= 64);
    handle.invalidate_all();
    wait("phase-50", || {
        handle
            .drain()
            .iter()
            .any(|event| matches!(event, Invalidation::All))
    });
    assert!(handle.stats().overflows > 0);
}

#[test]
fn watcher_cardinality_is_bounded() {
    let fixture = Fixture::new();
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    for index in 0..80 {
        let path = fixture.0.join(format!("directory-{index}"));
        std::fs::create_dir(&path).unwrap();
        assert!(
            handle.register(Plan::discover(&path, None)),
            "registration queue rejected {index}"
        );
    }
    wait_stats("bounded watcher registration", &handle, |stats| {
        stats.registration_plans == 80 && stats.worktrees == 64
    });
    assert_eq!(handle.stats().directories, 64);
}

#[cfg(target_os = "macos")]
#[test]
fn linked_worktree_under_an_excluded_directory_keeps_its_own_stream() {
    let fixture = Fixture::new();
    let repo = fixture.repository();
    // Ignored, so the parent stream excludes it natively.
    std::fs::write(fixture.0.join(".gitignore"), ".worktrees/\n").unwrap();
    std::fs::create_dir(fixture.0.join(".worktrees")).unwrap();
    let linked = fixture.0.join(".worktrees/linked");
    let _worktree = repo.worktree("linked", &linked, None).unwrap();
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    handle.register(Plan::discover(&fixture.0, Some(&fixture.0)));
    handle.register(Plan::discover(&linked, Some(&linked)));
    wait("linked worktree stream", || {
        handle.stats().worktrees == 2 && handle.covered(&linked) && handle.covered(&fixture.0)
    });
    // Parent root and linked root; the shared .git lies inside the parent stream.
    assert_eq!(handle.stats().directories, 2);
    handle.drain();
    std::fs::write(linked.join("src/tracked"), "modified linked file").unwrap();
    wait("linked worktree edit", || {
        handle
            .drain()
            .iter()
            .any(|event| matches!(event, Invalidation::Worktree(path) if path == &linked))
    });
    assert_eq!(collect(&linked).unwrap().git.unwrap().unstaged, 1);
}

#[test]
fn service_refreshes_after_native_change_and_keeps_stale_snapshot() {
    let fixture = Fixture::new();
    let _repo = fixture.repository();
    let mut service = Service::start().unwrap();
    // The system sampler is process-wide: another test's Git job may already
    // have filled it, so only its presence after this service's job is checked.
    service.lookup(&fixture.0, Instant::now());
    wait("phase-60", || {
        !service.poll_completed(Instant::now()).is_empty()
    });
    assert!(service.system_snapshot().is_some());
    wait("phase-62", || {
        service.watch_stats().worktrees == 1 && service.watch_stats().directories >= 1
    });
    std::fs::write(fixture.0.join("src/tracked"), "modified").unwrap();
    // No lookup/poll timer requests another Git job: the native event must
    // invalidate and enqueue it when poll_completed drains the notification.
    wait("phase-66", || {
        !service.poll_completed(Instant::now()).is_empty()
    });
    let stale = service.lookup(&fixture.0, Instant::now());
    assert!(stale.snapshot.is_some());
    wait("phase-69", || {
        service.poll_completed(Instant::now());
        service
            .lookup(&fixture.0, Instant::now())
            .snapshot
            .as_ref()
            .and_then(|s| s.git.as_ref())
            .is_some_and(|git| git.unstaged == 1)
    });
}

#[test]
fn negative_repository_directory_detects_git_initialization() {
    let fixture = Fixture::new();
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    handle.register(Plan::discover(&fixture.0, None));
    wait("phase-77", || handle.stats().directories >= 1);
    assert!(!handle.covered(&fixture.0));
    let _repo = fixture.repository();
    wait("phase-80", || !handle.drain().is_empty());
}

/// An FSEvents path is always recursive: a stream holding `~` delivers every
/// write under it. Entries-only directories use a vnode watch instead.
#[cfg(target_os = "macos")]
#[test]
fn entries_only_directory_uses_a_vnode_watch_not_the_recursive_stream() {
    let fixture = Fixture::new();
    std::fs::create_dir_all(fixture.0.join("deep/er")).unwrap();
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    handle.register(Plan::discover(&fixture.0, None));
    let counters = handle.counters().clone();
    wait("entries-only vnode watch", || {
        counters.watch_vnodes.load(Ordering::Relaxed) == 1
    });
    assert_eq!(counters.watch_stream_roots.load(Ordering::Relaxed), 0);
    assert_eq!(handle.stats().directories, 1);
    handle.drain();
    std::fs::write(fixture.0.join("deep/er/churn"), "x").unwrap();
    std::fs::write(fixture.0.join("Cargo.toml"), "").unwrap();
    wait("entry creation invalidates", || {
        handle
            .drain()
            .iter()
            .any(|event| matches!(event, Invalidation::Worktree(path) if path == &fixture.0))
    });
    // Subtree churn never reaches the process: no stream holds this directory.
    assert_eq!(counters.watch_events.load(Ordering::Relaxed), 0);
}

#[cfg(target_os = "macos")]
#[test]
fn symlinked_worktree_is_fresh_and_invalidates_logical_directory() {
    let fixture = Fixture::new();
    let _repo = fixture.repository();
    let link = fixture.0.join("alias");
    std::os::unix::fs::symlink(&fixture.0, &link).unwrap();
    let snapshot = collect(&link).unwrap();
    assert_eq!(snapshot.worktree.as_deref(), Some(fixture.0.as_path()));
    let mut service = Service::start().unwrap();
    service.lookup(&link, Instant::now());
    wait("symlinked worktree fresh snapshot", || {
        service.poll_completed(Instant::now());
        !service.lookup(&link, Instant::now()).stale
    });
    std::fs::write(link.join("src/tracked"), "modified via alias").unwrap();
    wait("symlinked worktree logical invalidation", || {
        service.poll_completed(Instant::now()).contains(&link)
    });
    wait("symlinked worktree modified status", || {
        service.poll_completed(Instant::now());
        service
            .lookup(&link, Instant::now())
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.git.as_ref())
            .is_some_and(|git| git.unstaged == 1)
    });
}

#[test]
fn external_files_share_git_root_remain_pinned_and_release_native_roots() {
    use flazsh_prompt::watch::{ExternalEvent, Target};
    let fixture = Fixture::new();
    let database = fixture.0.join("history.db");
    let wal = fixture.0.join("history.db-wal");
    std::fs::write(&database, "initial").unwrap();
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    handle.register(Plan::discover(&fixture.0, None));
    assert!(handle.register_external(
        "history".into(),
        vec![Target::File(database.clone()), Target::File(wal.clone())]
    ));
    wait("external file coverage", || {
        handle.drain_external().iter().any(|event| matches!(event, ExternalEvent::Coverage { label, covered: true } if label == "history"))
    });
    assert_eq!(handle.stats().directories, 1);
    handle.drain();
    std::fs::write(&wal, "new WAL").unwrap();
    wait("WAL creation", || {
        handle
            .drain_external()
            .iter()
            .any(|event| matches!(event, ExternalEvent::Changed(label) if label == "history"))
    });
    // Churning the entire Git LRU cannot evict pinned consumers.
    for index in 0..70 {
        let path = fixture.0.join(format!("git-{index}"));
        std::fs::create_dir(&path).unwrap();
        assert!(
            handle.register(Plan::discover(&path, None)),
            "registration queue rejected {index}"
        );
    }
    wait_stats("Git group cap", &handle, |stats| {
        stats.registration_plans == 71 && stats.worktrees == 64
    });
    assert_eq!(handle.stats().external_groups, 1);
    std::fs::write(&database, "external transaction").unwrap();
    wait("pinned DB notification", || {
        handle
            .drain_external()
            .iter()
            .any(|event| matches!(event, ExternalEvent::Changed(label) if label == "history"))
    });
    // Build noise is still filtered before admission; explicit file targets in
    // those directories work independently of the Git exclusion policy.
    let build = fixture.0.join("target");
    std::fs::create_dir(&build).unwrap();
    assert!(handle.register_external(
        "build-file".into(),
        vec![Target::File(build.join("specific"))]
    ));
    wait("excluded target coverage", || {
        handle.drain_external().iter().any(|event| matches!(event, ExternalEvent::Coverage { label, covered: true } if label == "build-file"))
    });
    handle.drain();
    std::fs::write(build.join("specific"), "changed").unwrap();
    wait("explicit excluded file notification", || {
        handle
            .drain_external()
            .iter()
            .any(|event| matches!(event, ExternalEvent::Changed(label) if label == "build-file"))
    });
    assert!(handle.drain().is_empty());
    handle.invalidate_all();
    wait("external overflow notification", || {
        handle.drain_external().contains(&ExternalEvent::All)
    });
    assert!(handle.remove_external("history".into()));
    assert!(handle.remove_external("build-file".into()));
    wait("external cleanup", || {
        handle.stats().external_groups == 0 && handle.stats().directories == 64
    });
}

#[test]
fn external_directory_groups_are_bounded_and_failed_coverage_is_explicit() {
    use flazsh_prompt::watch::{ExternalEvent, Target};
    let fixture = Fixture::new();
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    for index in 0..16 {
        assert!(handle.register_external(
            format!("group-{index}"),
            vec![Target::Directory(fixture.0.clone())]
        ));
    }
    wait("external group cap", || {
        handle.stats().external_groups == 16
    });
    assert_eq!(handle.stats().directories, 1);
    handle.drain_external();
    assert!(handle.register_external(
        "rejected".into(),
        vec![Target::Directory(fixture.0.clone())]
    ));
    wait("explicit group admission failure", || {
        handle.drain_external().contains(&ExternalEvent::Coverage {
            label: "rejected".into(),
            covered: false,
        })
    });
    assert!(handle.remove_external("group-0".into()));
    assert!(handle.register_external(
        "missing".into(),
        vec![Target::Directory(fixture.0.join("missing"))]
    ));
    wait("explicit native coverage failure", || {
        handle.drain_external().contains(&ExternalEvent::Coverage {
            label: "missing".into(),
            covered: false,
        })
    });
    assert!(!handle.register_external(
        "oversize".into(),
        vec![Target::Directory(fixture.0.clone()); 65]
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn open_wal_writes_and_replaced_inodes_refresh_without_git_invalidations() {
    use flazsh_prompt::watch::{ExternalEvent, Target};
    use std::io::Write;
    let fixture = Fixture::new();
    // Keep the WAL outside Git's watched inputs. A write directly under its
    // watched directory legitimately produces an FSEvents Git invalidation.
    let history = fixture.0.join("target");
    std::fs::create_dir(&history).unwrap();
    let wal = history.join("history.db-wal");
    let mut file = std::fs::File::create(&wal).unwrap();
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    handle.register(Plan::discover(&fixture.0, None));
    assert!(handle.register_external("wal".into(), vec![Target::File(wal.clone())]));
    let mut external_covered = false;
    let mut initial_refresh = false;
    wait("open WAL registration and initial refresh", || {
        for event in handle.drain_external() {
            external_covered |= matches!(event, ExternalEvent::Coverage { covered: true, .. });
            initial_refresh |= matches!(event, ExternalEvent::Changed(_));
        }
        external_covered && initial_refresh
    });
    // The registration refresh is debounced after coverage. Consume it before
    // writing so it cannot falsely satisfy the write assertion.
    handle.drain();
    file.write_all(b"first transaction").unwrap();
    wait("write with WAL handle held open", || {
        handle
            .drain_external()
            .iter()
            .any(|event| matches!(event, ExternalEvent::Changed(_)))
    });
    assert!(handle.drain().is_empty());
    std::fs::rename(&wal, history.join("old-wal")).unwrap();
    let mut replacement = std::fs::File::create(&wal).unwrap();
    replacement.write_all(b"replacement transaction").unwrap();
    wait("replacement WAL inode", || {
        handle
            .drain_external()
            .iter()
            .any(|event| matches!(event, ExternalEvent::Changed(_)))
    });
    // The parent event rearms the exact descriptor before publishing its update.
    replacement
        .write_all(b"next transaction with replacement held open")
        .unwrap();
    wait("rearmed WAL write", || {
        handle
            .drain_external()
            .iter()
            .any(|event| matches!(event, ExternalEvent::Changed(_)))
    });
    assert!(handle.stats().directories + handle.stats().files <= 512);
    assert!(handle.remove_external("wal".into()));
    wait("all native descriptor cleanup", || {
        handle.stats().external_groups == 0
            && handle.stats().directories == 1
            && handle.stats().files == 0
    });
}

#[cfg(target_os = "macos")]
#[test]
fn exact_file_groups_ignore_reads_unrelated_parent_entries_and_git_registration() {
    use flazsh_prompt::watch::{ExternalEvent, Target};
    let fixture = Fixture::new();
    let database = fixture.0.join("history.db");
    std::fs::write(&database, "stable history").unwrap();
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    assert!(handle.register_external("history".into(), vec![Target::File(database.clone())]));
    wait("initial exact-file registration refresh", || {
        handle
            .drain_external()
            .iter()
            .any(|event| matches!(event, ExternalEvent::Changed(_)))
    });
    // A second exact-file group is the barrier: events within one stream arrive
    // in order, so its change proves everything admitted earlier was delivered.
    let marker = fixture.0.join("marker");
    std::fs::write(&marker, "0").unwrap();
    assert!(handle.register_external("marker".into(), vec![Target::File(marker.clone())]));
    external_barrier(&handle, &marker, "marker");
    let work = fixture.0.join("work");
    std::fs::create_dir(&work).unwrap();
    handle.register(Plan::discover(&work, None));
    std::fs::write(fixture.0.join("unrelated-log"), "unrelated output").unwrap();
    assert_eq!(std::fs::read(&database).unwrap(), b"stable history");
    wait("independent Git registration", || {
        handle.stats().worktrees == 1
    });
    let seen = external_barrier(&handle, &marker, "marker");
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, ExternalEvent::Changed(label) if label == "history")),
        "reads, parent entry changes, and Git registration must not rebuild history: {seen:?}"
    );
    // A second barrier: no application notification was queued behind the first.
    let seen = external_barrier(&handle, &marker, "marker");
    assert!(!seen
        .iter()
        .any(|event| matches!(event, ExternalEvent::Changed(label) if label == "history")));
}

/// Rewrites `marker` until its group reports a change; returns every external
/// event drained on the way (the stream delivers earlier events first).
#[cfg(target_os = "macos")]
fn external_barrier(
    handle: &watch::Handle,
    marker: &Path,
    label: &str,
) -> Vec<flazsh_prompt::watch::ExternalEvent> {
    use flazsh_prompt::watch::ExternalEvent;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    std::fs::write(marker, NEXT.fetch_add(1, Ordering::Relaxed).to_string()).unwrap();
    let mut seen = Vec::new();
    wait("external barrier", || {
        seen.extend(handle.drain_external());
        seen.iter()
            .any(|event| matches!(event, ExternalEvent::Changed(name) if name == label))
    });
    seen
}

/// Drains until a marker write to a tracked path is seen; everything the watcher
/// admitted earlier has been delivered by then, so "no event" is then conclusive.
#[cfg(target_os = "macos")]
fn barrier(handle: &watch::Handle, fixture: &Fixture, text: &str) -> Vec<Invalidation> {
    std::fs::write(fixture.0.join("src/tracked"), text).unwrap();
    let mut seen = Vec::new();
    wait("barrier", || {
        seen.extend(handle.drain());
        !seen.is_empty()
    });
    seen
}

#[cfg(target_os = "macos")]
#[test]
fn ignored_and_nested_repository_subtrees_never_invalidate() {
    let fixture = Fixture::new();
    let _repo = fixture.repository();
    // Eleven ignored children: the eight largest are excluded natively, the
    // rest fall to the userspace prefix filter.
    std::fs::write(fixture.0.join(".gitignore"), "build/\n.venv/\ncache-*/\n").unwrap();
    let mut ignored = vec!["build/deep".to_owned(), ".venv".into(), "agent/.git".into()];
    ignored.extend((0..8).map(|index| format!("cache-{index}")));
    for dir in ignored.iter().map(String::as_str).chain(["plain"]) {
        std::fs::create_dir_all(fixture.0.join(dir)).unwrap();
    }
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    handle.register(Plan::discover(&fixture.0, Some(&fixture.0)));
    wait_stats("registered", &handle, |stats| stats.directories >= 1);
    barrier(&handle, &fixture, "settle");
    for dir in &ignored {
        std::fs::write(fixture.0.join(dir).join("out"), "x").unwrap();
    }
    // Events are delivered in order: the marker's arrival ends the observation.
    let seen = barrier(&handle, &fixture, "tracked change");
    assert!(seen
        .iter()
        .all(|event| matches!(event, Invalidation::Worktree(_))));
    // Only the three children past the native limit reached userspace (a
    // write may split across two FSEvents batches; all eleven would be >= 11).
    let dropped = handle.counters().ignored_events.load(Ordering::Relaxed);
    assert!((3..11).contains(&dropped), "{dropped}");
    // A directory that is neither ignored nor a repository still invalidates.
    std::fs::write(fixture.0.join("plain/file"), "x").unwrap();
    wait("plain dir event", || !handle.drain().is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn gitignore_edit_invalidates_and_rediscovery_updates_the_ignore_set() {
    let fixture = Fixture::new();
    let _repo = fixture.repository();
    std::fs::create_dir(fixture.0.join("scratchpad")).unwrap();
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    handle.register(Plan::discover(&fixture.0, Some(&fixture.0)));
    wait_stats("registered", &handle, |stats| stats.directories >= 1);
    barrier(&handle, &fixture, "settle");
    std::fs::write(fixture.0.join("scratchpad/a"), "x").unwrap();
    wait("scratchpad is watched while unignored", || {
        !handle.drain().is_empty()
    });
    std::fs::write(fixture.0.join(".gitignore"), "scratchpad/\n").unwrap();
    wait(".gitignore edit", || !handle.drain().is_empty());
    // The git job that follows re-registers the plan, re-reading the ignore set.
    handle.register(Plan::discover(&fixture.0, Some(&fixture.0)));
    wait_stats("re-registered", &handle, |stats| {
        stats.registration_plans >= 2
    });
    barrier(&handle, &fixture, "re-registered");
    // The new ignore set restarted this root's stream with scratchpad excluded.
    assert_eq!(
        handle
            .counters()
            .watch_stream_restarts
            .load(Ordering::Relaxed),
        2
    );
    std::fs::write(fixture.0.join("scratchpad/b"), "x").unwrap();
    // The marker is delivered after any event the ignored write could cause.
    barrier(&handle, &fixture, "marker");
    assert_eq!(
        handle.counters().ignored_events.load(Ordering::Relaxed),
        0,
        "ignored write reached userspace"
    );
}

/// Round-trips the watcher's FIFO queue: whatever was sent to it earlier
/// (an unregister, say) has been processed once a new external group shows.
fn flush(service: &Service, path: &Path) {
    use flazsh_prompt::watch::Target;
    let before = service.watch_stats().external_groups;
    assert!(service.register_external(
        format!("flush-{before}"),
        vec![Target::File(path.to_owned())]
    ));
    wait("watcher queue flushed", || {
        service.watch_stats().external_groups > before
    });
    service.drain_external();
}

fn settle(service: &mut Service, dir: &Path) {
    service.lookup(dir, Instant::now());
    wait("first snapshot", || {
        service.poll_completed(Instant::now());
        !service.lookup(dir, Instant::now()).stale
    });
    wait("watch coverage", || {
        service.watch_stats().worktrees == 1 && service.watch_stats().directories >= 1
    });
    // Startup events arrive before this marker (one stream, in order); once its
    // recompute lands and no trailing run is held, the worktree is quiescent.
    std::fs::write(dir.join("src/tracked"), "settle marker").unwrap();
    wait("settle marker recompute", || {
        service.poll_completed(Instant::now());
        !service.pending(dir)
            // No cooldown hold left (those last seconds; a group's linger is 120 s).
            && service.next_deferred(Instant::now()).is_none_or(|due| {
                due.duration_since(Instant::now()) > Duration::from_secs(60)
            })
            && service
                .snapshot(dir)
                .is_some_and(|snapshot| snapshot.git.as_ref().is_some_and(|git| git.unstaged == 1))
    });
}

/// 40 tracked-file writes 15 ms apart, then one untracked file that only a
/// recompute after the last write can see. `drained_late` polls nothing until
/// the cooldown has likely expired, as a starved test thread on a loaded runner
/// does: the burst then reaches the cache in one late batch.
fn write_burst(service: &mut Service, dir: &Path, drained_late: bool) -> Duration {
    let started = Instant::now();
    for round in 0..40 {
        std::fs::write(dir.join("src/tracked"), format!("burst {round}")).unwrap();
        std::thread::sleep(Duration::from_millis(15));
        if !drained_late {
            service.poll_completed(Instant::now());
        }
    }
    std::fs::write(dir.join("src/last"), "last").unwrap();
    let burst = started.elapsed();
    if drained_late {
        // A clock past the cooldown models the starved thread without waiting:
        // the burst's events are drained as soon as they arrive, "late".
        wait("late burst drain", || {
            !service
                .poll_completed(Instant::now() + Duration::from_secs(2))
                .is_empty()
        });
    }
    burst
}

/// Poll only: a prompt lookup bypasses the cooldown and would start the
/// trailing recompute itself. Whether that recompute runs deferred (an event
/// inside the cooldown) or eagerly (events drained after it expired) is timing,
/// so wait for its effect, never for the deferred counter.
fn wait_settled_fresh(service: &mut Service, dir: &Path) {
    wait("trailing recompute lands", || {
        service.poll_completed(Instant::now());
        !service.pending(dir)
            && service.snapshot(dir).is_some_and(|snapshot| {
                snapshot
                    .git
                    .as_ref()
                    .is_some_and(|git| git.unstaged == 1 && git.untracked == 1)
            })
    });
}

#[test]
fn write_burst_is_rate_limited_and_settles_fresh() {
    let fixture = Fixture::new();
    let _repo = fixture.repository();
    let mut service = Service::start().unwrap();
    settle(&mut service, &fixture.0);
    let jobs = |service: &Service| service.git_counters().jobs.load(Ordering::Relaxed);
    let before = jobs(&service);
    let burst = write_burst(&mut service, &fixture.0, false);
    wait_settled_fresh(&mut service, &fixture.0);
    // One eager job, then at most one per minimum cooldown (1 s) while writes
    // continue, plus the trailing one. Without the cooldown this was ~40 jobs;
    // a slow runner stretches the burst past 1 s, so bound by its duration.
    let allowed = 2 + burst.as_secs();
    let ran = jobs(&service) - before;
    assert!(
        ran <= allowed,
        "jobs: {ran} > {allowed} for a {burst:?} burst"
    );
}

#[test]
fn burst_drained_after_the_cooldown_still_settles_fresh() {
    let fixture = Fixture::new();
    let _repo = fixture.repository();
    let mut service = Service::start().unwrap();
    settle(&mut service, &fixture.0);
    write_burst(&mut service, &fixture.0, true);
    wait_settled_fresh(&mut service, &fixture.0);
}

#[test]
fn prompt_lookup_after_invalidation_ignores_the_cooldown() {
    let fixture = Fixture::new();
    let _repo = fixture.repository();
    let mut service = Service::start().unwrap();
    settle(&mut service, &fixture.0);
    // A frozen clock keeps the eager path inside its cooldown however slowly a
    // loaded machine delivers the event: stamp one more job's completion with it.
    let frozen = Instant::now();
    service.invalidate(&fixture.0, frozen);
    service.lookup(&fixture.0, frozen);
    wait("job stamped with the frozen clock", || {
        service.poll_completed(frozen);
        !service.pending(&fixture.0)
    });
    std::fs::write(fixture.0.join("src/tracked"), "after commit").unwrap();
    wait("watch invalidation", || {
        !service.poll_completed(frozen).is_empty()
    });
    // The eager path is cooling down; the precmd lookup must still start a job now.
    assert!(!service.pending(&fixture.0));
    let started = Instant::now();
    let cached = service.lookup(&fixture.0, frozen);
    assert!(cached.stale && service.pending(&fixture.0));
    // Starting a job must not block on it; the pending check above is the real proof.
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn watch_group_lingers_after_the_last_shell_leaves_then_is_released() {
    let fixture = Fixture::new();
    let _repo = fixture.repository();
    let mut service = Service::start().unwrap();
    let system = sample_system();
    let request = |path: &Path| Request {
        pwd: path.to_str().unwrap().into(),
        term_width: 80,
        ..Default::default()
    };
    let subdirectory = fixture.0.join("src");
    service.render_for(1, &request(&fixture.0), &system, Instant::now());
    service.render_for(2, &request(&subdirectory), &system, Instant::now());
    wait("both snapshots and one group", || {
        service.poll_completed(Instant::now());
        !service.pending(&fixture.0)
            && !service.pending(&subdirectory)
            && service.watch_stats().worktrees == 1
    });
    const LINGER: Duration = Duration::from_secs(120);
    // Shell 2 is still in the worktree (a subdirectory): the group stays.
    service.disconnect(1);
    let left = Instant::now();
    service.poll_completed(left);
    service.poll_completed(left + LINGER + Duration::from_secs(1));
    flush(&service, &fixture.0.join("src/tracked"));
    assert_eq!(service.watch_stats().worktrees, 1);
    // The last shell leaves: the group lingers, and the reactor wakes for it.
    service.disconnect(2);
    let left = left + LINGER + Duration::from_secs(1);
    service.poll_completed(left);
    assert_eq!(service.next_deferred(left), Some(left + LINGER));
    service.poll_completed(left + LINGER - Duration::from_millis(1));
    flush(&service, &fixture.0.join("src/tracked"));
    assert_eq!(service.watch_stats().worktrees, 1);
    service.poll_completed(left + LINGER);
    wait("group released", || service.watch_stats().worktrees == 0);
    assert_eq!(service.next_deferred(left + LINGER), None);
    // Released: writes in the worktree start no git job.
    let jobs = service.git_counters().jobs.load(Ordering::Relaxed);
    // The released group has no stream left to deliver the write (stats above).
    std::fs::write(fixture.0.join("src/tracked"), "after release").unwrap();
    service.poll_completed(left + LINGER);
    assert!(!service.pending(&fixture.0));
    assert_eq!(service.git_counters().jobs.load(Ordering::Relaxed), jobs);
}

/// A directory created after registration must be watched, so writes inside it
/// invalidate. A `.gitignore`d child must never produce an event.
#[test]
fn native_expansion_watches_new_directories_and_skips_ignored_children() {
    let fixture = Fixture::new();
    let _repo = fixture.repository();
    std::fs::write(fixture.0.join(".gitignore"), "build/\n").unwrap();
    std::fs::create_dir(fixture.0.join("build")).unwrap();
    let handle = watch::start(Arc::new(tokio::sync::Notify::new())).unwrap();
    handle.register(Plan::discover(&fixture.0, Some(&fixture.0)));
    wait("root covered", || handle.covered(&fixture.0));
    handle.drain();
    let directories = handle.stats().directories;
    std::fs::create_dir(fixture.0.join("src/new")).unwrap();
    // inotify counts one watch per directory; an FSEvents stream counts once.
    if !cfg!(target_os = "macos") {
        wait_stats("new directory watched", &handle, |stats| {
            stats.directories > directories
        });
    }
    handle.drain();
    std::fs::write(fixture.0.join("src/new/file"), "x").unwrap();
    wait("write under a new directory invalidates", || {
        handle
            .drain()
            .iter()
            .any(|event| matches!(event, Invalidation::Worktree(path) if path == &fixture.0))
    });
    let events = handle.counters().watch_events.load(Ordering::Relaxed);
    std::fs::write(fixture.0.join("build/output"), "x").unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert!(handle.drain().is_empty(), "ignored write invalidated");
    assert_eq!(
        handle.counters().watch_events.load(Ordering::Relaxed),
        events
    );
}
