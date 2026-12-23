use flazsh_env::{
    Change, Config, Environment, FailureKind, Outcome, Request, Resolution, Service, WatchSource,
};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    os::unix::fs::symlink,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
static NEXT: AtomicU64 = AtomicU64::new(1);
struct Fixture {
    root: PathBuf,
    executable: PathBuf,
    values: BTreeMap<OsString, OsString>,
}
impl Fixture {
    fn new(mode: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".tmp")
            .join(format!(
                "env-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir_all(root.join("config/lib")).unwrap();
        fs::create_dir_all(root.join("data/direnv/allow")).unwrap();
        fs::create_dir_all(root.join("data/direnv/deny")).unwrap();
        fs::create_dir_all(root.join("cache")).unwrap();
        fs::write(root.join(".envrc"), format!("{mode}\n")).unwrap();
        let executable = flazsh_env::fixture_executable(
            &root.parent().unwrap().join("fixture-bin"),
            r##"#!/bin/sh
[ "$1" = export ] && [ "$2" = json ] || exit 77
# File existence is the cancellation test's readiness signal. Publish only
# complete PIDs, so it cannot kill the writer between open and printf.
record_pid() { printf '%s' "$1" > "$2.pending"; mv -f "$2.pending" "$2"; }
printf x >> "$COUNT_FILE"
IFS= read -r mode < .envrc
case "$mode" in
  blocked) printf '{"UNSAFE":"must-not-apply"}'; printf blocked >&2; exit 1 ;;
  context) printf '{"FROM_INPUT":"%s"}' "$INPUT" ;;
  cwd) printf '{"FROM_CWD":"%s"}' "$PWD" ;;
  slow) record_pid "$$" "$OWN_PID"; sleep 10 & record_pid "$!" "$CHILD_PID"; wait ;;
  orphan) record_pid "$$" "$OWN_PID"; sleep 10 & record_pid "$!" "$CHILD_PID"; printf '{}' ;;
  delay) sleep 0.12; printf '{"COALESCED":"yes"}' ;;
  stderr) i=0; while [ "$i" -lt 6000 ]; do printf 'bounded diagnostic bytes\n' >&2; i=$((i+1)); done; printf '{}' ;;
  stdout) i=0; while [ "$i" -lt 50000 ]; do printf 'too-many-bytes'; i=$((i+1)); done ;;
  invalid) printf '{"INVALID":42}' ;;
  duplicate) printf '%s' '{"DUP":"a","DUP":null}' ;;
  badnul) printf '{"INVALID":"\u0000"}' ;;
  watch) printf '{"DIRENV_WATCHES":"%s","WATCHED":"yes"}' "$WATCHES" ;;
  *) printf '%s' '{"DROP":null,"EXPORTED":"safe","CONTROL":"$(touch NEVER_EVALUATE)\n\t\u001b"}' ;;
esac
"##,
        )
        .unwrap();
        let values = BTreeMap::from([
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            ("DIRENV_CONFIG".into(), root.join("config").into_os_string()),
            ("XDG_DATA_HOME".into(), root.join("data").into_os_string()),
            ("XDG_CACHE_HOME".into(), root.join("cache").into_os_string()),
            ("COUNT_FILE".into(), root.join("count").into_os_string()),
            ("OWN_PID".into(), root.join("own.pid").into_os_string()),
            ("CHILD_PID".into(), root.join("child.pid").into_os_string()),
            ("DROP".into(), "prior".into()),
        ]);
        Self {
            root,
            executable,
            values,
        }
    }
    fn request(&self, generation: u64, invalidation: u64) -> Request {
        Request {
            cwd: self.root.clone(),
            environment: Environment::new(self.values.clone()).unwrap(),
            generation,
            invalidation_generation: invalidation,
        }
    }
    fn start(&self, timeout: Duration) -> Service {
        let mut config = Config::new(self.executable.clone());
        config.timeout = timeout;
        Service::start(config).unwrap()
    }
    fn count(&self) -> usize {
        fs::read(self.root.join("count")).unwrap_or_default().len()
    }
    fn mode(&self, mode: &str) {
        fs::write(self.root.join(".envrc"), format!("{mode}\n")).unwrap();
    }
}
fn call(service: &Service, request: Request) -> Resolution {
    service
        .try_request(request)
        .unwrap()
        .blocking_recv()
        .unwrap()
        .unwrap()
}
fn value<'a>(
    resolution: &'a Resolution,
    request: &Request,
    name: &str,
) -> Option<&'a std::ffi::OsStr> {
    resolution
        .fresh_for(request)?
        .diff
        .changes
        .iter()
        .find_map(|change| match change {
            Change::Set { name: key, value } if key == name => Some(value.as_os_str()),
            _ => None,
        })
}

/// Export deadline for tests that assert cache state, not timing. A 2 s deadline flaked on a
/// loaded CI runner (a fixture export missed it, so the call resolved without a fresh value).
const LOAD_TOLERANT_TIMEOUT: Duration = Duration::from_secs(30);

#[test]
fn three_hundred_exact_tty_environments_remain_reusable() {
    let mut fixture = Fixture::new("context");
    fixture
        .values
        .insert("INPUT".into(), "stable-fixture".into());
    let service = fixture.start(LOAD_TOLERANT_TIMEOUT);
    let requests: Vec<_> = (0..300)
        .map(|tty| {
            let mut values = fixture.values.clone();
            values.insert("GPG_TTY".into(), format!("/dev/fixture-tty-{tty}").into());
            Request {
                environment: Environment::new(values).unwrap(),
                ..fixture.request(tty + 1, 0)
            }
        })
        .collect();
    let first = Instant::now();
    for request in &requests {
        let response = call(&service, request.clone());
        assert_eq!(
            value(&response, request, "FROM_INPUT").unwrap(),
            "stable-fixture"
        );
    }
    let cold = first.elapsed();
    assert_eq!(fixture.count(), 300);
    let second = Instant::now();
    let mut hits = 0;
    for request in &requests {
        if matches!(
            call(&service, request.clone()).outcome,
            Outcome::Fresh {
                cache_hit: true,
                ..
            }
        ) {
            hits += 1;
        }
    }
    eprintln!(
        "300 exact TTY keys: cold={}ms warm={}ms warm_hits={hits}/300 total_exports={}",
        cold.as_millis(),
        second.elapsed().as_millis(),
        fixture.count()
    );
    assert_eq!(
        hits, 300,
        "small exact per-pane environments must fit beneath the unchanged byte budget"
    );
    assert_eq!(
        fixture.count(),
        300,
        "warm exact contexts must not fork another export"
    );
    // GPG_TTY remains part of exact identity; replacing one full context misses.
    let mut changed = requests[0].clone();
    let mut values = fixture.values.clone();
    values.insert("GPG_TTY".into(), "/dev/different-fixture-tty".into());
    changed.environment = Environment::new(values).unwrap();
    assert!(matches!(
        call(&service, changed).outcome,
        Outcome::Fresh {
            cache_hit: false,
            ..
        }
    ));
    assert_eq!(fixture.count(), 301);
}

#[test]
fn large_environments_do_not_inflate_cache_memory() {
    // The cache keeps a digest, not the environment, so 80 x 120 KiB keys (9.6 MB, over
    // the 8 MiB budget) all stay reusable instead of being evicted by the byte budget.
    // 120 KiB, not 128: Linux refuses to exec with any one environment string over
    // 128 KiB (MAX_ARG_STRLEN), name included.
    let mut fixture = Fixture::new("context");
    fixture
        .values
        .insert("INPUT".into(), "stable-fixture".into());
    fixture
        .values
        .insert("LARGE_FIXTURE_VALUE".into(), "x".repeat(120 * 1024).into());
    let service = fixture.start(LOAD_TOLERANT_TIMEOUT);
    let requests: Vec<_> = (0..80)
        .map(|tty| {
            let mut values = fixture.values.clone();
            values.insert("GPG_TTY".into(), format!("/dev/large-fixture-{tty}").into());
            Request {
                environment: Environment::new(values).unwrap(),
                ..fixture.request(tty + 1, 0)
            }
        })
        .collect();
    for request in &requests {
        assert!(call(&service, request.clone()).fresh_for(request).is_some());
    }
    assert_eq!(fixture.count(), 80);
    for request in &requests {
        assert!(matches!(
            call(&service, request.clone()).outcome,
            Outcome::Fresh {
                cache_hit: true,
                ..
            }
        ));
    }
    assert_eq!(fixture.count(), 80);
    // One variable differs: miss.
    let mut values = fixture.values.clone();
    values.insert("GPG_TTY".into(), "/dev/large-fixture-0x".into());
    let changed = Request {
        environment: Environment::new(values).unwrap(),
        ..fixture.request(99, 0)
    };
    call(&service, changed);
    assert_eq!(fixture.count(), 81);
}
#[test]
fn typed_unset_control_cache_and_generation_gate() {
    let fixture = Fixture::new("ok");
    let service = fixture.start(LOAD_TOLERANT_TIMEOUT);
    let request = fixture.request(10, 0);
    let first = call(&service, request.clone());
    let snapshot = first.fresh_for(&request).unwrap();
    assert!(snapshot
        .diff
        .changes
        .iter()
        .any(|change| matches!(change,Change::Unset {name} if name=="DROP")));
    assert_eq!(
        value(&first, &request, "CONTROL").unwrap(),
        "$(touch NEVER_EVALUATE)\n\t\u{1b}"
    );
    assert!(!fixture.root.join("NEVER_EVALUATE").exists());
    let second = call(&service, request.clone());
    assert!(matches!(
        second.outcome,
        Outcome::Fresh {
            cache_hit: true,
            ..
        }
    ));
    assert_eq!(fixture.count(), 1);
    let newer = fixture.request(11, 0);
    assert!(first.fresh_for(&newer).is_none());
    assert!(call(&service, newer).fresh_for(&request).is_none());
    assert_eq!(
        fixture.count(),
        1,
        "request generation is echoed, not a fork cache key"
    );
    let invalidated = fixture.request(12, 1);
    assert!(call(&service, invalidated.clone())
        .fresh_for(&invalidated)
        .is_some());
    assert_eq!(fixture.count(), 2);
}
#[test]
fn full_incoming_environment_and_canonical_cwd_keys_are_collision_safe() {
    let mut fixture = Fixture::new("context");
    fixture.values.insert("INPUT".into(), "first".into());
    let service = fixture.start(LOAD_TOLERANT_TIMEOUT);
    let first = fixture.request(1, 0);
    assert_eq!(
        value(&call(&service, first.clone()), &first, "FROM_INPUT").unwrap(),
        "first"
    );
    fixture.values.insert("INPUT".into(), "second".into());
    let changed = fixture.request(2, 0);
    let changed_reply = call(&service, changed.clone());
    assert_eq!(
        value(&changed_reply, &changed, "FROM_INPUT").unwrap(),
        "second"
    );
    assert!(changed_reply.fresh_for(&first).is_none());
    assert_eq!(fixture.count(), 2);
    let link = fixture.root.join("cwd-alias");
    symlink(&fixture.root, &link).unwrap();
    let mut alias = changed.clone();
    alias.cwd = link;
    alias.generation = 3;
    assert!(call(&service, alias.clone()).fresh_for(&alias).is_some());
    assert_eq!(
        fixture.count(),
        2,
        "canonical cwd aliases share an exact-environment entry"
    );
}
#[test]
fn inflight_requests_share_one_export_and_preserve_each_generation() {
    let fixture = Fixture::new("delay");
    let service = fixture.start(LOAD_TOLERANT_TIMEOUT);
    let replies: Vec<_> = (0..20)
        .map(|generation| service.try_request(fixture.request(generation, 0)).unwrap())
        .collect();
    let mut shared = None;
    for (generation, reply) in replies.into_iter().enumerate() {
        let resolution = reply.blocking_recv().unwrap().unwrap();
        assert_eq!(resolution.request.generation, generation as u64);
        let Outcome::Fresh { snapshot, .. } = resolution.outcome else {
            panic!()
        };
        if let Some(first) = &shared {
            assert!(Arc::ptr_eq(first, &snapshot));
        } else {
            shared = Some(snapshot);
        }
    }
    assert_eq!(fixture.count(), 1);
}
#[test]
fn blocked_export_never_applies_and_failure_retains_only_matching_previous_state() {
    let fixture = Fixture::new("ok");
    let service = fixture.start(Duration::from_secs(2));
    let request = fixture.request(1, 0);
    assert!(call(&service, request.clone())
        .fresh_for(&request)
        .is_some());
    fixture.mode("blocked");
    let blocked = call(&service, request.clone());
    assert!(blocked.fresh_for(&request).is_none());
    let Outcome::Stale {
        previous: Some(previous),
        failure,
        ..
    } = blocked.outcome
    else {
        panic!()
    };
    assert!(matches!(failure.kind, FailureKind::Exit { code: Some(1) }));
    assert!(!previous
        .diff
        .changes
        .iter()
        .any(|change| matches!(change,Change::Set {name,..} if name=="UNSAFE")));
    assert!(matches!(
        call(&service, request).outcome,
        Outcome::Stale { .. }
    ));
    assert_eq!(fixture.count(), 2, "unchanged blocked failure is cached");
    let mut changed = fixture.request(2, 0);
    changed.environment =
        Environment::new([(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))]).unwrap();
    let Outcome::Stale { previous, .. } = call(&service, changed).outcome else {
        panic!()
    };
    assert!(
        previous.is_none(),
        "a different inherited context never inherits the old diff"
    );
}
#[test]
fn allow_config_and_dependency_changes_invalidate_without_idle_polling() {
    use base64::Engine;
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    let mut fixture = Fixture::new("watch");
    let dependency = fixture.root.join("dependency");
    fs::write(&dependency, "one").unwrap();
    let data=serde_json::to_vec(&[serde_json::json!({"path":dependency,"modtime":fs::metadata(&dependency).unwrap().mtime(),"exists":true})]).unwrap();
    let mut compressor =
        flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    compressor.write_all(&data).unwrap();
    fixture.values.insert(
        "WATCHES".into(),
        base64::engine::general_purpose::URL_SAFE
            .encode(compressor.finish().unwrap())
            .into(),
    );
    let service = fixture.start(LOAD_TOLERANT_TIMEOUT);
    let request = fixture.request(1, 0);
    let first = call(&service, request.clone());
    assert!(first
        .fresh_for(&request)
        .unwrap()
        .inputs
        .paths
        .iter()
        .any(|input| input.path == dependency && input.source == WatchSource::DirenvWatch));
    assert_eq!(fixture.count(), 1);
    assert!(matches!(
        call(&service, request.clone()).outcome,
        Outcome::Fresh {
            cache_hit: true,
            ..
        }
    ));
    fs::write(fixture.root.join("config/direnv.toml"), "[global]\n").unwrap();
    call(&service, request.clone());
    assert_eq!(fixture.count(), 2);
    fs::write(
        fixture.root.join("data/direnv/allow/fixture-grant"),
        "fixture",
    )
    .unwrap();
    call(&service, request.clone());
    assert_eq!(fixture.count(), 3);
    fs::write(&dependency, "changed without an explicit generation bump").unwrap();
    let changed = call(&service, request);
    assert!(!matches!(
        changed.outcome,
        Outcome::Fresh {
            cache_hit: true,
            ..
        }
    ));
    assert_eq!(fixture.count(), 4);
}
fn pid_gone(pid: i32) -> bool {
    // SAFETY: signal 0 only probes for the process; kill takes plain integers.
    unsafe {
        libc::kill(pid, 0) < 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}
fn assert_child_gone(fixture: &Fixture) {
    let pid: i32 = fs::read_to_string(fixture.root.join("child.pid"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(wait_gone(pid), "owned descendant survived export cleanup");
}
fn wait_gone(pid: i32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if pid_gone(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    pid_gone(pid)
}
#[test]
fn timeout_and_success_cleanup_kill_and_reap_owned_groups() {
    let fixture = Fixture::new("ok");
    // macOS may inspect a newly written executable on its first launch. Pay
    // that startup cost before testing the process timeout. A separate service
    // keeps its successful result out of the tested cache. The timeout is
    // load-tolerant: a tight value flaked on a loaded runner before the fixture
    // could write its pid files.
    {
        let warmup = fixture.start(Duration::from_secs(5));
        let request = fixture.request(1, 0);
        assert!(call(&warmup, request.clone()).fresh_for(&request).is_some());
    }
    fixture.mode("slow");
    let service = fixture.start(Duration::from_secs(5));
    let start = Instant::now();
    let Outcome::Stale { failure, .. } = call(&service, fixture.request(1, 0)).outcome else {
        panic!()
    };
    assert_eq!(failure.kind, FailureKind::Timeout);
    assert!(start.elapsed() < Duration::from_secs(30));
    let own: i32 = fs::read_to_string(fixture.root.join("own.pid"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(wait_gone(own), "owned process survived timeout cleanup");
    assert_child_gone(&fixture);
    // Require fresh evidence from the success path, not the dead timeout child.
    fs::remove_file(fixture.root.join("own.pid")).unwrap();
    fs::remove_file(fixture.root.join("child.pid")).unwrap();
    fixture.mode("orphan");
    let request = fixture.request(2, 1);
    assert!(call(&service, request.clone())
        .fresh_for(&request)
        .is_some());
    let own: i32 = fs::read_to_string(fixture.root.join("own.pid"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(wait_gone(own), "owned process survived success cleanup");
    assert_child_gone(&fixture);
}
#[test]
fn output_limits_and_invalid_values_never_expose_applicable_diff() {
    for (mode, expected) in [
        ("stderr", FailureKind::StderrLimit),
        ("stdout", FailureKind::StdoutLimit),
        ("invalid", FailureKind::InvalidJson),
        ("duplicate", FailureKind::InvalidJson),
        ("badnul", FailureKind::InvalidDiff),
    ] {
        let fixture = Fixture::new(mode);
        let service = fixture.start(Duration::from_secs(2));
        let request = fixture.request(1, 0);
        let resolution = call(&service, request.clone());
        assert!(resolution.fresh_for(&request).is_none());
        let Outcome::Stale { failure, .. } = resolution.outcome else {
            panic!()
        };
        assert_eq!(failure.kind, expected);
        assert!(failure.stdout_bytes <= flazsh_env::MAX_STDOUT);
        assert!(failure.stderr_bytes <= flazsh_env::MAX_STDERR);
    }
}
#[test]
fn installed_direnv_respects_real_allow_checks_in_isolated_test_config() {
    let Some(executable) = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|directory| directory.join("direnv"))
            .find(|candidate| candidate.is_file())
    }) else {
        return;
    };
    let mut fixture = Fixture::new("unused");
    fixture.executable = executable;
    fixture.values.remove(std::ffi::OsStr::new("DROP"));
    fixture.values.insert("INPUT".into(), "approved".into());
    fixture
        .values
        .insert("DIRENV_BASH".into(), "/bin/bash".into());
    fs::write(
        fixture.root.join(".envrc"),
        "export FLAZSH_ENV_FIXTURE=\"$INPUT\"\n",
    )
    .unwrap();
    let service = fixture.start(Duration::from_secs(2));
    let request = fixture.request(1, 0);
    assert!(
        matches!(
            call(&service, request.clone()).outcome,
            Outcome::Stale { .. }
        ),
        "blocked .envrc must not apply"
    );
    // Only this newly created test fixture is approved; no home/config/project state.
    assert!(fixture
        .root
        .starts_with(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".tmp")));
    let status = std::process::Command::new(&fixture.executable)
        .args(["allow", ".envrc"])
        .current_dir(&fixture.root)
        .env_clear()
        .envs(&fixture.values)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let allowed = call(&service, request.clone());
    assert_eq!(
        value(&allowed, &request, "FLAZSH_ENV_FIXTURE").unwrap(),
        "approved"
    );
    let mut loaded = fixture.values.clone();
    for change in &allowed.fresh_for(&request).unwrap().diff.changes {
        match change {
            Change::Set { name, value } => {
                loaded.insert(name.clone(), value.clone());
            }
            Change::Unset { name } => {
                loaded.remove(name);
            }
        }
    }
    assert!(loaded.contains_key(std::ffi::OsStr::new("DIRENV_WATCHES")));
    loaded.insert("INPUT".into(), "changed-inherited-context".into());
    let changed_context = Request {
        environment: Environment::new(loaded).unwrap(),
        generation: 2,
        ..request.clone()
    };
    let updated = call(&service, changed_context.clone());
    assert_eq!(
        value(&updated, &changed_context, "FLAZSH_ENV_FIXTURE").unwrap(),
        "changed-inherited-context",
        "loaded direnv state must not hide changed inherited inputs"
    );
    fs::write(
        fixture.root.join(".envrc"),
        "export FLAZSH_ENV_FIXTURE=changed-unapproved\n",
    )
    .unwrap();
    let blocked_again = call(&service, request.clone());
    assert!(blocked_again.fresh_for(&request).is_none());
    assert!(matches!(
        blocked_again.outcome,
        Outcome::Stale {
            previous: Some(_),
            ..
        }
    ));
}

#[test]
fn dropping_last_handle_cancels_and_reaps_owned_work() {
    let fixture = Fixture::new("slow");
    let service = fixture.start(Duration::from_secs(10));
    let reply = service.try_request(fixture.request(1, 0)).unwrap();
    let deadline = Instant::now() + LOAD_TOLERANT_TIMEOUT;
    while !fixture.root.join("child.pid").is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(fixture.root.join("child.pid").is_file());
    drop(service);
    assert!(matches!(
        reply.blocking_recv().unwrap(),
        Err(flazsh_env::Error::Closed)
    ));
    assert_child_gone(&fixture);
    let own: i32 = fs::read_to_string(fixture.root.join("own.pid"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(wait_gone(own), "owned process survived drop");
}
#[test]
fn bounded_lru_evicts_old_environment_contexts() {
    let mut fixture = Fixture::new("context");
    let service = fixture.start(LOAD_TOLERANT_TIMEOUT);
    for number in 0..513 {
        fixture
            .values
            .insert("INPUT".into(), number.to_string().into());
        let request = fixture.request(number, 0);
        assert!(call(&service, request.clone())
            .fresh_for(&request)
            .is_some());
    }
    assert_eq!(fixture.count(), 513);
    fixture.values.insert("INPUT".into(), "512".into());
    assert!(matches!(
        call(&service, fixture.request(514, 0)).outcome,
        Outcome::Fresh {
            cache_hit: true,
            ..
        }
    ));
    assert_eq!(fixture.count(), 513);
    fixture.values.insert("INPUT".into(), "0".into());
    call(&service, fixture.request(515, 0));
    assert_eq!(fixture.count(), 514);
}
