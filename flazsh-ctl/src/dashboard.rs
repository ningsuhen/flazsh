//! `dashboard`: a live page on a local port. A tiny HTTP server on 127.0.0.1 serves the
//! page and its data under a random token, and exits once the page stops asking for data.
//! The page polls `data` every 10 s while it is visible. The template is
//! `assets/dashboard.html`.

use crate::Client;
use anyhow::Context;
use flazsh_metrics::history::HistoryAgg;
use flazsh_metrics::report::{self, Dashboard};
use flazsh_metrics::Snapshot;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TEMPLATE: &str = include_str!("../assets/dashboard.html");
const DATA_TOKEN: &str = "__FLAZSH_DATA__";
/// Days of history the dashboard covers.
const RANGE_MS: i64 = 90 * 24 * 60 * 60 * 1000;
/// Host label shown in the top bar; the page never carries the machine name.
const HOST_LABEL: &str = "this machine";
/// A history scan is reused this long; the scan is the expensive part of a request.
const HISTORY_TTL: Duration = Duration::from_secs(60);
/// Exit after this long without a request: the tab is gone.
const IDLE_LIMIT: Duration = Duration::from_secs(120);
/// Until the first request, wait this long: setting up an `ssh -L` tunnel takes a while.
const FIRST_REQUEST_LIMIT: Duration = Duration::from_secs(600);
/// Each daemon request is bounded; past it the page shows stored data only.
const DAEMON_WAIT: Duration = Duration::from_secs(2);
/// Bounds a request head, so a silent client cannot hold the loop.
const HEAD_WAIT: Duration = Duration::from_secs(5);
const MAX_HEAD: usize = 8 * 1024;
/// METRICS names in reply order, as `flazsh-ctl metrics` prints them.
const UTILITY: [&str; 6] = [
    "eligible_commands",
    "shown_episodes",
    "useful_executed_accepts",
    "estimated_saved_keys",
    "correction_actions",
    "cancelled_episodes",
];

pub async fn run(args: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(args.is_empty(), "usage: flazsh-ctl dashboard");
    // Shells do not see the daemon's service environment: same lookup as `forget`.
    let database = crate::forget::database()?;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("bind 127.0.0.1")?;
    let port = listener.local_addr()?.port();
    let server = Arc::new(Server {
        token: random_token()?,
        port,
        history: database,
        started: Instant::now(),
        last_request: Mutex::new(None),
        history_cache: Mutex::new(None),
    });
    // Fail here, naming the database, rather than print a URL to a page that can only 500.
    let now = now_ms()?;
    history(&server, now - RANGE_MS, now)
        .with_context(|| format!("history database {}", server.history.display()))?;
    let url = format!("http://127.0.0.1:{port}/{}/", server.token);
    println!("{url}");
    if opener().is_none() {
        println!("ssh -L {port}:127.0.0.1:{port} <this-host>");
    } else if std::io::stdout().is_terminal() {
        open_url(&url);
    }

    let mut tick = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    if let Err(error) = serve(stream, &server).await {
                        eprintln!("flazsh dashboard: {error}");
                    }
                }
            }
            _ = tick.tick() => {
                if server.idle(Instant::now()) {
                    break;
                }
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    Ok(())
}

struct Server {
    token: String,
    port: u16,
    history: PathBuf,
    started: Instant,
    /// The last page or data request; `None` before the first.
    last_request: Mutex<Option<Instant>>,
    history_cache: Mutex<Option<(Instant, Arc<HistoryAgg>)>>,
}

impl Server {
    fn idle(&self, now: Instant) -> bool {
        match *locked(&self.last_request) {
            Some(last) => idle_expired(last, now, IDLE_LIMIT),
            None => idle_expired(self.started, now, FIRST_REQUEST_LIMIT),
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// True once `limit` has passed since the last data request.
fn idle_expired(last_data: Instant, now: Instant, limit: Duration) -> bool {
    now.saturating_duration_since(last_data) >= limit
}

#[derive(Debug, PartialEq, Eq)]
enum Route {
    Page,
    Data,
    Forbidden,
    NotFound,
}

struct Request {
    method: String,
    target: String,
    host: Option<String>,
}

fn parse_head(head: &str) -> Request {
    let mut lines = head.lines();
    let mut parts = lines.next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();
    let host = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("host")
            .then(|| value.trim().to_owned())
    });
    Request {
        method,
        target,
        host,
    }
}

/// Host first (DNS rebinding), then method and the exact token paths: `/<token>/` and
/// `/<token>/data`. Everything else is not found.
fn route(request: &Request, port: u16, token: &str) -> Route {
    let allowed = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    if !request
        .host
        .as_ref()
        .is_some_and(|host| allowed.contains(host))
    {
        return Route::Forbidden;
    }
    if request.method != "GET" {
        return Route::NotFound;
    }
    let path = request.target.split('?').next().unwrap_or("");
    match path
        .strip_prefix('/')
        .and_then(|rest| rest.strip_prefix(token))
    {
        Some("/") => Route::Page,
        Some("/data") => Route::Data,
        _ => Route::NotFound,
    }
}

struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl Reply {
    fn text(status: u16, message: &str) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            body: message.as_bytes().to_vec(),
        }
    }
}

async fn serve(mut stream: TcpStream, server: &Server) -> anyhow::Result<()> {
    let head = tokio::time::timeout(HEAD_WAIT, read_head(&mut stream))
        .await
        .context("request head timed out")??;
    let request = parse_head(&head);
    let route = route(&request, server.port, &server.token);
    if matches!(route, Route::Page | Route::Data) {
        *locked(&server.last_request) = Some(Instant::now());
    }
    let reply = match route {
        Route::Forbidden => Reply::text(403, "forbidden"),
        Route::NotFound => Reply::text(404, "not found"),
        Route::Page => match gather(server).await.and_then(|page| render(&page)) {
            Ok(html) => Reply {
                status: 200,
                content_type: "text/html; charset=utf-8",
                body: html.into_bytes(),
            },
            Err(error) => {
                eprintln!("flazsh dashboard: {error:#}");
                Reply::text(500, &format!("dashboard unavailable: {error:#}"))
            }
        },
        Route::Data => match gather(server).await.and_then(|page| data_json(&page)) {
            Ok(json) => Reply {
                status: 200,
                content_type: "application/json",
                body: json.into_bytes(),
            },
            Err(error) => {
                eprintln!("flazsh dashboard: {error:#}");
                Reply::text(500, &format!("dashboard unavailable: {error:#}"))
            }
        },
    };
    write_reply(&mut stream, reply).await
}

async fn read_head(stream: &mut TcpStream) -> anyhow::Result<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|window| window == b"\r\n\r\n") && buf.len() < MAX_HEAD {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn write_reply(stream: &mut TcpStream, reply: Reply) -> anyhow::Result<()> {
    let reason = match reply.status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\nCache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:\r\n\r\n",
        status = reply.status,
        content_type = reply.content_type,
        length = reply.body.len(),
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&reply.body).await?;
    stream.shutdown().await?;
    Ok(())
}

/// Stored snapshots, history aggregates and one live reading, rendered by `report::build`.
/// A missing snapshot file or an unreachable daemon is not an error: the page renders what
/// it has.
/// What the page receives: the dashboard plus whether the daemon answered just now, so a
/// page over stored data only never claims to be live.
pub struct Page {
    dashboard: Dashboard,
    daemon_live: bool,
}

async fn gather(server: &Server) -> anyhow::Result<Page> {
    let now_ms = now_ms()?;
    let since_ms = now_ms - RANGE_MS;
    let mut snapshots = read_snapshots(
        &flazsh_metrics::store::default_path(&server.history),
        since_ms,
    )?;
    let aggregates = history(server, since_ms, now_ms)?;
    let live = live_reading(&snapshots, now_ms).await;
    let daemon_live = live.is_some();
    snapshots.extend(live);
    let dashboard = report::build(
        &snapshots,
        &aggregates,
        now_ms,
        utc_offset_s(now_ms / 1000),
        HOST_LABEL,
    );
    Ok(Page {
        dashboard,
        daemon_live,
    })
}

fn history(server: &Server, since_ms: i64, now_ms: i64) -> anyhow::Result<Arc<HistoryAgg>> {
    let mut cache = locked(&server.history_cache);
    if let Some((loaded, aggregates)) = cache.as_ref() {
        if loaded.elapsed() < HISTORY_TTL {
            return Ok(Arc::clone(aggregates));
        }
    }
    let aggregates = Arc::new(HistoryAgg::load(
        &server.history,
        since_ms,
        now_ms,
        utc_offset_s(now_ms / 1000),
    )?);
    *cache = Some((Instant::now(), Arc::clone(&aggregates)));
    Ok(aggregates)
}

/// The daemon's counters right now, as one snapshot without histograms. `None` when the
/// daemon is unreachable, or too old to report its boot time.
async fn live_reading(stored: &[Snapshot], now_ms: i64) -> Option<Snapshot> {
    let mut client = tokio::time::timeout(DAEMON_WAIT, Client::connect())
        .await
        .ok()?
        .ok()?;
    let fields = crate::prefix();
    let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    let stats = tokio::time::timeout(DAEMON_WAIT, client.roundtrip("STATS", &refs))
        .await
        .ok()?
        .ok()?;
    if stats.op != "STATS_RESULT" {
        return None;
    }
    let (boot_ms, mut counters) =
        parse_stats((4..stats.fields.len()).filter_map(|index| stats.field_str(index)));
    let metrics = tokio::time::timeout(DAEMON_WAIT, client.roundtrip("METRICS", &refs))
        .await
        .ok()?
        .ok()?;
    if metrics.op == "METRICS_RESULT" {
        let values: Vec<&str> = (4..metrics.fields.len())
            .map(|index| metrics.field_str(index).unwrap_or(""))
            .collect();
        counters.extend(parse_utility(&values));
    }
    live_snapshot(counters, boot_ms, now_ms, stored)
}

/// The `boot_ms` pair and every plain `name=number` pair of a STATS reply. Other fields
/// (worktree lines, anything not numeric) are skipped.
fn parse_stats<'a>(fields: impl Iterator<Item = &'a str>) -> (Option<i64>, Vec<(String, u64)>) {
    let mut boot_ms = None;
    let mut counters = Vec::new();
    for field in fields {
        let Some((name, value)) = field.split_once('=') else {
            continue;
        };
        if name == "boot_ms" {
            boot_ms = value.parse().ok();
            continue;
        }
        let plain = !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
        if let (true, Ok(value)) = (plain, value.parse::<u64>()) {
            counters.push((name.to_owned(), value));
        }
    }
    (boot_ms, counters)
}

/// The utility counters of a METRICS reply, in `UTILITY` order; unreadable values are dropped.
fn parse_utility(values: &[&str]) -> Vec<(String, u64)> {
    UTILITY
        .iter()
        .zip(values)
        .filter_map(|(name, value)| Some(((*name).to_owned(), value.parse::<u64>().ok()?)))
        .collect()
}

/// A live snapshot takes the build of the latest stored snapshot of the same boot, and
/// `live` when there is none. No boot time means an older daemon: no live snapshot.
fn live_snapshot(
    counters: Vec<(String, u64)>,
    boot_ms: Option<i64>,
    now_ms: i64,
    stored: &[Snapshot],
) -> Option<Snapshot> {
    let boot_ms = boot_ms?;
    let build = stored
        .iter()
        .rev()
        .find(|snap| snap.boot_ms == boot_ms)
        .map_or_else(
            || flazsh_metrics::model::LIVE_BUILD.to_owned(),
            |snap| snap.build.clone(),
        );
    Some(Snapshot {
        at_ms: now_ms,
        boot_ms,
        build,
        counters,
        histograms: Vec::new(),
    })
}

fn now_ms() -> anyhow::Result<i64> {
    let elapsed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    Ok(i64::try_from(elapsed.as_millis())?)
}

/// Opening creates the file, so check first: no daemon data yet means no snapshots.
fn read_snapshots(path: &Path, since_ms: i64) -> anyhow::Result<Vec<Snapshot>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    flazsh_metrics::store::Store::open(path)?.read_since(since_ms)
}

/// The local UTC offset at `unix_s`, in seconds, for the day boundary.
fn utc_offset_s(unix_s: i64) -> i32 {
    let timestamp = unix_s as libc::time_t;
    // SAFETY: `tm` is plain old data and `localtime_r` only writes into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `timestamp` and `tm` are live locals; `localtime_r` only writes `tm`.
    if unsafe { libc::localtime_r(&timestamp, &mut tm) }.is_null() {
        return 0;
    }
    i32::try_from(tm.tm_gmtoff).unwrap_or(0)
}

/// 128 random bits, hex: the path token that guards the page and its data.
fn random_token() -> anyhow::Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn data_json(page: &Page) -> anyhow::Result<String> {
    let mut value = serde_json::to_value(&page.dashboard)?;
    value["daemon_live"] = page.daemon_live.into();
    Ok(serde_json::to_string(&value)?)
}

/// Injects the dashboard JSON into the template. `<` is escaped so no string in the data
/// can close the `<script>` element early.
pub fn render(page: &Page) -> anyhow::Result<String> {
    let json = data_json(page)?.replace('<', "\\u003c");
    Ok(TEMPLATE.replacen(DATA_TOKEN, &json, 1))
}

/// The command that opens a URL here, or `None` when there is no display to open it on.
fn opener() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        Some("open")
    } else if std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
    {
        Some("xdg-open")
    } else {
        None
    }
}

fn open_url(url: &str) {
    if let Some(program) = opener() {
        // Opening is a convenience: a missing or failing opener never fails the command.
        let _ = std::process::Command::new(program).arg(url).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Page {
        Page {
            dashboard: serde_json::from_str(include_str!(
                "../../flazsh-metrics/tests/fixtures/dashboard.json"
            ))
            .expect("fixture parses as a Dashboard"),
            daemon_live: true,
        }
    }

    fn get(target: &str, host: Option<&str>) -> Request {
        Request {
            method: "GET".to_owned(),
            target: target.to_owned(),
            host: host.map(str::to_owned),
        }
    }

    #[test]
    fn renders_every_kpi_and_keeps_the_data_inside_its_script() {
        let page = fixture();
        let html = render(&page).unwrap();
        for kpi in &page.dashboard.kpis {
            assert!(html.contains(&kpi.id), "missing kpi {}", kpi.id);
        }
        assert!(!html.contains(DATA_TOKEN));
        assert_eq!(
            html.matches("</script>").count(),
            TEMPLATE.matches("</script>").count()
        );
    }

    #[test]
    fn hostile_strings_cannot_close_the_script_element() {
        let mut page = fixture();
        page.dashboard.host_label = "</script><b>x</b><!--".to_string();
        let html = render(&page).unwrap();
        assert_eq!(
            html.matches("</script>").count(),
            TEMPLATE.matches("</script>").count()
        );
        assert!(html.contains("\\u003c/script>"));
    }

    #[test]
    fn template_has_one_data_token_and_offline_assets_only() {
        assert_eq!(TEMPLATE.matches(DATA_TOKEN).count(), 1);
        for banned in ["https://", "<link ", "@import", "src=\"http"] {
            assert!(!TEMPLATE.contains(banned), "template references {banned}");
        }
    }

    #[test]
    fn token_and_host_gate_every_route() {
        let token = "t0k3n";
        let port = 4848;
        let local = Some("127.0.0.1:4848");
        assert_eq!(route(&get("/t0k3n/", local), port, token), Route::Page);
        assert_eq!(route(&get("/t0k3n/data", local), port, token), Route::Data);
        assert_eq!(
            route(&get("/t0k3n/data?x=1", Some("localhost:4848")), port, token),
            Route::Data
        );
        // DNS rebinding: a foreign Host is refused whatever the path.
        assert_eq!(
            route(&get("/t0k3n/", Some("evil.example:4848")), port, token),
            Route::Forbidden
        );
        assert_eq!(
            route(&get("/t0k3n/", Some("127.0.0.1:9999")), port, token),
            Route::Forbidden
        );
        assert_eq!(route(&get("/t0k3n/", None), port, token), Route::Forbidden);
        // Wrong token, missing slash, extra path, root, and non-GET are not found.
        assert_eq!(route(&get("/wrong/", local), port, token), Route::NotFound);
        assert_eq!(route(&get("/t0k3n", local), port, token), Route::NotFound);
        assert_eq!(
            route(&get("/t0k3n/other", local), port, token),
            Route::NotFound
        );
        assert_eq!(route(&get("/", local), port, token), Route::NotFound);
        let post = Request {
            method: "POST".to_owned(),
            ..get("/t0k3n/", local)
        };
        assert_eq!(route(&post, port, token), Route::NotFound);
    }

    #[test]
    fn parses_method_target_and_host() {
        let request =
            parse_head("GET /t/data HTTP/1.1\r\nHost: localhost:1\r\nUser-Agent: x\r\n\r\n");
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, "/t/data");
        assert_eq!(request.host.as_deref(), Some("localhost:1"));
    }

    #[test]
    fn data_endpoint_returns_the_dashboard_json() {
        let mut page = fixture();
        let json = data_json(&page).unwrap();
        let back: Dashboard = serde_json::from_str(&json).unwrap();
        assert_eq!(back, page.dashboard);
        assert!(json.contains("\"daemon_live\":true"), "{json}");
        // Daemon down: the page is told, so its pill says stored data only, not live.
        page.daemon_live = false;
        assert!(data_json(&page).unwrap().contains("\"daemon_live\":false"));
    }

    #[test]
    fn dashboard_non_utf8_command_is_counted_not_a_500() {
        use flazsh_history::{Event, EventKind, History};
        let dir = std::env::temp_dir().join(format!("flazsh-dash-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.db");
        let now_ms = 1_800_000_000_000;
        let begin = |sequence: u64, command: &[u8]| Event {
            session: "s".into(),
            sequence,
            kind: EventKind::Begin {
                command: command.to_vec(),
                host: b"h".to_vec(),
                directory: b"/d".to_vec(),
                started: now_ms - 60_000,
            },
        };
        History::open(&path)
            .unwrap()
            .commit(&[begin(1, b"bad-utf8 \xff"), begin(2, b"git status")])
            .unwrap();
        let aggregates = HistoryAgg::load(&path, now_ms - RANGE_MS, now_ms, 0).unwrap();
        let runs: u64 = aggregates.program_days.iter().map(|row| row.runs).sum();
        assert_eq!(runs, 2, "the bad row is counted");
        let page = Page {
            dashboard: report::build(&[], &aggregates, now_ms, 0, HOST_LABEL),
            daemon_live: false,
        };
        assert!(render(&page).is_ok() && data_json(&page).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dashboard_template_keeps_the_polish_fixes() {
        // Checked in headless Chrome at 1440 and 390 px against the fixture; these pin the code.
        for needle in [
            "<h1 class=\"name\">flazsh</h1>",                           // one h1
            "new Set(raw.map(Math.round))",                             // distinct integer ticks
            "o.centered ? 'middle'",                                    // bar labels never meet
            "r === '0.0' ? '0.0%'",                                     // no -0.0%
            "replace(/`([^`]+)`/g, '<code>$1</code>')",                 // no raw backticks
            "nav{margin:0 -16px;padding-left:16px;padding-right:16px}", // no sideways scroll
            "<span class=\"sr\">${flat ? 'about level' : k.value > prev ? 'up' : 'down'} </span>",
        ] {
            assert!(TEMPLATE.contains(needle), "template lost: {needle}");
        }
    }

    #[test]
    fn page_says_stored_data_only_and_treats_all_zero_series_as_empty() {
        assert!(TEMPLATE.contains("stored data only"));
        assert!(TEMPLATE.contains("D.daemon_live"));
        // lineChart and kpiCard: a series with no non-zero value is the empty state.
        assert!(TEMPLATE.contains("vals.some((v) => v !== 0)"));
        assert!(TEMPLATE
            .contains("const none = !nonzero(k.previous) && k.series.every((v) => !nonzero(v));"));
    }

    #[test]
    fn idle_exit_follows_the_clock() {
        let last = Instant::now();
        assert!(!idle_expired(
            last,
            last + Duration::from_secs(119),
            IDLE_LIMIT
        ));
        assert!(idle_expired(
            last,
            last + Duration::from_secs(120),
            IDLE_LIMIT
        ));
        // A clock that reads earlier than the last request never expires.
        assert!(!idle_expired(
            last + Duration::from_secs(10),
            last,
            IDLE_LIMIT
        ));
    }

    #[test]
    fn stats_reply_yields_boot_time_and_plain_counters_only() {
        let fields = [
            "boot_ms=1700000",
            "sessions=3",
            "eligible_commands=7",
            "git_top=~/x",
            "Bad Name=1",
            "footprint_kb=0",
        ];
        let (boot_ms, counters) = parse_stats(fields.into_iter());
        assert_eq!(boot_ms, Some(1_700_000));
        assert!(counters.contains(&("sessions".to_owned(), 3)));
        assert!(counters.contains(&("eligible_commands".to_owned(), 7)));
        assert!(counters.contains(&("footprint_kb".to_owned(), 0)));
        assert_eq!(counters.len(), 3);
    }

    #[test]
    fn metrics_reply_maps_to_utility_names_and_drops_unreadable_values() {
        let counters = parse_utility(&["7", "2", "x", "4", "5", "6"]);
        assert_eq!(counters.len(), 5);
        assert_eq!(counters[0], ("eligible_commands".to_owned(), 7));
        assert!(!counters
            .iter()
            .any(|(name, _)| name == "useful_executed_accepts"));
    }

    #[test]
    fn live_snapshot_matches_the_stored_build_of_its_boot() {
        let stored = [Snapshot {
            at_ms: 100,
            boot_ms: 100,
            build: "b1".to_owned(),
            ..Default::default()
        }];
        let same = live_snapshot(vec![], Some(100), 500, &stored).unwrap();
        assert_eq!(same.build, "b1");
        assert_eq!(same.at_ms, 500);
        assert!(same.histograms.is_empty());
        let newer = live_snapshot(vec![], Some(200), 500, &stored).unwrap();
        assert_eq!(newer.build, "live");
        assert!(live_snapshot(vec![], None, 500, &stored).is_none());
    }
}
