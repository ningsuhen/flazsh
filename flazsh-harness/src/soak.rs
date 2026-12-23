use crate::{client::Client, metrics};
use anyhow::{ensure, Context, Result};
use std::{
    io::Read,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    task::JoinSet,
};

struct Args {
    clients: usize,
    iters: usize,
    socket: PathBuf,
    daemon_pid: Option<u32>,
    idle: Duration,
    context: String,
    /// Churn rounds; 0 runs the single persistent-connection soak instead.
    churn: usize,
    /// `LABEL:P50_US:P99_US`: fail the run when that operation's percentile round trip exceeds it.
    budgets: Budgets,
}
/// The budgets, and every one passed so far: the run measures each op before it fails.
#[derive(Default)]
struct Budgets {
    limits: Vec<Budget>,
    over: Vec<String>,
}
impl Budgets {
    fn verdict(&self) -> Result<()> {
        ensure!(
            self.over.is_empty(),
            "budget exceeded for {}",
            self.over.join("; ")
        );
        Ok(())
    }
}
struct Budget {
    label: String,
    p50: Duration,
    p99: Duration,
}
fn budget(text: &str) -> Result<Budget> {
    let mut parts = text.split(':');
    let (Some(label), Some(p50), Some(p99), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        anyhow::bail!("budget is LABEL:P50_US:P99_US, got {text}");
    };
    Ok(Budget {
        label: label.into(),
        p50: Duration::from_micros(p50.parse()?),
        p99: Duration::from_micros(p99.parse()?),
    })
}
fn args(arguments: impl IntoIterator<Item = String>) -> Result<Args> {
    let mut result = Args {
        clients: 300,
        iters: 3000,
        socket: flazsh::transport::socket_path(),
        daemon_pid: None,
        idle: Duration::from_secs(5),
        context: "directory".into(),
        churn: 0,
        budgets: Budgets::default(),
    };
    let mut arguments = arguments.into_iter();
    while let Some(flag) = arguments.next() {
        let value = arguments.next().context("expected flag value")?;
        match flag.as_str() {
            "--clients" => result.clients = value.parse()?,
            "--iters" => result.iters = value.parse()?,
            "--socket" => result.socket = value.into(),
            "--daemon-pid" => result.daemon_pid = Some(value.parse()?),
            "--idle" => result.idle = Duration::from_secs(value.parse()?),
            "--context" => result.context = value,
            "--churn" => result.churn = value.parse()?,
            "--budget" => result.budgets.limits.push(budget(&value)?),
            _ => anyhow::bail!("unknown option: {flag}"),
        }
    }
    ensure!(
        (1..=4096).contains(&result.clients)
            && (result.clients..=10_000_000).contains(&result.iters),
        "require clients1..4096 and iters>=clients, <=10000000"
    );
    ensure!(
        (1..=600).contains(&result.idle.as_secs()),
        "idle must be1..600seconds"
    );
    ensure!(
        result.churn != 1,
        "churn needs at least 2 rounds to measure growth"
    );
    ensure!(
        ["none", "directory", "scope"].contains(&result.context.as_str()),
        "context must be none, directory, or scope"
    );
    Ok(result)
}
fn token_base() -> Result<u128> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(u128::from_le_bytes(bytes))
}
fn percentile(values: &[Duration], percent: usize) -> Option<Duration> {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted
        .get(sorted.len().saturating_sub(1) * percent.min(100) / 100)
        .copied()
}
fn latency(
    label: &str,
    values: &[Duration],
    expected: usize,
    wall: Duration,
    budgets: &mut Budgets,
) -> Result<()> {
    ensure!(
        values.len() == expected,
        "incomplete {label}: {} of {expected}",
        values.len()
    );
    println!(
        "latency operation={label} validated={} wall_ns={} p50_ns={:?} p99_ns={:?} max_ns={:?}",
        values.len(),
        wall.as_nanos(),
        percentile(values, 50).map(|d| d.as_nanos()),
        percentile(values, 99).map(|d| d.as_nanos()),
        values.iter().max().map(|d| d.as_nanos())
    );
    for budget in budgets.limits.iter().filter(|budget| budget.label == label) {
        let (p50, p99) = (percentile(values, 50), percentile(values, 99));
        if !(p50.is_some_and(|p| p <= budget.p50) && p99.is_some_and(|p| p <= budget.p99)) {
            budgets.over.push(format!(
                "{label}: p50 {p50:?} (limit {:?}), p99 {p99:?} (limit {:?})",
                budget.p50, budget.p99
            ));
        }
    }
    Ok(())
}
#[derive(Clone, Copy)]
enum Operation {
    Ping,
    Prompt,
    Edit,
    Context,
}
async fn round(
    mut clients: Vec<Client>,
    requests: usize,
    operation: Operation,
    cwd: &str,
    prefix: &str,
    mode: &str,
) -> Result<(Vec<Client>, Vec<Duration>, Duration)> {
    let start = Instant::now();
    let count = clients.len();
    let mut tasks = JoinSet::new();
    for (position, mut client) in clients.drain(..).enumerate() {
        let n = requests / count + usize::from(position < requests % count);
        let cwd = cwd.to_owned();
        let prefix = prefix.to_owned();
        let mode = mode.to_owned();
        tasks.spawn(async move {
            let mut timings = Vec::with_capacity(n);
            for _ in 0..n {
                timings.push(match operation {
                    Operation::Ping => client.ping().await?,
                    Operation::Prompt => client.prompt(&cwd).await?,
                    Operation::Edit => client.edit(&cwd, &prefix).await?,
                    Operation::Context => client.context(&cwd, &mode).await?,
                });
            }
            Ok::<_, anyhow::Error>((client, timings))
        });
    }
    let mut values = Vec::with_capacity(requests);
    while let Some(reply) = tasks.join_next().await {
        let (client, timings) = reply??;
        clients.push(client);
        values.extend(timings);
    }
    ensure!(
        clients.len() == count && values.len() == requests,
        "round lost clients or replies"
    );
    clients.sort_by_key(|client| client.index);
    Ok((clients, values, start.elapsed()))
}
async fn idle(clients: Vec<Client>, duration: Duration) -> Result<Vec<Client>> {
    let count = clients.len();
    let deadline = tokio::time::Instant::now() + duration;
    let mut tasks = JoinSet::new();
    for mut client in clients {
        tasks.spawn(async move {
            client.idle_until(deadline).await?;
            Ok::<_, anyhow::Error>(client)
        });
    }
    let mut clients = Vec::with_capacity(count);
    while let Some(client) = tasks.join_next().await {
        clients.push(client??);
    }
    ensure!(clients.len() == count, "idle lost clients");
    clients.sort_by_key(|client| client.index);
    Ok(clients)
}
async fn adversarial(socket: &std::path::Path) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut connection = UnixStream::connect(socket).await?;
        connection
            .write_all(b"18446744073709551615\t1\tPING\n")
            .await?;
        let mut byte = [0u8; 1];
        match connection.read(&mut byte).await {
            Ok(0) | Err(_) => Ok(()),
            _ => anyhow::bail!("oversized frame was not rejected"),
        }
    })
    .await
    .context("adversarial connection timeout")?
}

/// The daemon may not grow by more than this between the first and last churn round.
/// Round 1 is the baseline: it fills the caches a fresh daemon starts without.
const MAX_FOOTPRINT_GROWTH_KB: u64 = 2048;

fn stat(frame: &flazsh::framing::Frame, name: &str) -> Option<u64> {
    frame.fields.iter().skip(4).find_map(|field| {
        std::str::from_utf8(field)
            .ok()?
            .strip_prefix(name)?
            .strip_prefix('=')?
            .parse()
            .ok()
    })
}

/// Connect, send prompt (and, with a history fixture, context and EDIT) requests,
/// disconnect, repeat. The daemon reports its own footprint through STATS, so no pid is
/// needed; the run fails if it grows past `MAX_FOOTPRINT_GROWTH_KB` after round 1.
async fn churn(args: &Args, cwd: &str, prefix: &str, history: bool) -> Result<()> {
    let mut footprints = Vec::with_capacity(args.churn);
    for number in 1..=args.churn {
        let connected =
            crate::client::connect_many(&args.socket, args.clients, token_base()?, cwd).await?;
        let mut clients: Vec<Client> = connected.into_iter().map(|(client, _)| client).collect();
        let mut operations = vec![(Operation::Prompt, args.iters)];
        if history {
            operations.push((Operation::Context, args.clients));
            operations.push((Operation::Edit, args.iters));
        }
        for (operation, requests) in operations {
            let (retained, ..) = round(
                clients,
                requests,
                operation,
                cwd,
                prefix,
                if args.context == "directory" {
                    "context"
                } else {
                    &args.context
                },
            )
            .await?;
            clients = retained;
        }
        drop(clients);
        // Let the daemon reap the closed sessions before sampling.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let (mut control, _) =
            Client::connect(&args.socket, args.clients, format!("churn-{number}"), cwd).await?;
        let (frame, _) = control.request("STATS", &[], "STATS_RESULT", None).await?;
        let footprint = stat(&frame, "footprint_kb").context("daemon reports no footprint_kb")?;
        let field = |name| stat(&frame, name).map_or("?".to_string(), |value| value.to_string());
        println!(
            "churn round={number} footprint_kb={footprint} sessions={} cache_entries={} watch_groups={} sqlite_connections={} env_cache_entries={} context_models={}",
            field("sessions"),
            field("cache_entries"),
            field("watch_groups"),
            field("sqlite_connections"),
            field("env_cache_entries"),
            field("context_models"),
        );
        // After clients leave, both gauges sit within their caps and only the probe remains.
        let gauge = |name| stat(&frame, name).context(format!("daemon reports no {name}"));
        ensure!(
            gauge("env_cache_entries")? <= 512,
            "env cache over its entry cap"
        );
        ensure!(
            gauge("context_models")? <= 512,
            "context models over their cap"
        );
        ensure!(
            gauge("sessions")? == 1,
            "sessions did not return to the probe's own"
        );
        footprints.push(footprint);
    }
    let growth = footprints[footprints.len() - 1].saturating_sub(footprints[0]);
    ensure!(
        growth <= MAX_FOOTPRINT_GROWTH_KB,
        "footprint grew {growth} KB over rounds 1..{} (limit {MAX_FOOTPRINT_GROWTH_KB} KB)",
        args.churn
    );
    println!(
        "churn rounds={} growth_kb={growth} limit_kb={MAX_FOOTPRINT_GROWTH_KB} ok",
        args.churn
    );
    Ok(())
}

pub async fn run() -> Result<()> {
    run_with(std::env::args().skip(1)).await
}
/// The soak with explicit arguments, so a test can drive it in process.
pub async fn run_with(arguments: impl IntoIterator<Item = String>) -> Result<()> {
    let mut args = args(arguments)?;
    let fixture = std::env::var_os("FLAZSH_BENCH_FIXTURE_DB");
    if let Some(path) = &fixture {
        ensure!(
            std::path::Path::new(path).is_file(),
            "explicit fixture DB must exist"
        );
    }
    let cwd = std::env::var("FLAZSH_BENCH_CWD")
        .unwrap_or(std::env::current_dir()?.to_string_lossy().into_owned());
    let prefix = std::env::var("FLAZSH_BENCH_PREFIX").unwrap_or_else(|_| "git ".into());
    println!("configuration clients={} iters={} idle_seconds={} fixture_queries={} context={} frontend=one_process_persistent_sockets shell_processes=not_simulated", args.clients,args.iters,args.idle.as_secs(),fixture.is_some(),args.context);
    if args.churn > 0 {
        return churn(&args, &cwd, &prefix, fixture.is_some()).await;
    }
    let baseline = metrics::report("baseline_before_idle", args.daemon_pid);
    let started = Instant::now();
    tokio::time::sleep(args.idle).await;
    let baseline_end = metrics::report("baseline_after_idle", args.daemon_pid);
    metrics::report_delta("baseline_idle", baseline, baseline_end, started.elapsed());
    let base = token_base()?;
    let started = Instant::now();
    let mut clients = Vec::with_capacity(args.clients);
    let mut hellos = Vec::with_capacity(args.clients);
    for (client, timing) in
        crate::client::connect_many(&args.socket, args.clients, base, &cwd).await?
    {
        clients.push(client);
        hellos.push(timing);
    }
    ensure!(clients.len() == args.clients, "connection count mismatch");
    ensure!(
        clients.iter().all(|client| client.boot == clients[0].boot),
        "daemon restarted during connect"
    );
    latency(
        "HELLO",
        &hellos,
        args.clients,
        started.elapsed(),
        &mut args.budgets,
    )?;
    let (retained, values, wall) = round(
        clients,
        args.clients,
        Operation::Ping,
        &cwd,
        &prefix,
        &args.context,
    )
    .await?;
    clients = retained;
    latency(
        "warmup_PING",
        &values,
        args.clients,
        wall,
        &mut args.budgets,
    )?;
    let before_idle = metrics::report("connected_before_idle", args.daemon_pid);
    let started = Instant::now();
    clients = idle(clients, args.idle).await?;
    let after_idle = metrics::report("connected_after_idle", args.daemon_pid);
    metrics::report_delta("connected_idle", before_idle, after_idle, started.elapsed());
    let (retained, values, wall) = round(
        clients,
        args.clients,
        Operation::Ping,
        &cwd,
        &prefix,
        &args.context,
    )
    .await?;
    clients = retained;
    latency(
        "same_stream_post_idle_PING",
        &values,
        args.clients,
        wall,
        &mut args.budgets,
    )?;
    println!(
        "persistence retained_through_idle={} post_idle_verified={} reconnects_during_idle=0",
        clients.len(),
        values.len()
    );
    let before = metrics::report("before_active", args.daemon_pid);
    let active = Instant::now();
    let (retained, values, wall) = round(
        clients,
        args.iters,
        Operation::Ping,
        &cwd,
        &prefix,
        &args.context,
    )
    .await?;
    clients = retained;
    latency("PING", &values, args.iters, wall, &mut args.budgets)?;
    if fixture.is_some() {
        let mode = if args.context == "directory" {
            "context"
        } else {
            &args.context
        };
        let (retained, values, wall) = round(
            clients,
            args.clients,
            Operation::Context,
            &cwd,
            &prefix,
            mode,
        )
        .await?;
        clients = retained;
        if mode != "none" {
            latency(
                "context_prepare",
                &values,
                args.clients,
                wall,
                &mut args.budgets,
            )?;
        }
        metrics::report("after_context_prepare", args.daemon_pid);
        for (operation, label) in [
            (Operation::Prompt, "PROMPT_CONTEXT"),
            (Operation::Edit, "EDIT"),
        ] {
            let (retained, values, wall) =
                round(clients, args.iters, operation, &cwd, &prefix, &args.context).await?;
            clients = retained;
            latency(label, &values, args.iters, wall, &mut args.budgets)?;
            metrics::report(label, args.daemon_pid);
        }
    }
    let after = metrics::report("after_active", args.daemon_pid);
    metrics::report_delta("active", before, after, active.elapsed());
    let initialized_before = metrics::report("initialized_before_idle", args.daemon_pid);
    let initialized_start = Instant::now();
    clients = idle(clients, args.idle).await?;
    let initialized_after = metrics::report("initialized_after_idle", args.daemon_pid);
    metrics::report_delta(
        "initialized_idle",
        initialized_before,
        initialized_after,
        initialized_start.elapsed(),
    );
    let (retained, values, wall) = round(
        clients,
        args.clients,
        Operation::Ping,
        &cwd,
        &prefix,
        &args.context,
    )
    .await?;
    clients = retained;
    latency(
        "initialized_same_stream_post_idle_PING",
        &values,
        args.clients,
        wall,
        &mut args.budgets,
    )?;
    adversarial(&args.socket).await?;
    let victim = clients.pop().context("missing reconnect client")?;
    let (index, token, boot) = (victim.index, victim.token.clone(), victim.boot.clone());
    let retired_replies = victim.replies;
    let retired_pushes = victim.pushes;
    drop(victim);
    let (mut reconnected, _) = Client::connect(&args.socket, index, token, &cwd).await?;
    ensure!(
        reconnected.boot == boot,
        "daemon restarted during deliberate reconnect"
    );
    reconnected.ping().await?;
    clients.push(reconnected);
    let (clients, values, wall) = round(
        clients,
        args.clients,
        Operation::Ping,
        &cwd,
        &prefix,
        &args.context,
    )
    .await?;
    latency(
        "post_adversarial_PING",
        &values,
        args.clients,
        wall,
        &mut args.budgets,
    )?;
    let replies = retired_replies + clients.iter().map(|c| c.replies).sum::<usize>();
    let expected = 5 * args.clients
        + args.iters
        + 2
        + if fixture.is_some() {
            2 * args.iters
                + if args.context == "none" {
                    0
                } else {
                    args.clients
                }
        } else {
            0
        };
    ensure!(
        replies == expected,
        "total reply accounting mismatch: {replies} vs {expected}"
    );
    println!("scenario oversized_peer=rejected reconnect_same_token=validated external_restart=not_run final_connected={} total_validated_replies={} expected_replies={} validated_pushes={}",clients.len(),replies,expected,retired_pushes+clients.iter().map(|c|c.pushes).sum::<usize>());
    metrics::report("final_connected", args.daemon_pid);
    args.budgets.verdict()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn percentiles_do_not_invent_missing_latencies() {
        assert_eq!(percentile(&[], 50), None);
        assert_eq!(
            percentile(&[Duration::from_nanos(3), Duration::from_nanos(1)], 100),
            Some(Duration::from_nanos(3))
        );
    }
    #[test]
    fn stat_reads_a_named_field_after_the_prefix() {
        let frame = flazsh::framing::Frame {
            reqid: 1,
            op: "STATS_RESULT".into(),
            fields: ["a", "b", "c", "d", "sessions=3", "footprint_kb=1234"]
                .map(|field| field.as_bytes().to_vec())
                .to_vec(),
        };
        assert_eq!(stat(&frame, "footprint_kb"), Some(1234));
        assert_eq!(stat(&frame, "footprint"), None);
        assert_eq!(stat(&frame, "missing"), None);
    }
    #[test]
    fn every_budget_is_checked() {
        let mut budgets = Budgets::default();
        let slow = [Duration::from_millis(1)];
        for label in ["PROMPT_CONTEXT", "EDIT"] {
            budgets
                .limits
                .push(budget(&format!("{label}:1:1")).unwrap());
            latency(label, &slow, 1, Duration::ZERO, &mut budgets).unwrap();
        }
        let error = budgets.verdict().unwrap_err().to_string();
        assert!(
            error.contains("PROMPT_CONTEXT") && error.contains("EDIT"),
            "{error}"
        );
    }
    #[test]
    fn uneven_iterations_are_not_silently_dropped() {
        for (requests, clients) in [(3001, 300), (601, 300), (300, 300)] {
            assert_eq!(
                (0..clients)
                    .map(|i| requests / clients + usize::from(i < requests % clients))
                    .sum::<usize>(),
                requests
            );
        }
    }
}
