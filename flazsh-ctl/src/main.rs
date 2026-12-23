//! flazsh-ctl — query/admin CLI. Connects to the daemon socket and sends ops.
//!
//! Usage:
//!
//! ```text
//!   flazsh-ctl hello                 # connect + HELLO, print WELCOME
//!   flazsh-ctl ping [nonce]          # HELLO + PING, print RTT
//!   flazsh-ctl send <OP> [field...]  # send an arbitrary op, print the reply
//!   flazsh-ctl jump <term...>        # exact destination followed by NUL
//!   flazsh-ctl complete <prefix...>  # history completions, each followed by NUL
//!   flazsh-ctl recent [prefix...]    # Up/Down history: newest first across sessions, NUL-terminated
//!   flazsh-ctl path                  # print the socket path
//!   flazsh-ctl metrics               # daemon metric snapshot
//!   flazsh-ctl detail <history-id>   # the "Last run" card for one history row
//!   flazsh-ctl history-picker [--query text] # the Ctrl+R picker
//!   flazsh-ctl forget [query]        # pick commands in fzf; erase them from history
//!   flazsh-ctl dashboard             # serve the analysis dashboard on a local port and open it
//!   flazsh-ctl status-line [dir [pid]] # a tmux status-bar line from the daemon's STATUS op
//!   flazsh-ctl --version             # print the version
//! ```
#![deny(missing_docs)]

mod complete;
mod dashboard;
mod forget;
mod history_picker;
mod jump;
mod status_line;

use flazsh::framing::{encode, Frame, Parser};
use flazsh::transport::socket_path;
use std::collections::VecDeque;
use std::io::IsTerminal;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const MAX_FRAME: usize = 64 * 1024;

const USAGE: &str = "usage: flazsh-ctl hello | ping [nonce] | metrics | detail <history-id> | jump <term...> | complete <prefix...> | recent [prefix...] | history-picker [--query text] | forget [query] | dashboard | status-line [dir [shell-pid]] | send <OP> [field...] | path | --version";

/// A usage error: the one form every subcommand uses, on stderr, exit 2.
fn usage(text: &str) -> ! {
    eprintln!("usage: flazsh-ctl {text}");
    std::process::exit(2);
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    // Rust ignores SIGPIPE, so `flazsh-ctl metrics | head` would panic in println!.
    // SAFETY: restoring the default disposition for SIGPIPE has no memory-safety preconditions.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("help" | "--help" | "-h") => println!("{USAGE}"),
        Some("--version" | "-V" | "version") => {
            println!("flazsh-ctl {}", env!("CARGO_PKG_VERSION"))
        }
        _ => {
            if let Err(error) = run(&args).await {
                let text = format!("{error:#}");
                // A subcommand's usage error keeps the one form `usage()` prints.
                if text.starts_with("usage: ") {
                    eprintln!("{text}");
                    std::process::exit(2);
                }
                let name = args.first().map_or("", String::as_str);
                eprintln!("flazsh-ctl {name}: {text}");
                std::process::exit(1);
            }
        }
    }
}

async fn run(args: &[String]) -> anyhow::Result<()> {
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("help");

    match cmd {
        "jump" => {
            if args.len() < 2 {
                usage("jump <term...>");
            }
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(2), jump::run(&args[1..]))
                    .await;
            let status = match result {
                Ok(Ok(found)) => {
                    if found {
                        0
                    } else {
                        1
                    }
                }
                Ok(Err(error)) => {
                    eprintln!("flazsh-ctl jump: {error}");
                    2
                }
                Err(_) => {
                    eprintln!("flazsh-ctl jump: daemon timed out");
                    2
                }
            };
            std::process::exit(status);
        }
        "complete" | "recent" => {
            let recent = args[0] == "recent";
            if !recent && args.len() < 2 {
                usage("complete <prefix...>");
            }
            let name = args[0].clone();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                complete::run(&args[1..], recent),
            )
            .await;
            let status = match result {
                Ok(Ok(found)) => i32::from(!found),
                Ok(Err(error)) => {
                    eprintln!("flazsh-ctl {name}: {error}");
                    2
                }
                Err(_) => {
                    eprintln!("flazsh-ctl {name}: daemon timed out");
                    2
                }
            };
            std::process::exit(status);
        }
        "history-picker" => history_picker::run(&args[1..]).await?,
        "forget" => std::process::exit(forget::run(&args[1..])?),
        "dashboard" => dashboard::run(&args[1..]).await?,
        "path" => {
            println!("{}", socket_path().display());
        }
        "status-line" => {
            if args.len() > 3 || args.get(2).is_some_and(|pid| pid.parse::<u32>().is_err()) {
                usage("status-line [dir [shell-pid]]");
            }
            let dir = args.get(1).cloned().unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
            status_line::run(&dir, args.get(2).map(String::as_str)).await?;
        }
        "hello" => {
            let c = Client::connect().await?;
            let w = c.welcome.clone().unwrap();
            // HELLO_ACK: F0–F3 prefix + F4 daemon_boot_id, F5 server_caps,
            // F6 history_index_generation.
            println!(
                "boot={} caps={} histgen={}",
                w.field_str(4).unwrap_or("?"),
                w.field_str(5).unwrap_or("?"),
                w.field_str(6).unwrap_or("?")
            );
        }
        "ping" => {
            let nonce = args.get(1).cloned().unwrap_or_else(|| "0".into());
            let mut c = Client::connect().await?;
            // PING: F0–F3 prefix + F4 nonce.
            let mut fields = prefix();
            fields.push(nonce.as_bytes().to_vec());
            let refs: Vec<&[u8]> = fields.iter().map(|f| f.as_slice()).collect();
            let t = Instant::now();
            let pong = c.roundtrip("PING", &refs).await?;
            anyhow::ensure!(
                pong.op == "PONG" && pong.field_str(4) == Some(&nonce),
                "invalid PONG"
            );
            let rtt = t.elapsed();
            println!(
                "PONG nonce={} rtt={:?}",
                pong.field_str(4).unwrap_or("?"),
                rtt
            );
        }
        "metrics" => {
            // METRICS: suggestion utility counts; STATS: daemon context/refresh counters.
            let mut client = Client::connect().await?;
            let fields = prefix();
            let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
            let metrics = client.roundtrip("METRICS", &refs).await?;
            anyhow::ensure!(
                metrics.op == "METRICS_RESULT",
                "unexpected METRICS response"
            );
            let names = [
                "eligible_commands",
                "shown_episodes",
                "useful_executed_accepts",
                "estimated_saved_keys",
                "correction_actions",
                "cancelled_episodes",
            ];
            for (offset, name) in names.iter().enumerate() {
                println!("{name}={}", metrics.field_str(4 + offset).unwrap_or("?"));
            }
            let stats = client.roundtrip("STATS", &refs).await?;
            anyhow::ensure!(stats.op == "STATS_RESULT", "unexpected STATS response");
            for index in 4..stats.fields.len() {
                println!("{}", stats.field_str(index).unwrap_or("?"));
            }
        }
        "detail" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: flazsh-ctl detail <history-id>"))?;
            anyhow::ensure!(
                id.parse::<i64>().is_ok_and(|value| value > 0),
                "history-id must be positive"
            );
            let mut client = Client::connect().await?;
            let mut fields = prefix();
            fields.push(id.as_bytes().to_vec());
            let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
            let detail = client.roundtrip("DETAIL", &refs).await?;
            anyhow::ensure!(detail.op == "DETAIL_RESULT", "unexpected detail response");
            let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
            println!("{}", detail_text(&detail, color)?);
        }
        "send" => {
            let op = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: flazsh-ctl send <OP> [field...]"))?;
            let fields: Vec<String> = args[2..].to_vec();
            let mut c = Client::connect().await?;
            let mut payload = prefix();
            payload.extend(fields.iter().map(|s| s.as_bytes().to_vec()));
            let field_refs: Vec<&[u8]> = payload.iter().map(Vec::as_slice).collect();
            let resp = c.roundtrip(op, &field_refs).await?;
            let texts: Vec<String> = resp.fields.iter().map(|field| safe_text(field)).collect();
            println!("op={} fields={texts:?}", resp.op);
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
    Ok(())
}

/// A connected client that has completed the HELLO handshake.
pub(crate) struct Client {
    stream: UnixStream,
    parser: Parser,
    reqid: u64,
    welcome: Option<Frame>,
    incoming: VecDeque<Frame>,
}

impl Client {
    /// Connect and perform the HELLO handshake.
    pub(crate) async fn connect() -> anyhow::Result<Client> {
        // The one override: `$FLAZSH_SOCKET`, else `$TMPDIR/flazsh-$UID.sock` — the same path
        // `flazsh-ctl path` prints and the daemon binds.
        let path = socket_path();
        let stream = UnixStream::connect(&path).await.map_err(|e| {
            anyhow::anyhow!("connect {}: {e} (is the daemon running?)", path.display())
        })?;

        let mut c = Client {
            stream,
            parser: Parser::new(MAX_FRAME),
            reqid: 1,
            welcome: None,
            incoming: VecDeque::new(),
        };
        // HELLO: standard F0–F3 prefix + F4 version, F5 caps, F6 pid, F7 cwd.
        let pid = std::process::id().to_string();
        let cwd = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let fields = hello_fields(&pid, &cwd);
        let refs: Vec<&[u8]> = fields.iter().map(|f| f.as_slice()).collect();
        let welcome = c.roundtrip("HELLO", &refs).await?;
        anyhow::ensure!(welcome.op == "HELLO_ACK", "invalid handshake reply");
        c.welcome = Some(welcome.clone());
        Ok(c)
    }

    /// Send one request and read the next response frame.
    pub(crate) async fn roundtrip(&mut self, op: &str, fields: &[&[u8]]) -> anyhow::Result<Frame> {
        let reqid = self.reqid;
        self.reqid += 1;
        let mut out = Vec::new();
        encode(&mut out, reqid, op, fields);
        self.stream.write_all(&out).await?;
        self.stream.flush().await?;

        let mut assembled = Vec::new();
        let mut next_chunk = 0usize;
        let mut total_chunks = 0usize;
        let mut original_op = String::new();
        loop {
            if let Some(f) = self.incoming.pop_front() {
                if f.op == "ERROR" {
                    anyhow::bail!(
                        "daemon refused {op}: {}",
                        f.field_str(0).unwrap_or("no reason")
                    );
                }
                anyhow::ensure!(
                    f.reqid == reqid,
                    "mismatched response: {} for request {reqid}",
                    f.op
                );
                if f.op != "CHUNK" {
                    anyhow::ensure!(next_chunk == 0, "interleaved chunked response");
                    return Ok(f);
                }
                anyhow::ensure!(f.fields.len() == 8, "invalid chunk schema");
                let index = f
                    .field_str(5)
                    .and_then(|value| value.parse::<usize>().ok())
                    .ok_or_else(|| anyhow::anyhow!("invalid chunk index"))?;
                let count = f
                    .field_str(6)
                    .and_then(|value| value.parse::<usize>().ok())
                    .ok_or_else(|| anyhow::anyhow!("invalid chunk count"))?;
                let operation = f
                    .field_str(4)
                    .ok_or_else(|| anyhow::anyhow!("invalid chunk operation"))?;
                if next_chunk == 0 {
                    total_chunks = count;
                    original_op = operation.into();
                }
                anyhow::ensure!(
                    index == next_chunk
                        && count == total_chunks
                        && operation == original_op
                        && count > 0
                        && count <= 1024,
                    "out-of-order chunks"
                );
                anyhow::ensure!(
                    f.fields[7].len() <= 4096
                        && assembled.len() + f.fields[7].len() <= 2 * 1024 * 1024,
                    "chunk transfer too large"
                );
                assembled.extend_from_slice(&f.fields[7]);
                next_chunk += 1;
                if next_chunk == total_chunks {
                    let mut result = None;
                    let mut parser = Parser::new(2 * 1024 * 1024);
                    let mut frames = 0;
                    parser
                        .feed(&assembled, |frame| {
                            frames += 1;
                            result = Some(frame)
                        })
                        .map_err(|error| anyhow::anyhow!("chunk payload: {error}"))?;
                    anyhow::ensure!(
                        frames == 1 && parser.pending() == 0,
                        "invalid completed transfer"
                    );
                    let result = result.ok_or_else(|| anyhow::anyhow!("empty transfer"))?;
                    anyhow::ensure!(
                        result.reqid == reqid && result.op == original_op,
                        "mismatched completed transfer"
                    );
                    return Ok(result);
                }
                continue;
            }
            let mut buf = [0u8; 8192];
            let n = self.stream.read(&mut buf).await?;
            anyhow::ensure!(n > 0, "daemon closed the connection");
            self.parser
                .feed(&buf[..n], |frame| self.incoming.push_back(frame))
                .map_err(|error| anyhow::anyhow!("framing: {error}"))?;
        }
    }
}

fn safe_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|character| {
            if (character.is_control() && character != '\n' && character != '\t')
                || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                '\u{fffd}'
            } else {
                character
            }
        })
        .collect()
}
/// The "Last run" card for a DETAIL_RESULT; ANSI styling only when `color`.
fn detail_text(frame: &Frame, color: bool) -> anyhow::Result<String> {
    anyhow::ensure!(
        frame.field_str(4) == Some("1") && frame.fields.len() >= 13,
        "history occurrence unavailable"
    );
    let timestamp = frame
        .field_str(6)
        .and_then(|value| value.parse::<libc::time_t>().ok());
    let time = timestamp
        .map(|timestamp| {
            // SAFETY: zeroed `tm` is valid plain C data; `localtime_r` only writes to the out-param and `timestamp` is a live local.
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            let mut buffer = [0u8; 64];
            // SAFETY: `timestamp` and `tm` are live locals; `localtime_r` only writes `tm`.
            if unsafe { libc::localtime_r(&timestamp, &mut tm) }.is_null() {
                return String::from("unknown");
            }
            // SAFETY: `buffer` is a live writable array of the length passed; the format is a NUL-terminated C literal and `tm` was filled by `localtime_r`.
            let len = unsafe {
                libc::strftime(
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    c"%Y-%m-%d %H:%M:%S".as_ptr(),
                    &tm,
                )
            };
            String::from_utf8_lossy(&buffer[..len]).into_owned()
        })
        .unwrap_or_else(|| "unknown".into());
    let status = frame
        .field_str(7)
        .filter(|value| !value.is_empty())
        .unwrap_or("running");
    let status_color = if status == "0" {
        "32"
    } else if status == "running" {
        "33"
    } else {
        "31"
    };
    let paint = |code: &str, text: &str| {
        if color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    };
    Ok(format!(
        "{}\n\nTime:       {time}\nStatus:     {}\nDuration:   {}\nSession:    {}\nHost:       {}\nDirectory:  {}\n\n{}\n{}",
        paint("1", "Last run"),
        paint(status_color, status),
        frame
            .field_str(8)
            .map_or("unknown".into(), history_picker::duration),
        frame.field_str(9).unwrap_or("unknown"),
        safe_text(&frame.fields[10]),
        safe_text(&frame.fields[11]),
        paint("1", "Command"),
        safe_text(&frame.fields[12])
    ))
}

/// The standard F0–F3 request prefix (PROTOCOL.md): session_token,
/// event_sequence, editor_generation, prompt_generation.
pub(crate) fn prefix() -> Vec<Vec<u8>> {
    vec![
        b"flazsh-ctl-token".to_vec(), // F0 session_token
        b"0".to_vec(),                // F1 event_sequence
        b"0".to_vec(),                // F2 editor_generation
        b"0".to_vec(),                // F3 prompt_generation
    ]
}

/// HELLO fields: F0–F3 prefix + F4 protocol_version, F5 client_caps,
/// F6 shell_pid, F7 cwd.
fn hello_fields(pid: &str, cwd: &str) -> Vec<Vec<u8>> {
    let mut f = prefix();
    f.push(b"1".to_vec()); // F4 protocol_version
    f.push(b"transport".to_vec()); // F5 client_caps
    f.push(pid.as_bytes().to_vec()); // F6 shell_pid
    f.push(cwd.as_bytes().to_vec()); // F7 cwd
    f
}

#[cfg(test)]
mod transfer_tests {
    use super::*;

    #[tokio::test]
    async fn empty_first_chunk_cannot_hide_an_interleaved_response() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut fields = prefix();
        fields.extend([b"PONG".to_vec(), b"0".to_vec(), b"2".to_vec(), Vec::new()]);
        let mut client = Client {
            stream,
            parser: Parser::new(MAX_FRAME),
            reqid: 1,
            welcome: None,
            incoming: VecDeque::from([
                Frame {
                    reqid: 1,
                    op: "CHUNK".into(),
                    fields,
                },
                Frame {
                    reqid: 1,
                    op: "PONG".into(),
                    fields: prefix(),
                },
            ]),
        };
        let error = client.roundtrip("PING", &[]).await.unwrap_err();
        assert!(error.to_string().contains("interleaved chunked response"));
    }

    #[test]
    fn detail_is_plain_without_color() {
        let mut fields = prefix();
        for value in [
            "1",
            "7",
            "0",
            "0",
            "12",
            "shell-one",
            "test-host",
            "/project",
            "ls -la",
        ] {
            fields.push(value.as_bytes().to_vec());
        }
        let frame = Frame {
            reqid: 1,
            op: "DETAIL_RESULT".into(),
            fields,
        };
        let plain = detail_text(&frame, false).unwrap();
        assert!(!plain.contains('\x1b'), "{plain:?}");
        assert!(
            plain.contains("Status:     0") && plain.ends_with("Command\nls -la"),
            "{plain}"
        );
        assert!(detail_text(&frame, true)
            .unwrap()
            .contains("\x1b[32m0\x1b[0m"));
    }
}
