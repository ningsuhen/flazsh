use anyhow::{ensure, Context, Result};
use flazsh::framing::{encode, Frame, Parser};
use std::{
    collections::VecDeque,
    path::Path,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FRAME: usize = 8192;

pub async fn connect_many(
    socket: &Path,
    count: usize,
    base: u128,
    cwd: &str,
) -> Result<Vec<(Client, Duration)>> {
    // Launchers start test processes with a 256-descriptor soft limit; one
    // socket per client needs more.
    flazsh::transport::raise_fd_limit();
    let limit = std::sync::Arc::new(tokio::sync::Semaphore::new(32));
    let mut pending = tokio::task::JoinSet::new();
    for index in 0..count {
        let socket = socket.to_owned();
        let cwd = cwd.to_owned();
        let limit = limit.clone();
        pending.spawn(async move {
            let _permit = limit.acquire().await?;
            Client::connect(
                &socket,
                index,
                format!("{:032x}", base.wrapping_add(index as u128)),
                &cwd,
            )
            .await
        });
    }
    let mut clients = Vec::with_capacity(count);
    while let Some(result) = pending.join_next().await {
        clients.push(result??);
    }
    ensure!(clients.len() == count, "connection count mismatch");
    Ok(clients)
}

pub struct Client {
    pub index: usize,
    pub token: String,
    stream: UnixStream,
    parser: Parser,
    inbox: VecDeque<Frame>,
    next: u64,
    editor: u64,
    prompt: u64,
    prompt_requests: VecDeque<(u64, Vec<Vec<u8>>)>,
    pub replies: usize,
    pub pushes: usize,
    pub boot: String,
    fixture_diagnostics: bool,
}

fn unexpected_response(frame: &Frame, expected: &str, reqid: u64, fixture: bool) -> anyhow::Error {
    let mut detail = String::new();
    if frame.op == "ERROR" {
        let body = match frame.fields.as_slice() {
            [message] => Some(message),
            fields if fields.len() >= 5 => fields.get(4),
            _ => None,
        };
        detail = if fixture {
            match body {
                Some(body) => format!(
                    " error_message=\"{}\"",
                    body.iter()
                        .copied()
                        .flat_map(std::ascii::escape_default)
                        .map(char::from)
                        .collect::<String>()
                ),
                None => " error_message=<missing>".into(),
            }
        } else {
            " error_message=<redacted:explicit_fixture_required>".into()
        };
    }
    anyhow::anyhow!("unexpected response: expected_op={expected} expected_reqid={reqid} actual_op={:?} actual_reqid={}{}",frame.op,frame.reqid,detail)
}

pub fn validate(
    frame: &Frame,
    operation: &str,
    reqid: u64,
    prefix: &[Vec<u8>],
    nonce: Option<&[u8]>,
) -> Result<()> {
    if frame.op != operation {
        return Err(unexpected_response(frame, operation, reqid, false));
    }
    ensure!(
        frame.reqid == reqid,
        "response reqid mismatch: op={operation} expected={reqid} actual={}",
        frame.reqid
    );
    ensure!(
        frame.fields.len() >= 4 && frame.fields[..4] == *prefix,
        "response prefix mismatch"
    );
    if let Some(nonce) = nonce {
        ensure!(
            frame.fields.get(4).is_some_and(|field| field == nonce),
            "response nonce mismatch"
        );
    }
    Ok(())
}

fn valid_prompt_fields(frame: &Frame) -> bool {
    match frame.fields.len() {
        8 => true,
        10 => {
            frame.fields[8].len() <= 4096
                && (frame.fields[8].is_empty() || frame.fields[8].starts_with(b"/"))
                && !frame.fields[8].contains(&0)
                && frame.fields[9].len() <= 64
                && !frame.fields[9]
                    .iter()
                    .any(|byte| *byte < 32 || *byte == 127)
        }
        _ => false,
    }
}

impl Client {
    pub async fn connect(
        socket: &Path,
        index: usize,
        token: String,
        cwd: &str,
    ) -> Result<(Self, Duration)> {
        let stream = tokio::time::timeout(TIMEOUT, UnixStream::connect(socket)).await??;
        let mut client = Self {
            index,
            token,
            stream,
            parser: Parser::new(MAX_FRAME),
            inbox: VecDeque::new(),
            next: 1,
            editor: 0,
            prompt: 0,
            prompt_requests: VecDeque::new(),
            replies: 0,
            pushes: 0,
            boot: String::new(),
            fixture_diagnostics: std::env::var_os("FLAZSH_BENCH_FIXTURE_DB").is_some(),
        };
        let pid = std::process::id().to_string();
        let (frame, latency) = client
            .request(
                "HELLO",
                &[
                    b"1",
                    b"transport,prompt,suggest,search",
                    pid.as_bytes(),
                    cwd.as_bytes(),
                ],
                "HELLO_ACK",
                None,
            )
            .await?;
        ensure!(frame.fields.len() == 7, "invalid HELLO_ACK field count");
        client.boot = frame
            .field_str(4)
            .context("invalid daemon boot id")?
            .to_owned();
        Ok((client, latency))
    }
    fn prefix(&self) -> Vec<Vec<u8>> {
        vec![
            self.token.as_bytes().to_vec(),
            b"0".to_vec(),
            self.editor.to_string().into_bytes(),
            self.prompt.to_string().into_bytes(),
        ]
    }
    async fn read_frame(&mut self) -> Result<Frame> {
        loop {
            if let Some(frame) = self.inbox.pop_front() {
                return Ok(frame);
            }
            let mut buffer = [0u8; 8192];
            let count = self.stream.read(&mut buffer).await?;
            ensure!(count != 0, "persistent connection closed");
            self.parser
                .feed(&buffer[..count], |frame| self.inbox.push_back(frame))?;
            ensure!(self.inbox.len() <= 256, "response queue overflow");
        }
    }
    fn push(&mut self, frame: &Frame) -> Result<()> {
        if frame.op != "PROMPT_UPDATE" {
            return Err(unexpected_response(
                frame,
                "PROMPT_UPDATE",
                self.prompt_requests.back().map(|(id, _)| *id).unwrap_or(0),
                self.fixture_diagnostics,
            ));
        }
        let (_, prefix) = self
            .prompt_requests
            .iter()
            .find(|(reqid, _)| *reqid == frame.reqid)
            .context("push for unknown request id")?;
        validate(frame, "PROMPT_UPDATE", frame.reqid, prefix, None)?;
        ensure!(
            valid_prompt_fields(frame)
                && frame.fields[4] == prefix[3]
                && matches!(frame.field_str(6), Some("0" | "1")),
            "invalid prompt update fields"
        );
        self.pushes += 1;
        Ok(())
    }
    pub async fn request(
        &mut self,
        operation: &str,
        extra: &[&[u8]],
        response: &str,
        nonce: Option<&[u8]>,
    ) -> Result<(Frame, Duration)> {
        let reqid = self.next;
        self.next = self.next.checked_add(1).context("request id exhausted")?;
        let prefix = self.prefix();
        if operation == "PROMPT_CONTEXT" {
            self.prompt_requests.push_back((reqid, prefix.clone()));
            if self.prompt_requests.len() > 128 {
                self.prompt_requests.pop_front();
            }
        }
        let fields: Vec<_> = prefix
            .iter()
            .map(Vec::as_slice)
            .chain(extra.iter().copied())
            .collect();
        let mut wire = Vec::new();
        encode(&mut wire, reqid, operation, &fields);
        let start = Instant::now();
        let frame = tokio::time::timeout(TIMEOUT, async {
            self.stream.write_all(&wire).await?;
            loop {
                let frame = self.read_frame().await?;
                if frame.op == "PROMPT_UPDATE" {
                    self.push(&frame)?;
                    continue;
                }
                if frame.op != response {
                    return Err(unexpected_response(
                        &frame,
                        response,
                        reqid,
                        self.fixture_diagnostics,
                    ))
                    .with_context(|| {
                        format!("request_op={operation} client={} reqid={reqid}", self.index)
                    });
                }
                validate(&frame, response, reqid, &prefix, nonce)?;
                return Ok::<_, anyhow::Error>(frame);
            }
        })
        .await
        .context("request timeout")??;
        self.replies += 1;
        Ok((frame, start.elapsed()))
    }
    pub async fn ping(&mut self) -> Result<Duration> {
        let nonce = format!("{}:{}:{}", self.token, self.index, self.next);
        let (frame, latency) = self
            .request("PING", &[nonce.as_bytes()], "PONG", Some(nonce.as_bytes()))
            .await?;
        ensure!(frame.fields.len() == 5, "invalid PONG field count");
        Ok(latency)
    }
    pub async fn prompt(&mut self, cwd: &str) -> Result<Duration> {
        self.prompt += 1;
        let (frame, latency) = self
            .request(
                "PROMPT_CONTEXT",
                &[cwd.as_bytes(), b"120", b"0", b"0", b"0", b"0"],
                "PROMPT_RESULT",
                None,
            )
            .await?;
        ensure!(
            valid_prompt_fields(&frame)
                && frame.field_str(4) == Some(self.prompt.to_string().as_str())
                && matches!(frame.field_str(6), Some("0" | "1")),
            "invalid prompt result"
        );
        Ok(latency)
    }
    pub async fn edit(&mut self, cwd: &str, prefix: &str) -> Result<Duration> {
        Ok(self.edit_spans(cwd, prefix).await?.0)
    }
    /// EDIT, also returning the reply's F6 highlight spans.
    pub async fn edit_spans(&mut self, cwd: &str, prefix: &str) -> Result<(Duration, Vec<u8>)> {
        self.editor += 1;
        let cursor = prefix.chars().count().to_string();
        let (frame, latency) = self
            .request(
                "EDIT",
                &[prefix.as_bytes(), cursor.as_bytes(), cwd.as_bytes()],
                "EDIT_RESULT",
                None,
            )
            .await?;
        ensure!(
            frame.fields.len() == 12
                && frame.field_str(4) == Some(self.editor.to_string().as_str()),
            "invalid edit result"
        );
        Ok((latency, frame.fields[6].clone()))
    }
    pub async fn context(&mut self, cwd: &str, mode: &str) -> Result<Duration> {
        let (frame, latency) = match mode {
            "context" => {
                self.request("CONTEXT", &[cwd.as_bytes()], "CONTEXT_READY", None)
                    .await?
            }
            "scope" => {
                self.request(
                    "SEARCH_SCOPE",
                    &[b"directory", cwd.as_bytes()],
                    "SCOPE_READY",
                    None,
                )
                .await?
            }
            "none" => return Ok(Duration::ZERO),
            _ => anyhow::bail!("invalid context mode"),
        };
        let expected = if mode == "context" { 5 } else { 6 };
        ensure!(
            frame.fields.len() == expected
                && (4..expected).all(|i| frame
                    .field_str(i)
                    .is_some_and(|value| value.parse::<u64>().is_ok())),
            "invalid context response fields"
        );
        Ok(latency)
    }
    /// Do not write keepalives during idle. Await data/EOF until a shared deadline,
    /// validating every asynchronous frame, then return this same retained stream.
    pub async fn idle_until(&mut self, deadline: tokio::time::Instant) -> Result<()> {
        loop {
            match tokio::time::timeout_at(deadline, self.read_frame()).await {
                Err(_) => return Ok(()),
                Ok(frame) => self.push(&frame?)?,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prompt_metadata_extension_is_bounded_and_legacy_reply_stays_valid() {
        let mut frame = Frame {
            reqid: 1,
            op: "PROMPT_RESULT".into(),
            fields: vec![Vec::new(); 8],
        };
        assert!(valid_prompt_fields(&frame));
        frame
            .fields
            .extend([b"/project".to_vec(), b"rust+node".to_vec()]);
        assert!(valid_prompt_fields(&frame));
        frame.fields[8] = b"relative".to_vec();
        assert!(!valid_prompt_fields(&frame));
        frame.fields[8] = b"/project".to_vec();
        frame.fields[9] = b"rust\nspoof".to_vec();
        assert!(!valid_prompt_fields(&frame));
        frame.fields.pop();
        assert!(!valid_prompt_fields(&frame));
    }
    #[test]
    fn wrong_ids_tokens_generations_nonces_and_errors_fail_validation() {
        let prefix = vec![
            b"unique-token".to_vec(),
            b"0".to_vec(),
            b"2".to_vec(),
            b"3".to_vec(),
        ];
        let mut frame = Frame {
            reqid: 7,
            op: "PONG".into(),
            fields: prefix.iter().cloned().chain([b"nonce".to_vec()]).collect(),
        };
        assert!(validate(&frame, "PONG", 7, &prefix, Some(b"nonce")).is_ok());
        assert!(validate(&frame, "PONG", 8, &prefix, Some(b"nonce")).is_err());
        assert!(validate(&frame, "PONG", 7, &prefix, Some(b"different")).is_err());
        frame.fields[0] = b"another-token".to_vec();
        assert!(validate(&frame, "PONG", 7, &prefix, None).is_err());
        frame.fields = prefix.clone();
        frame.fields[2] = b"1".to_vec();
        assert!(validate(&frame, "PONG", 7, &prefix, None).is_err());
        frame.fields = prefix.clone();
        frame.op = "ERROR".into();
        assert!(validate(&frame, "PONG", 7, &prefix, None).is_err());
    }

    #[test]
    fn fixture_errors_retain_exact_operation_request_id_and_safe_message() {
        let frame = Frame {
            reqid: 42,
            op: "ERROR".into(),
            fields: vec![
                b"token".to_vec(),
                b"0".to_vec(),
                b"1".to_vec(),
                b"2".to_vec(),
                b"history queue full".to_vec(),
            ],
        };
        let diagnostic = unexpected_response(&frame, "EDIT_RESULT", 42, true).to_string();
        assert!(diagnostic.contains("expected_op=EDIT_RESULT"));
        assert!(diagnostic.contains("expected_reqid=42"));
        assert!(diagnostic.contains("actual_op=\"ERROR\" actual_reqid=42"));
        assert!(diagnostic.contains("error_message=\"history queue full\""));
        assert!(!diagnostic.contains("token"));
        let redacted = unexpected_response(&frame, "EDIT_RESULT", 42, false).to_string();
        assert!(!redacted.contains("history queue full"));
        assert!(redacted.contains("explicit_fixture_required"));
        let standalone = Frame {
            reqid: 9,
            op: "ERROR".into(),
            fields: vec![b"invalid EDIT\nrequest".to_vec()],
        };
        assert!(unexpected_response(&standalone, "EDIT_RESULT", 9, true)
            .to_string()
            .contains("invalid EDIT\\nrequest"));
    }
}
