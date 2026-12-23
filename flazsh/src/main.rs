//! flazsh daemon entrypoint.
//!
//! The reactor runs on a `current_thread` runtime (spec: the prompt/IPC hot path
//! must not be scheduled across a thread pool). The git and history lanes are
//! dedicated threads added in later steps.

use flazsh::metrics;
use flazsh::state::{fresh_boot_id, DaemonState};
use flazsh::transport::Server;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    // Before anything touches the lock, the socket or the environment.
    if let Some(code) = startup_args(std::env::args_os().skip(1)) {
        std::process::exit(code);
    }
    reexec_with_lean_malloc();
    init_tracing();
    trim_stderr_log();
    flazsh::transport::raise_fd_limit();

    let boot_id = fresh_boot_id();
    let boot_ms = metrics::unix_ms();
    metrics::start_boot(boot_ms);
    metrics::start_build_id();
    // The machine's uptime names a start right after a reboot, and with it the
    // slow cold-cache git jobs that follow, without reading the system logs.
    match system_uptime_s() {
        Some(system_uptime_s) => {
            tracing::info!(boot_id, system_uptime_s, "flazsh daemon starting")
        }
        None => tracing::info!(boot_id, "flazsh daemon starting"),
    }

    let state = DaemonState::new(boot_id);
    if let Some(executable) =
        direnv_executable(std::env::var_os("FLAZSH_DIRENV"), std::env::var_os("PATH"))
    {
        tracing::info!("environment provider enabled");
        state
            .environment
            .enable(flazsh_env::Config::new(executable))?;
    }
    let mut shadow = None;
    let mut history_for_hints = None;
    let mut sink = None;
    let mut gate_keeper = GateKeeper::default();
    if let Some(path) = std::env::var_os("FLAZSH_HISTORY_DB") {
        let mode = if std::env::var("FLAZSH_HISTORY_MODE").as_deref() == Ok("read-write") {
            flazsh_service::Mode::ReadWrite
        } else {
            flazsh_service::Mode::ReadOnly
        };
        sink = metrics::Sink::beside(Some(std::path::Path::new(&path)), boot_ms);
        // A corrupt, unreadable or full store degrades the daemon (history ops answer ERROR,
        // the transport, prompt and editor lanes keep serving) rather than ending every shell's
        // connection.
        let started = match flazsh_service::Service::start(std::path::PathBuf::from(&path), mode) {
            Ok((service, ready)) => ready.await?.map(|_| service),
            Err(error) => Err(error),
        };
        match started {
            Ok(service) => {
                if mode == flazsh_service::Mode::ReadOnly {
                    shadow = Some((std::path::PathBuf::from(&path), service.clone()));
                }
                history_for_hints = Some((
                    std::path::PathBuf::from(&path),
                    mode == flazsh_service::Mode::ReadWrite,
                ));
                gate_keeper = GateKeeper::new(
                    std::path::PathBuf::from(&path),
                    mode == flazsh_service::Mode::ReadWrite,
                );
                state.set_history(service, mode == flazsh_service::Mode::ReadWrite);
            }
            Err(error) => {
                tracing::error!(%error, history = ?path, "history unavailable; serving without it");
            }
        }
    }
    // Off (the default) starts nothing and leaves every frame as it was.
    state.hints.start(flazsh::hints::Settings {
        mode: flazsh_hints::config::mode(std::env::var("FLAZSH_HINTS").ok().as_deref()),
        history: history_for_hints,
        log: std::env::var_os("FLAZSH_HINTS_LOG")
            .filter(|path| !path.is_empty())
            .map(Into::into),
        path: flazsh_hints::probe::search_path(),
        deadline: flazsh::hints::DEADLINE,
    })?;
    state.prompt.start()?;
    // The STATUS op (per-pane git/dir/job state for status bars), off by default.
    if std::env::var("FLAZSH_STATUS")
        .is_ok_and(|value| matches!(value.as_str(), "on" | "1" | "true"))
    {
        state.enable_status();
        tracing::info!("status lane enabled");
    }
    if let Some((path, service)) = shadow {
        watch_shadow_history(state.prompt.clone(), path, service)?;
    }
    tokio::spawn(state.prompt.clone().run_updates());
    tokio::spawn(log_stats(state.clone(), gate_keeper, sink.clone()));
    let server = Server::new(state.clone());

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    tokio::select! {
        r = server.run() => r?,
        _ = terminate.recv() => tracing::info!("SIGTERM received; shutting down"),
        _ = interrupt.recv() => tracing::info!("SIGINT received; shutting down"),
    }

    if let Some(sink) = &sink {
        metrics::write_at_exit(&state, sink).await;
    }
    tracing::info!(sessions = state.session_count(), "flazsh daemon stopped");
    Ok(())
}

const USAGE: &str = "usage: flazsh [refit | --version]\n\nThe flazsh daemon takes no arguments; it is configured by environment:\n  FLAZSH_HISTORY_DB    history database to serve (unset: no history)\n  FLAZSH_HISTORY_MODE  read-write to record history (default: read-only)\n  FLAZSH_DIRENV        direnv executable (empty: disable)\n  FLAZSH_HINTS         failure hints: off (default), shadow (compute and log only) or show\n  FLAZSH_HINTS_LOG     file for the hints shadow log, one JSON line per hinted failure (unset: none)\n  FLAZSH_STATUS        the STATUS op (per-pane git/dir/job state): off (default) or on\n  FLAZSH_HIGHLIGHT     1 to serve syntax highlighting in edit replies (default: off)\n  FLAZSH_SOCKET        socket path (default: $TMPDIR/flazsh-$UID.sock); pair with FLAZSH_LOCK\n  FLAZSH_LOCK, TMPDIR  lock file and socket location\n  RUST_LOG             log filter (default: flazsh=info)\n\n`flazsh refit` refits the ghost show gate from FLAZSH_HISTORY_DB (the daemon runs it daily\nat low priority). The gate is off until <db>.gate exists: every ghost shows, and a better fit\nis written to <db>.gate.candidate; rename it to <db>.gate to turn the gate on.";

/// The daemon takes no arguments. `Some(exit code)` means print and stop; a stray flag must
/// never start (or fight over the lock of) a daemon. `refit` is a one-shot job.
fn startup_args(mut args: impl Iterator<Item = std::ffi::OsString>) -> Option<i32> {
    match args.next()?.to_str() {
        Some("refit") if args.next().is_none() => Some(refit()),
        // Hidden: one git job in a child the daemon's watchdog can kill (flazsh-prompt).
        Some("__git-job") => match args.next() {
            Some(directory) if args.next().is_none() => Some(
                flazsh_prompt::background::run_job_child(std::path::Path::new(&directory)),
            ),
            _ => Some(2),
        },
        Some("-h" | "--help") => {
            println!("{USAGE}");
            Some(0)
        }
        Some("-V" | "--version") if args.next().is_none() => {
            println!("flazsh {}", env!("CARGO_PKG_VERSION"));
            Some(0)
        }
        _ => {
            eprintln!("{USAGE}");
            Some(2)
        }
    }
}

/// macOS malloc caches freed large blocks (the history index rebuilds free tens
/// of MB) and counts them as footprint: measured 116 MB vs 31 MB for a 100k
/// command history after a 300-pane run. The switch is read once at malloc
/// init, so set it and re-exec (same pid, no fds opened yet). A launchd plist
/// that already sets `MallocLargeCache=0` makes this a no-op.
fn reexec_with_lean_malloc() {
    use std::os::unix::process::CommandExt;
    const GUARD: &str = "FLAZSH_LEAN_MALLOC_APPLIED";
    if !cfg!(target_os = "macos") {
        return;
    }
    if std::env::var_os(GUARD).is_some() {
        std::env::remove_var(GUARD);
        return;
    }
    if std::env::var_os("MallocLargeCache").is_some_and(|value| value == "0") {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let error = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env("MallocLargeCache", "0")
        .env(GUARD, "1")
        .exec();
    eprintln!("flazsh: lean malloc re-exec failed: {error}");
}

/// Environment provider selection. `FLAZSH_DIRENV` set to a path wins; set but
/// empty disables the provider; unset discovers an absolute, executable `direnv`
/// on `PATH`. Discovery never runs the executable.
fn direnv_executable(
    explicit: Option<std::ffi::OsString>,
    path: Option<std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(explicit) = explicit {
        return (!explicit.is_empty()).then(|| explicit.into());
    }
    std::env::split_paths(&path?)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("direnv"))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

#[cfg(test)]
mod startup_tests {
    use super::startup_args;

    #[test]
    fn no_args_start_and_any_arg_stops() {
        assert_eq!(startup_args(std::iter::empty()), None);
        assert_eq!(startup_args(["--help".into()].into_iter()), Some(0));
        assert_eq!(startup_args(["-h".into()].into_iter()), Some(0));
        assert_eq!(startup_args(["--bogus".into()].into_iter()), Some(2));
        assert_eq!(
            startup_args(["refit".into(), "--now".into()].into_iter()),
            Some(2),
            "refit takes no flags"
        );
        assert_eq!(
            startup_args(["x".into(), "--help".into()].into_iter()),
            Some(2)
        );
        assert_eq!(startup_args(["--version".into()].into_iter()), Some(0));
        assert!(
            super::USAGE.contains("FLAZSH_SOCKET") && super::USAGE.contains("FLAZSH_HIGHLIGHT")
        );
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::direnv_executable;
    use std::{ffi::OsString, os::unix::fs::PermissionsExt, path::PathBuf};

    fn directory(name: &str) -> PathBuf {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("direnv-discovery-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn explicit_path_wins_and_empty_disables() {
        let path = Some(OsString::from("/nonexistent"));
        assert_eq!(
            direnv_executable(Some("/opt/x/direnv".into()), path.clone()),
            Some(PathBuf::from("/opt/x/direnv"))
        );
        assert_eq!(direnv_executable(Some(OsString::new()), path), None);
    }

    #[test]
    fn discovery_requires_absolute_executable_regular_file() {
        let root = directory("search");
        let (plain, exec) = (root.join("plain"), root.join("exec"));
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::create_dir_all(&exec).unwrap();
        std::fs::write(plain.join("direnv"), "").unwrap();
        std::fs::set_permissions(plain.join("direnv"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        std::fs::create_dir_all(exec.join("direnv-dir").join("x")).unwrap();
        std::fs::write(exec.join("direnv"), "").unwrap();
        std::fs::set_permissions(exec.join("direnv"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let search =
            std::env::join_paths([PathBuf::from("relative"), plain, exec.clone()]).unwrap();
        assert_eq!(
            direnv_executable(None, Some(search)),
            Some(exec.join("direnv"))
        );
        assert_eq!(direnv_executable(None, None), None);
        let _ = std::fs::remove_dir_all(root);
    }
}

fn watch_shadow_history(
    prompt: std::sync::Arc<flazsh::prompt::Prompt>,
    path: std::path::PathBuf,
    service: flazsh_service::Service,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let mut changes = prompt.subscribe_external();
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    anyhow::ensure!(
        prompt.register_external(
            "shadow-history".into(),
            vec![
                flazsh_prompt::watch::Target::File(path),
                flazsh_prompt::watch::Target::File(wal.into()),
            ]
        ),
        "history watch admission failed"
    );
    let task = tokio::spawn(async move {
        loop {
            let refresh = match changes.recv().await {
                Ok(flazsh_prompt::watch::ExternalEvent::Changed(label)) => {
                    label == "shadow-history"
                }
                Ok(flazsh_prompt::watch::ExternalEvent::Coverage { label, covered }) => {
                    if label == "shadow-history" && !covered {
                        tracing::error!("shadow history native watch coverage failed");
                    }
                    false
                }
                Ok(flazsh_prompt::watch::ExternalEvent::All)
                | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            if refresh {
                while changes.try_recv().is_ok() {}
                loop {
                    match service.try_request(flazsh_service::Request::RefreshIfChanged) {
                        Ok(reply) => {
                            if let Err(error) =
                                reply.await.unwrap_or(Err(flazsh_service::Error::Closed))
                            {
                                tracing::warn!(%error, "shadow history refresh failed");
                            }
                            break;
                        }
                        Err(flazsh_service::Error::Busy) => {
                            // Retry only outstanding work; idle operation has no timer.
                            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        }
                        Err(error) => {
                            tracing::warn!(%error, "shadow history refresh admission failed");
                            return;
                        }
                    }
                }
                // Keep one follow-up refresh for any changes arriving while
                // the previous immutable catalog/index was being built.
            }
        }
    });
    Ok(task)
}

fn init_tracing() {
    use std::io::IsTerminal;
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("flazsh=info,tokio=warn"));
    // Colour escapes are for terminals; launchd's log file gets plain text.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .try_init();
}

const LOG_LIMIT: u64 = 8 * 1024 * 1024;

/// launchd's stderr log is never rotated, so the daemon bounds it by truncating
/// in place. The file is opened in append mode, so the next write lands at the
/// new end rather than at a stale offset.
fn truncate_log_over(fd: libc::c_int, limit: u64) -> Option<u64> {
    use std::os::fd::FromRawFd;
    // SAFETY: the descriptor is borrowed for this call only; ManuallyDrop keeps
    // it from being closed while stderr still owns it.
    let file = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() <= limit {
        return None;
    }
    file.set_len(0).ok()?;
    Some(meta.len())
}

fn trim_stderr_log() {
    if let Some(size) = truncate_log_over(libc::STDERR_FILENO, LOG_LIMIT) {
        tracing::info!("stderr log was {size} bytes, over {LOG_LIMIT}; truncated");
    }
}

#[cfg(test)]
mod log_tests {
    use super::{truncate_log_over, LOG_LIMIT};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;

    fn temp_log(name: &str) -> (std::path::PathBuf, std::fs::File) {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)
            .unwrap();
        (path, file)
    }

    #[test]
    fn oversized_log_is_truncated_and_the_next_append_starts_at_zero() {
        let (path, mut file) = temp_log("over");
        file.write_all(&[b'x'; 64]).unwrap();
        assert_eq!(truncate_log_over(file.as_raw_fd(), 16), Some(64));
        assert_eq!(file.metadata().unwrap().len(), 0);
        file.write_all(b"after").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "after");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn log_under_the_limit_is_untouched() {
        let (path, mut file) = temp_log("under");
        file.write_all(b"small").unwrap();
        assert_eq!(truncate_log_over(file.as_raw_fd(), LOG_LIMIT), None);
        assert_eq!(std::fs::read(&path).unwrap(), b"small");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn pipes_and_other_non_files_are_ignored() {
        let mut fds = [0; 2];
        // SAFETY: pipe(2) writes two descriptors into the array it is given.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both descriptors were just returned by pipe(2) and are closed once here.
        unsafe {
            assert_eq!(truncate_log_over(fds[0], 0), None);
            assert_eq!(truncate_log_over(fds[1], 0), None);
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flazsh_history::{Event, EventKind, History};
    use flazsh_service::{Request, Response, Service};
    use std::time::Duration;
    #[test]
    fn system_uptime_is_known_and_sane() {
        let uptime = system_uptime_s().expect("uptime");
        assert!(uptime > 0 && uptime < 10 * 365 * 86_400, "{uptime}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn external_wal_commit_refreshes_global_search_and_suggestions() {
        let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp")
            .join(format!("shadow-watch-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let database = directory.join("history.db");
        let mut writer = History::open(&database).unwrap();
        let (service, ready) = Service::start(&database, flazsh_service::Mode::ReadOnly).unwrap();
        ready.await.unwrap().unwrap();
        let prompt = std::sync::Arc::new(flazsh::prompt::Prompt::default());
        prompt.start().unwrap();
        let mut observed = prompt.subscribe_external();
        let consumer = watch_shadow_history(prompt.clone(), database, service.clone()).unwrap();
        let updates = tokio::spawn(prompt.clone().run_updates());
        // Initial coverage requests a refresh, closing the registration race.
        // The external transaction then changes the watched WAL.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            - 2000;
        writer
            .commit(&[
                Event {
                    session: "fixture".into(),
                    sequence: 1,
                    kind: EventKind::Begin {
                        command: b"watch-fresh-command".to_vec(),
                        host: b"fixture".to_vec(),
                        directory: b"/fixture".to_vec(),
                        started: now,
                    },
                },
                Event {
                    session: "fixture".into(),
                    sequence: 2,
                    kind: EventKind::End {
                        begin_sequence: 1,
                        exit_status: 0,
                        finished: now + 1000,
                    },
                },
            ])
            .unwrap();
        let mut events = Vec::new();
        let mut last_found = false;
        let mut last_suggested = false;
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                while let Ok(event) = observed.try_recv() {
                    events.push(event);
                }
                let response = service
                    .try_request(Request::SearchOpen {
                        query: b"watch-fresh".to_vec(),
                        limit: 10,
                    })
                    .unwrap()
                    .await
                    .unwrap()
                    .unwrap();
                let Response::Search { token, page } = response else {
                    panic!("unexpected search response")
                };
                let found = !page.commands.is_empty();
                service
                    .try_request(Request::SearchClose { token })
                    .unwrap()
                    .await
                    .unwrap()
                    .unwrap();
                let suggestion = service
                    .try_request(Request::Suggest {
                        context: None,
                        prefix: b"watch-fresh".to_vec(),
                    })
                    .unwrap()
                    .await
                    .unwrap()
                    .unwrap();
                last_found = found;
                last_suggested = matches!(suggestion, Response::Suggestion(Some(_)));
                if last_found && last_suggested {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "search={last_found} suggestion={last_suggested} native events={events:?}"
        );
        consumer.abort();
        updates.abort();
        drop(writer);
        drop(service);
        drop(prompt);
        let _ = std::fs::remove_dir_all(directory);
    }
}

/// Seconds since the machine booted.
fn system_uptime_s() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut boot = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut size = std::mem::size_of::<libc::timeval>();
        let mut name = [libc::CTL_KERN, libc::KERN_BOOTTIME];
        // SAFETY: `name` is a valid 2-element MIB for KERN_BOOTTIME; `boot` is a live timeval and `size` holds its exact size, so sysctl writes within bounds. A null new-value pointer with length 0 means read-only.
        let read = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                2,
                (&mut boot as *mut libc::timeval).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        (read == 0 && boot.tv_sec > 0).then(|| now.saturating_sub(boot.tv_sec as u64))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let text = std::fs::read_to_string("/proc/uptime").ok()?;
        text.split('.').next()?.trim().parse().ok()
    }
}

fn refit() -> i32 {
    let Some(history) = std::env::var_os("FLAZSH_HISTORY_DB").filter(|path| !path.is_empty())
    else {
        eprintln!("flazsh refit: FLAZSH_HISTORY_DB is not set");
        return 2;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64);
    match flazsh_service::refit::run(std::path::Path::new(&history), now) {
        Ok(decision) => {
            println!("{}", decision.summary());
            0
        }
        Err(error) => {
            eprintln!("flazsh refit: {error}");
            1
        }
    }
}

/// The mtimes of the gate files, so `reload` skips re-reading unchanged files.
#[derive(Clone, Copy, Default, PartialEq)]
struct GateMtimes {
    gate: Option<std::time::SystemTime>,
    live: Option<std::time::SystemTime>,
}

/// Keeps the live show gate in step with `<history>.gate` and the live gate's fitted
/// estimates in step with `<history>.gate.live`, and, for the daemon that records
/// history, refits them once a day in a low-priority child process (its memory and any
/// failure stay out of the daemon).
#[derive(Default)]
struct GateKeeper {
    history: Option<std::path::PathBuf>,
    records: bool,
    loaded: GateMtimes,
    child: Option<std::process::Child>,
}

impl GateKeeper {
    const REFIT_EVERY: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

    fn new(history: std::path::PathBuf, records: bool) -> Self {
        Self {
            history: Some(history),
            records,
            ..Self::default()
        }
    }

    fn tick(&mut self) {
        let Some(history) = self.history.clone() else {
            return;
        };
        self.reload(&history);
        if let Some(child) = &mut self.child {
            if matches!(child.try_wait(), Ok(None)) {
                return;
            }
            self.child = None;
            // The refit may have written a new gate: pick it up now, not in 5 minutes.
            self.reload(&history);
        }
        if self.records {
            self.maybe_refit(&history);
        }
    }

    fn reload(&mut self, history: &std::path::Path) {
        let gate_path = flazsh_service::refit::gate_path(history);
        let live_path = flazsh_service::refit::live_gate_path(history);
        let gate_modified = std::fs::metadata(&gate_path)
            .and_then(|meta| meta.modified())
            .ok();
        let live_modified = std::fs::metadata(&live_path)
            .and_then(|meta| meta.modified())
            .ok();
        let loaded = GateMtimes {
            gate: gate_modified,
            live: live_modified,
        };
        if self.loaded == loaded {
            return;
        }
        self.loaded = loaded;
        use flazsh_history::suggest::{set_estimate_gate, set_live_gate};
        // The show gate: `<history>.gate`, opt-in. Absent → off (every ghost shows).
        let show_gate = gate_modified.and_then(|_| flazsh_service::refit::load_gate(&gate_path));
        match show_gate {
            Some(gate) => {
                set_live_gate(Some(gate));
                tracing::info!(threshold = gate.threshold, "show gate on (opted in)");
            }
            None => {
                set_live_gate(None);
                if gate_modified.is_some() {
                    tracing::warn!("show gate file unreadable or invalid; every ghost shows");
                }
            }
        }
        // The estimate gate: the live gate's fitted map, read only when the show gate is off
        // (when it is on, `estimate_gate()` uses the show gate's own map).
        set_estimate_gate(
            flazsh_service::refit::load_gate(&live_path)
                .unwrap_or(flazsh_history::suggest::Gate::DEFAULT),
        );
    }

    fn maybe_refit(&mut self, history: &std::path::Path) {
        let marker = flazsh_service::refit::marker_path(history);
        let last = std::fs::metadata(&marker).and_then(|meta| meta.modified());
        match last {
            Ok(last) if last.elapsed().unwrap_or_default() < Self::REFIT_EVERY => return,
            // The first refit runs a day after the first start, not at every deploy.
            Err(_) => {
                let _ = std::fs::write(&marker, "first start\n");
                return;
            }
            Ok(_) => {}
        }
        // Mark the attempt first: a refit that dies is not retried every 5 minutes.
        let _ = std::fs::write(&marker, "started\n");
        let Ok(executable) = std::env::current_exe() else {
            return;
        };
        let mut command = if std::path::Path::new("/usr/bin/taskpolicy").exists() {
            // macOS: background CPU and I/O priority.
            let mut command = std::process::Command::new("/usr/bin/taskpolicy");
            command.arg("-b").arg(executable);
            command
        } else {
            let mut command = std::process::Command::new(executable);
            use std::os::unix::process::CommandExt;
            // SAFETY: setpriority is async-signal-safe; no allocation before exec.
            unsafe {
                command.pre_exec(|| {
                    libc::setpriority(libc::PRIO_PROCESS, 0, 19);
                    Ok(())
                });
            }
            command
        };
        command
            .arg("refit")
            .env("FLAZSH_HISTORY_DB", history)
            .stdin(std::process::Stdio::null());
        match command.spawn() {
            Ok(child) => {
                tracing::info!(pid = child.id(), "show gate refit started");
                self.child = Some(child);
            }
            Err(error) => tracing::warn!(%error, "show gate refit could not start"),
        }
    }
}

/// One INFO summary line every 5 minutes, only when a counter moved.
async fn log_stats(state: DaemonState, mut gate_keeper: GateKeeper, sink: Option<metrics::Sink>) {
    let mut previous: Vec<(&str, u64)> = Vec::new();
    let mut cadence = metrics::Cadence::default();
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(300));
    tick.tick().await;
    gate_keeper.tick();
    loop {
        tick.tick().await;
        trim_stderr_log();
        gate_keeper.tick();
        let Some(service) = state.history() else {
            continue;
        };
        // Sweep here, on the existing tick, never in the STATS read path.
        service.sweep_contexts();
        let pairs = flazsh::history::stats_pairs(&state, &service);
        // Footprint drifts constantly; log only when a counter moved.
        let moved = pairs
            .iter()
            .filter(|(name, _)| *name != "footprint_kb")
            .ne(previous
                .iter()
                .filter(|(name, _): &&(&str, u64)| *name != "footprint_kb"));
        if let Some(sink) = &sink {
            if cadence.due(moved) {
                let mut snapshot = metrics::capture(&state, &service, sink.boot_ms);
                snapshot
                    .counters
                    .extend(metrics::utility(&service, metrics::UTILITY_WAIT).await);
                let path = sink.path.clone();
                let _ = tokio::task::spawn_blocking(move || metrics::write(&path, &snapshot)).await;
            }
        }
        if !moved {
            continue;
        }
        let line = pairs
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join(" ");
        tracing::info!("stats {line}");
        previous = pairs;
    }
}
