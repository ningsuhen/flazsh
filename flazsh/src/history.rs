//! Wire bridge to the shared bounded history service. Never touches SQLite here.
use crate::{
    framing::{encode, Frame},
    state::DaemonState,
};
use flazsh_history::feedback::{Feedback, Impression};
use flazsh_history::{Event, EventKind, GapReason, RecordingGap};
use flazsh_service::{Request, Response, UtilityEvent};

pub fn handles(operation: &str) -> bool {
    matches!(
        operation,
        "METRICS"
            | "STATS"
            | "UTILITY_ELIGIBLE"
            | "UTILITY_EPISODE"
            | "OCCURRENCES"
            | "DETAIL"
            | "BEGIN"
            | "END"
            | "RESUME"
            | "EDIT"
            | "SEARCH"
            | "SEARCH_PAGE"
            | "SEARCH_SCOPE"
            | "SEARCH_PREVIOUS"
            | "CANCEL"
            | "JUMP"
            | "COMPLETION"
            | "RECENT"
            | "VISIT"
            | "CONTEXT"
            | "GAP"
    )
}

/// Every daemon counter and gauge, in one place for `STATS`, `flazsh-ctl metrics` and the
/// periodic log line. `footprint_kb` is last so the log can ignore it when deciding whether
/// anything moved.
pub fn stats_pairs(
    state: &DaemonState,
    service: &flazsh_service::Service,
) -> Vec<(&'static str, u64)> {
    let mut pairs: Vec<_> = service
        .optional_stats()
        .pairs()
        .into_iter()
        .map(|(name, value)| (name, value as u64))
        .collect();
    pairs.extend(state.prompt.git_pairs());
    pairs.push(("sessions", state.session_count() as u64));
    pairs.push((
        "env_cache_entries",
        state.environment.cache_entries() as u64,
    ));
    pairs.push(("context_models", service.context_models() as u64));
    pairs.push((
        "sqlite_connections",
        flazsh_history::open_connections() as u64,
    ));
    pairs.push(("footprint_kb", flazsh_service::footprint_kb().unwrap_or(0)));
    pairs
}

/// Daemon-side counters as `name=value` fields after the echoed F0-F3 prefix.
fn stats(frame: &Frame, state: &DaemonState) -> Vec<u8> {
    let Some(service) = state.history() else {
        return error(frame, "history service unavailable");
    };
    if !crate::protocol::valid_prefix(frame) {
        return error(frame, "invalid STATS prefix");
    }
    let mut fields: Vec<Vec<u8>> = frame.fields[..4].to_vec();
    fields.extend(
        stats_pairs(state, &service)
            .into_iter()
            .map(|(name, value)| format!("{name}={value}").into_bytes()),
    );
    if let Some(boot_ms) = crate::metrics::boot_ms() {
        fields.push(format!("boot_ms={boot_ms}").into_bytes());
    }
    fields.extend(
        state
            .prompt
            .git_top_worktrees()
            .into_iter()
            .map(String::into_bytes),
    );
    let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    let mut out = Vec::new();
    encode(&mut out, frame.reqid, "STATS_RESULT", &refs);
    out
}

pub async fn dispatch(frame: &Frame, session_id: u64, state: &DaemonState) -> Vec<u8> {
    if frame.op == "STATS" {
        return stats(frame, state);
    }
    if frame.op == "GAP" {
        if gap_range(frame).is_none() {
            return error(frame, "invalid recording gap");
        }
        // Legacy clients report visibility only. An explicit typed reason opts
        // into audited loss; it must never turn into an ordinary DURABLE reply.
        if frame.fields.len() == 6 {
            return gap_status(frame);
        }
    }
    let (service, request) = match prepare(frame, session_id, state) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Request::SearchClose { token } = &request {
        state.untrack_search(session_id, *token);
    }
    let receiver = match service.try_request(request) {
        Ok(receiver) => receiver,
        Err(failure) => return error(frame, &failure.to_string()),
    };
    // Waiting suspends only this connection's optional request, never the reactor.
    let response = match receiver.await {
        Ok(Ok(response)) => {
            if let Response::Search { token, .. } = &response {
                state.track_search(session_id, *token);
            }
            response
        }
        Ok(Err(failure)) => return error(frame, &failure.to_string()),
        Err(_) => return error(frame, "history service stopped"),
    };
    serialize(frame, response)
}

fn prepare(
    frame: &Frame,
    session_id: u64,
    state: &DaemonState,
) -> Result<(flazsh_service::Service, Request), Vec<u8>> {
    let Some(service) = state.history() else {
        return Err(error(frame, "history unavailable"));
    };
    let Some(mut request) = parse(frame, session_id) else {
        return Err(error(frame, "invalid history request"));
    };
    use std::os::unix::ffi::OsStrExt;
    let context = match &mut request {
        Request::PrepareContext { token, directory } => Some((
            *token,
            flazsh_service::Context {
                directory: directory.clone(),
                ..Default::default()
            },
        )),
        Request::PrepareContextRich { token, context } => Some((*token, context.clone())),
        _ => None,
    };
    if let Some((token, mut context)) = context {
        if let Some(project) =
            state
                .prompt
                .project(std::path::Path::new(std::ffi::OsStr::from_bytes(
                    &context.directory,
                )))
        {
            context.project_root = Some(project.root.as_os_str().as_bytes().to_vec());
            context.project_type = project.kind;
        }
        request = Request::PrepareContextRich { token, context };
    }
    Ok((service, request))
}
pub struct OptionalResponse {
    frame: Frame,
    reply: flazsh_service::OptionalReply,
}
impl std::future::Future for OptionalResponse {
    type Output = Vec<u8>;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Vec<u8>> {
        use std::task::Poll;
        match std::pin::Pin::new(&mut self.reply).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(response) => Poll::Ready(match response {
                Ok(Ok(response)) => serialize(&self.frame, response),
                Ok(Err(failure)) => error(&self.frame, &failure.to_string()),
                Err(_) => error(&self.frame, "history service stopped"),
            }),
        }
    }
}
pub fn optional(
    frame: Frame,
    session_id: u64,
    state: &DaemonState,
) -> Result<OptionalResponse, Vec<u8>> {
    let (service, request) = prepare(&frame, session_id, state)?;
    let reply = service
        .try_optional(request)
        .map_err(|failure| error(&frame, &failure.to_string()))?;
    Ok(OptionalResponse { frame, reply })
}

/// One incomplete history command per connection; all metadata and command bytes
/// together fit the existing64KiB service admission bound. No partial commit.
#[derive(Default)]
pub struct Chunks {
    partial: Option<Partial>,
}
struct Partial {
    prefix: Vec<Vec<u8>>,
    total: usize,
    command: Vec<u8>,
    host: Vec<u8>,
    directory: Vec<u8>,
    started: Vec<u8>,
}
pub enum ChunkReply {
    Pending(Vec<u8>),
    Complete(Frame),
}
impl Chunks {
    pub fn accept(&mut self, frame: &Frame) -> Result<ChunkReply, &'static str> {
        let result = self.accept_inner(frame);
        if result.is_err() {
            self.partial = None;
        }
        result
    }
    fn accept_inner(&mut self, frame: &Frame) -> Result<ChunkReply, &'static str> {
        if frame.fields.len() != 10 {
            return Err("invalid history chunk fields");
        }
        let total = number::<usize>(frame, 4).ok_or("invalid history chunk size")?;
        let offset = number::<usize>(frame, 5).ok_or("invalid history chunk offset")?;
        let part = &frame.fields[6];
        if total == 0
            || part.is_empty()
            || total
                .checked_add(frame.fields[7].len())
                .and_then(|v| v.checked_add(frame.fields[8].len()))
                .and_then(|v| v.checked_add(frame.fields[0].len() + 40))
                .is_none_or(|v| v > 65536)
        {
            return Err("history chunk exceeds the 64 KiB admission bound");
        }
        if offset == 0 {
            if self.partial.is_some() {
                return Err("overlapping history chunks");
            }
            self.partial = Some(Partial {
                prefix: frame.fields[..4].to_vec(),
                total,
                command: Vec::with_capacity(total),
                host: frame.fields[7].clone(),
                directory: frame.fields[8].clone(),
                started: frame.fields[9].clone(),
            });
        }
        let partial = self.partial.as_mut().ok_or("history chunk missing start")?;
        if partial.prefix != frame.fields[..4]
            || partial.total != total
            || partial.command.len() != offset
            || partial.host != frame.fields[7]
            || partial.directory != frame.fields[8]
            || partial.started != frame.fields[9]
            || part.len() > total.saturating_sub(offset)
        {
            return Err("history chunk identity or offset mismatch");
        }
        partial.command.extend_from_slice(part);
        if partial.command.len() == total {
            let partial = self.partial.take().expect("checked history chunk");
            let mut fields = partial.prefix;
            fields.extend([
                partial.command,
                partial.host,
                partial.directory,
                partial.started,
            ]);
            return Ok(ChunkReply::Complete(Frame {
                reqid: frame.reqid,
                op: "BEGIN".into(),
                fields,
            }));
        }
        let next = partial.command.len().to_string();
        let mut fields: Vec<_> = frame.fields[..4].iter().map(Vec::as_slice).collect();
        fields.extend([frame.fields[1].as_slice(), next.as_bytes()]);
        let mut response = Vec::new();
        encode(&mut response, frame.reqid, "CHUNK_ACCEPTED", &fields);
        Ok(ChunkReply::Pending(response))
    }
}

pub fn chunk_error(frame: &Frame, message: &str) -> Vec<u8> {
    error(frame, message)
}
fn number<T: std::str::FromStr>(frame: &Frame, index: usize) -> Option<T> {
    frame.field_str(index)?.parse().ok()
}
fn decimal<T: std::str::FromStr>(frame: &Frame, index: usize) -> Option<T> {
    let bytes = frame.fields.get(index)?;
    if bytes.is_empty() || bytes.len() > 20 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    number(frame, index)
}
fn gap_range(frame: &Frame) -> Option<(u64, u64)> {
    let first = decimal::<u64>(frame, 4)?;
    let last = decimal::<u64>(frame, 5)?;
    (first > 0 && first <= last && last <= i64::MAX as u64).then_some((first, last))
}
fn gap_status(frame: &Frame) -> Vec<u8> {
    let mut out = Vec::new();
    let mut fields: Vec<_> = frame.fields[..4].iter().map(Vec::as_slice).collect();
    fields.extend([frame.fields[4].as_slice(), frame.fields[5].as_slice(), b"0"]);
    encode(&mut out, frame.reqid, "GAP_STATUS", &fields);
    out
}
fn parse(frame: &Frame, session_id: u64) -> Option<Request> {
    let bytes = |index: usize| frame.fields.get(index).cloned();
    Some(match frame.op.as_str() {
        "GAP" => {
            if frame.fields.len() != 7 || decimal::<u64>(frame, 1)? != 0 {
                return None;
            }
            decimal::<u64>(frame, 2)?;
            decimal::<u64>(frame, 3)?;
            let (first, last) = gap_range(frame)?;
            let gap = RecordingGap {
                session: frame.field_str(0)?.into(),
                first,
                last,
                reason: GapReason::parse(frame.field_str(6)?)?,
            };
            gap.validate().ok()?;
            Request::RecordGap(gap)
        }
        "UTILITY_ELIGIBLE" | "UTILITY_EPISODE" => return parse_utility(frame),
        "METRICS" => Request::Metrics,
        "OCCURRENCES" => Request::Occurrences {
            command: bytes(4)?,
            offset: number(frame, 5)?,
            limit: number::<usize>(frame, 6)?.clamp(1, 20),
        },
        "DETAIL" => Request::Detail {
            history_id: number(frame, 4)?,
        },
        "RESUME" => Request::Resume {
            session: frame.field_str(0)?.into(),
        },
        "BEGIN" => Request::Commit(vec![Event {
            session: frame.field_str(0)?.into(),
            sequence: number(frame, 1)?,
            kind: EventKind::Begin {
                command: bytes(4)?,
                host: bytes(5)?,
                directory: bytes(6)?,
                started: number(frame, 7)?,
            },
        }]),
        "END" => Request::Commit(vec![Event {
            session: frame.field_str(0)?.into(),
            sequence: number(frame, 1)?,
            kind: EventKind::End {
                begin_sequence: number(frame, 4)?,
                exit_status: number(frame, 5)?,
                finished: number(frame, 6)?,
            },
        }]),
        "CONTEXT" => {
            let directory = bytes(4)?;
            if frame.fields.len() == 5 {
                Request::PrepareContext {
                    token: session_id,
                    directory,
                }
            } else {
                let count = number::<usize>(frame, 5)?;
                if count > 8 || frame.fields.len() != 6 + count * 2 {
                    return None;
                }
                let recent = (0..count)
                    .map(|index| {
                        Some(flazsh_service::RecentCommand {
                            command: bytes(6 + index * 2)?,
                            exit_status: Some(number(frame, 7 + index * 2)?),
                        })
                    })
                    .collect::<Option<Vec<_>>>()?;
                Request::PrepareContextRich {
                    token: session_id,
                    context: flazsh_service::Context {
                        directory,
                        recent,
                        ..Default::default()
                    },
                }
            }
        }
        "EDIT" => {
            let prefix = bytes(4)?;
            let chars = std::str::from_utf8(&prefix).ok()?.chars().count();
            // Ghost text only completes at end of line. Mid-line edits clear it.
            if number::<usize>(frame, 5)? != chars {
                return Some(Request::Suggest {
                    context: Some(session_id),
                    prefix: Vec::new(),
                });
            }
            Request::Suggest {
                context: Some(session_id),
                prefix,
            }
        }
        "SEARCH_SCOPE" => {
            let value = bytes(5).unwrap_or_default();
            let scope = match frame.field_str(4)? {
                "global" => flazsh_service::SearchScope::Global,
                "directory" => flazsh_service::SearchScope::Directory(value),
                "session" => flazsh_service::SearchScope::Session(String::from_utf8(value).ok()?),
                _ => return None,
            };
            Request::PrepareSearchScope {
                token: session_id,
                scope,
            }
        }
        "SEARCH" => {
            let query = bytes(4)?;
            let limit = number::<usize>(frame, 6).unwrap_or(20).clamp(1, 20);
            match number::<u64>(frame, 5).unwrap_or(0) {
                0 => Request::SearchOpen { query, limit },
                scope_token => Request::SearchScopedOpen {
                    scope_token,
                    query,
                    limit,
                },
            }
        }
        "SEARCH_PAGE" => Request::SearchPage {
            token: number(frame, 4)?,
            limit: number::<usize>(frame, 5).unwrap_or(20).clamp(1, 20),
        },
        "SEARCH_PREVIOUS" => Request::SearchPrevious {
            token: number(frame, 4)?,
            limit: number::<usize>(frame, 5).unwrap_or(20).clamp(1, 20),
        },
        "CANCEL" => Request::SearchClose {
            token: number(frame, 4)?,
        },
        "VISIT" => {
            let directory = bytes(4)?;
            let timestamp_ms = number::<i64>(frame, 5)?;
            if frame.fields.len() != 6
                || directory.is_empty()
                || directory.len() > 4096
                || directory[0] != b'/'
                || directory.contains(&0)
                || timestamp_ms < 0
            {
                return None;
            }
            Request::Visit {
                directory,
                timestamp_ms,
            }
        }
        "JUMP" => Request::Jump {
            query: bytes(4)?,
            now: number(frame, 5)?,
        },
        "COMPLETION" => {
            if frame.fields.len() != 6 {
                return None;
            }
            Request::Completion {
                prefix: bytes(4)?,
                limit: number(frame, 5)?,
            }
        }
        "RECENT" => {
            if frame.fields.len() != 6 {
                return None;
            }
            Request::Recent {
                prefix: bytes(4)?,
                limit: number(frame, 5)?,
            }
        }
        _ => return None,
    })
}

/// Count-only wire grammar. Exact field counts prevent accidental command/key
/// bytes being admitted as telemetry; service admission also validates accounting.
fn parse_utility(frame: &Frame) -> Option<Request> {
    fn identity(frame: &Frame, index: usize) -> Option<u64> {
        let value = decimal::<u64>(frame, index)?;
        (value > 0 && value <= i64::MAX as u64).then_some(value)
    }
    let count = if frame.op == "UTILITY_ELIGIBLE" {
        5
    } else {
        18
    };
    if frame.fields.len() != count {
        return None;
    }
    let session = frame.field_str(0)?;
    if session.is_empty() || session.len() > 128 || decimal::<u64>(frame, 1)? != 0 {
        return None;
    }
    decimal::<u64>(frame, 2)?;
    decimal::<u64>(frame, 3)?;
    let event_id = identity(frame, 4)?;
    let event = if frame.op == "UTILITY_ELIGIBLE" {
        UtilityEvent::EligibleCommand
    } else {
        let impression = Impression {
            episode_id: identity(frame, 5)?,
            candidate_id: i64::try_from(identity(frame, 6)?).ok()?,
            policy_version: decimal(frame, 7)?,
            catalog_generation: decimal(frame, 8)?,
            context_generation: decimal(frame, 9)?,
            prefix_chars: decimal(frame, 10)?,
            candidate_chars: decimal(frame, 11)?,
            shown_at_ms: decimal(frame, 12)?,
        };
        let accepted_chars = decimal::<u32>(frame, 13)?;
        let retained_chars = decimal::<u32>(frame, 14)?;
        let accept_actions = decimal::<u32>(frame, 15)?;
        let correction_actions = decimal::<u32>(frame, 16)?;
        let executed_begin_sequence = if frame.fields[17].is_empty() {
            None
        } else {
            Some(identity(frame, 17)?)
        };
        if impression.prefix_chars >= impression.candidate_chars
            || retained_chars > accepted_chars
            || accepted_chars > impression.candidate_chars - impression.prefix_chars
            || (accepted_chars > 0 && accept_actions == 0)
            || (accepted_chars == 0 && (accept_actions != 0 || correction_actions != 0))
            || (executed_begin_sequence.is_none() && retained_chars != 0)
        {
            return None;
        }
        let estimated_saved_keys = if executed_begin_sequence.is_some() {
            i64::from(retained_chars) - i64::from(accept_actions) - i64::from(correction_actions)
        } else {
            0
        };
        UtilityEvent::Episode(Feedback {
            impression,
            accepted_chars,
            retained_chars,
            accept_actions,
            correction_actions,
            executed_begin_sequence,
            estimated_saved_keys,
        })
    };
    Some(Request::RecordUtility {
        session: session.into(),
        event_id,
        event,
    })
}
fn serialize(frame: &Frame, response: Response) -> Vec<u8> {
    let mut extra: Vec<Vec<u8>> = Vec::new();
    let operation = match response {
        Response::GapRecorded(receipt) => {
            extra.extend([
                receipt.gap.first.to_string().into_bytes(),
                receipt.gap.last.to_string().into_bytes(),
                receipt.gap.reason.as_str().as_bytes().to_vec(),
                receipt.watermark.to_string().into_bytes(),
                b"lost-range-recorded".to_vec(),
            ]);
            "GAP_RECORDED"
        }
        Response::UtilityRecorded => {
            extra.push(frame.fields[4].clone());
            "UTILITY_RECORDED"
        }
        Response::Metrics(metrics) => {
            extra.extend([
                metrics.eligible_commands.to_string().into_bytes(),
                metrics.shown_episodes.to_string().into_bytes(),
                metrics.useful_executed_accepts.to_string().into_bytes(),
                metrics.estimated_saved_keys.to_string().into_bytes(),
                metrics.correction_actions.to_string().into_bytes(),
                metrics.cancelled_episodes.to_string().into_bytes(),
            ]);
            "METRICS_RESULT"
        }
        Response::Ready => "OK",
        Response::Durable(watermarks) => {
            let watermark = watermarks
                .iter()
                .find(|watermark| Some(watermark.session.as_str()) == frame.field_str(0))
                .map(|watermark| watermark.sequence)
                .unwrap_or(0);
            extra.extend([frame.fields[0].clone(), watermark.to_string().into_bytes()]);
            "DURABLE"
        }
        Response::Resumed(watermark) => {
            extra.extend([watermark.sequence.to_string().into_bytes(), b"0".to_vec()]);
            "RESUME_ACK"
        }
        Response::ContextReady { generation, .. } => {
            extra.push(generation.to_string().into_bytes());
            "CONTEXT_READY"
        }
        Response::ScopeReady { token, generation } => {
            extra.extend([
                token.to_string().into_bytes(),
                generation.to_string().into_bytes(),
            ]);
            "SCOPE_READY"
        }
        Response::Suggestion(suggestion) => {
            let prefix = frame.fields.get(4).map(Vec::as_slice).unwrap_or_default();
            let (suffix, id, catalog, context, policy) = match suggestion {
                Some(value) if value.text.starts_with(prefix) => (
                    value.text[prefix.len()..].to_vec(),
                    value.command_id,
                    value.catalog_generation,
                    value.context_generation,
                    value.policy_version,
                ),
                _ => (Vec::new(), 0, 0, 0, 0),
            };
            extra.extend([
                frame.fields[2].clone(),
                suffix,
                crate::highlight_spans(prefix),
                Vec::new(),
                id.to_string().into_bytes(),
                catalog.to_string().into_bytes(),
                context.to_string().into_bytes(),
                policy.to_string().into_bytes(),
            ]);
            "EDIT_RESULT"
        }
        Response::Search { token, page } => {
            extra.extend([
                page.generation.to_string().into_bytes(),
                if page.next.is_some() {
                    token.to_string().into_bytes()
                } else {
                    b"0".to_vec()
                },
                page.commands.len().to_string().into_bytes(),
            ]);
            // Command rows remain byte-exact; the CLI renders/quotes them for fzf.
            extra.push(token.to_string().into_bytes());
            extra.extend(page.commands.into_iter().map(|text| text.to_vec()));
            "SEARCH_RESULT"
        }
        Response::Completion(commands) => {
            extra.push(commands.len().to_string().into_bytes());
            extra.extend(commands.into_iter().map(|text| text.to_vec()));
            "COMPLETION_RESULT"
        }
        Response::Jump(directory) => {
            extra.push(directory.unwrap_or_default());
            "JUMP_RESULT"
        }
        Response::Detail(rows) => {
            extra.push(rows.len().to_string().into_bytes());
            for row in rows {
                let optional = |value: Option<i64>| {
                    value
                        .map(|value| value.to_string().into_bytes())
                        .unwrap_or_default()
                };
                extra.extend([
                    row.id.to_string().into_bytes(),
                    optional(row.started),
                    optional(row.exit_status.map(i64::from)),
                    optional(row.duration),
                    optional(row.session),
                    row.host,
                    row.directory,
                    row.command,
                ]);
            }
            "DETAIL_RESULT"
        }
    };
    let fields: Vec<&[u8]> = frame.fields[..4]
        .iter()
        .map(Vec::as_slice)
        .chain(extra.iter().map(Vec::as_slice))
        .collect();
    let payload: usize = fields
        .iter()
        .map(|field| field.len() + field.len().to_string().len() + 1)
        .sum();
    let mut out = Vec::new();
    encode(&mut out, frame.reqid, operation, &fields);
    if payload <= 8192 {
        return out;
    }
    if out.len() > 2 * 1024 * 1024 {
        return error(
            frame,
            "response exceeds bounded 2 MiB transfer; reduce page size",
        );
    }
    let mut chunks = Vec::with_capacity(out.len() + out.len() / 16);
    let count = out.len().div_ceil(4096).to_string();
    for (index, chunk) in out.chunks(4096).enumerate() {
        let index = index.to_string();
        let fields: Vec<&[u8]> = frame.fields[..4]
            .iter()
            .map(Vec::as_slice)
            .chain([
                operation.as_bytes(),
                index.as_bytes(),
                count.as_bytes(),
                chunk,
            ])
            .collect();
        encode(&mut chunks, frame.reqid, "CHUNK", &fields);
    }
    chunks
}
fn error(frame: &Frame, message: &str) -> Vec<u8> {
    if frame.op == "GAP" && gap_range(frame).is_some() {
        return gap_status(frame);
    }
    let mut out = Vec::new();
    encode(&mut out, frame.reqid, "ERROR", &[message.as_bytes()]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn utility(episode: bool) -> Frame {
        let mut fields: Vec<Vec<u8>> = ["fixture-session", "0", "3", "4", "1"]
            .into_iter()
            .map(|v| v.as_bytes().to_vec())
            .collect();
        if episode {
            fields.extend(
                [
                    "7", "12", "1", "9", "0", "2", "10", "1234", "8", "6", "2", "1", "1",
                ]
                .into_iter()
                .map(|v| v.as_bytes().to_vec()),
            );
        }
        Frame {
            reqid: 42,
            op: if episode {
                "UTILITY_EPISODE"
            } else {
                "UTILITY_ELIGIBLE"
            }
            .into(),
            fields,
        }
    }
    fn reply(bytes: &[u8]) -> Frame {
        let mut value = None;
        crate::framing::Parser::new(8192)
            .feed(bytes, |frame| value = Some(frame.clone()))
            .unwrap();
        value.unwrap()
    }
    fn gap_frame(first: &str, last: &str, reason: Option<&str>) -> Frame {
        let mut frame = utility(false);
        frame.op = "GAP".into();
        frame.fields.truncate(4);
        frame
            .fields
            .extend([first.as_bytes().to_vec(), last.as_bytes().to_vec()]);
        if let Some(reason) = reason {
            frame.fields.push(reason.as_bytes().to_vec());
        }
        frame
    }
    #[test]
    fn audited_gap_wire_has_exact_bounded_typed_count_only_fields() {
        let valid = gap_frame("1", "128", Some("retry-buffer-overflow"));
        assert!(matches!(
            parse(&valid, 1),
            Some(Request::RecordGap(RecordingGap {
                first: 1,
                last: 128,
                reason: GapReason::RetryBufferOverflow,
                ..
            }))
        ));
        for (index, value) in [
            (0, ""),
            (1, "1"),
            (2, "+1"),
            (3, "18446744073709551616"),
            (4, "0"),
            (4, "+1"),
            (5, "0"),
            (5, "9223372036854775808"),
            (6, "private command bytes"),
        ] {
            let mut invalid = valid.clone();
            invalid.fields[index] = value.as_bytes().to_vec();
            assert!(parse(&invalid, 1).is_none(), "accepted gap field {index}");
        }
        assert!(parse(&gap_frame("1", "128", None), 1).is_none());
        let mut extra = valid;
        extra.fields.push(b"extra".to_vec());
        assert!(parse(&extra, 1).is_none());
    }
    #[tokio::test]
    async fn disconnect_closes_searches_a_killed_picker_never_cancelled() {
        use flazsh_service::{Mode, Service};
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp");
        std::fs::create_dir_all(&directory).unwrap();
        let database = directory.join(format!(
            "search-leak-{}-{}.sqlite",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let state = DaemonState::new(1);
        let (service, ready) = Service::start(&database, Mode::ReadWrite).unwrap();
        ready.await.unwrap().unwrap();
        state.set_history(service, true);
        let search = |sequence: u64| Frame {
            reqid: sequence,
            op: "SEARCH".into(),
            fields: vec![
                b"t".to_vec(),
                b"0".to_vec(),
                b"0".to_vec(),
                b"0".to_vec(),
                b"x".to_vec(),
                b"0".to_vec(),
                b"20".to_vec(),
            ],
        };
        // The service admits 32 frozen searches. Fill them from a connection
        // that then dies without CANCEL.
        for sequence in 0..32 {
            assert_eq!(
                reply(&dispatch(&search(sequence), 7, &state).await).op,
                "SEARCH_RESULT"
            );
        }
        assert_eq!(reply(&dispatch(&search(99), 8, &state).await).op, "ERROR");
        state.drop_session(7);
        let mut recovered = false;
        for _ in 0..200 {
            if reply(&dispatch(&search(100), 8, &state).await).op == "SEARCH_RESULT" {
                recovered = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            recovered,
            "slots of a disconnected session must be reclaimed"
        );
        // An explicit CANCEL is untracked, so disconnect does not close it twice.
        let opened = reply(&dispatch(&search(101), 9, &state).await);
        let cancel = Frame {
            reqid: 102,
            op: "CANCEL".into(),
            fields: vec![
                b"t".to_vec(),
                b"0".to_vec(),
                b"0".to_vec(),
                b"0".to_vec(),
                opened.fields[7].clone(),
            ],
        };
        assert_eq!(reply(&dispatch(&cancel, 9, &state).await).op, "OK");
        state.drop_session(9);
    }
    #[tokio::test]
    async fn audited_gap_wire_receipt_replay_future_events_and_readonly_failure() {
        use flazsh_service::{Mode, Service};
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp");
        std::fs::create_dir_all(&directory).unwrap();
        let database = directory.join(format!(
            "audited-gap-wire-{}-{}.sqlite",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let state = DaemonState::new(1);
        let (service, ready) = Service::start(&database, Mode::ReadWrite).unwrap();
        ready.await.unwrap().unwrap();
        state.set_history(service, true);
        let gap = gap_frame("1", "128", Some("retry-buffer-overflow"));
        for _ in 0..2 {
            let ack = reply(&dispatch(&gap, 1, &state).await);
            assert_eq!(ack.op, "GAP_RECORDED");
            assert_eq!(&ack.fields[..7], gap.fields);
            assert_eq!(ack.field_str(7), Some("128"));
            assert_eq!(ack.field_str(8), Some("lost-range-recorded"));
        }
        for unrecorded in [
            gap_frame("129", "140", None),
            gap_frame("1", "128", Some("oversized-event")),
            gap_frame("129", "140", Some("unsupported")),
            gap_frame("130", "140", Some("retry-buffer-overflow")),
        ] {
            let ack = reply(&dispatch(&unrecorded, 1, &state).await);
            assert_eq!(ack.op, "GAP_STATUS");
            assert_eq!(ack.field_str(6), Some("0"));
        }
        let mut begin = gap.clone();
        begin.op = "BEGIN".into();
        begin.fields.truncate(4);
        begin.fields[1] = b"129".to_vec();
        begin.fields.extend([
            b"recovered command".to_vec(),
            b"fixture".to_vec(),
            b"/fixture".to_vec(),
            b"1000".to_vec(),
        ]);
        let mut end = begin.clone();
        end.op = "END".into();
        end.fields.truncate(4);
        end.fields[1] = b"130".to_vec();
        end.fields
            .extend([b"129".to_vec(), b"0".to_vec(), b"2000".to_vec()]);
        for (frame, watermark) in [(&begin, "129"), (&end, "130")] {
            let ack = reply(&dispatch(frame, 1, &state).await);
            assert_eq!(ack.op, "DURABLE");
            assert_eq!(ack.field_str(5), Some(watermark));
        }
        drop(state);
        let reopened = DaemonState::new(2);
        let (service, ready) = Service::start(&database, Mode::ReadWrite).unwrap();
        ready.await.unwrap().unwrap();
        reopened.set_history(service, true);
        let ack = reply(&dispatch(&gap, 2, &reopened).await);
        assert_eq!(ack.op, "GAP_RECORDED");
        assert_eq!(ack.field_str(7), Some("130"));
        drop(reopened);
        let readonly = DaemonState::new(3);
        let (service, ready) = Service::start(&database, Mode::ReadOnly).unwrap();
        ready.await.unwrap().unwrap();
        readonly.set_history(service, false);
        let ack = reply(
            &dispatch(
                &gap_frame("131", "140", Some("retry-buffer-overflow")),
                3,
                &readonly,
            )
            .await,
        );
        assert_eq!(ack.op, "GAP_STATUS");
        assert_eq!(ack.field_str(6), Some("0"));
        let history = flazsh_history::History::open_readonly(&database).unwrap();
        assert_eq!(history.watermark("fixture-session").unwrap(), 130);
        assert_eq!(history.commands().unwrap().len(), 1);
    }
    #[test]
    fn utility_wire_is_count_only_bounded_and_recomputes_credit() {
        let frame = utility(true);
        assert!(handles(&frame.op));
        let Some(Request::RecordUtility {
            session,
            event_id,
            event: UtilityEvent::Episode(feedback),
        }) = parse(&frame, 99)
        else {
            panic!("episode not parsed")
        };
        assert_eq!(session, "fixture-session");
        assert_eq!(event_id, 1);
        assert_eq!(feedback.impression.episode_id, 7);
        assert_eq!(feedback.impression.candidate_id, 12);
        assert_eq!(feedback.estimated_saved_keys, 3);
        let mut cancelled = frame.clone();
        cancelled.fields[17].clear();
        cancelled.fields[14] = b"0".to_vec();
        let Some(Request::RecordUtility {
            event: UtilityEvent::Episode(feedback),
            ..
        }) = parse(&cancelled, 1)
        else {
            panic!("cancel not parsed")
        };
        assert_eq!(feedback.estimated_saved_keys, 0);
        // Repeated accept/correct cycles can use more actions than the number
        // of distinct candidate characters; preserve that negative utility.
        let mut corrected = frame.clone();
        corrected.fields[13] = b"1".to_vec();
        corrected.fields[14] = b"1".to_vec();
        corrected.fields[15] = b"3".to_vec();
        corrected.fields[16] = b"2".to_vec();
        let Some(Request::RecordUtility {
            event: UtilityEvent::Episode(feedback),
            ..
        }) = parse(&corrected, 1)
        else {
            panic!("repeated acceptance/correction was rejected");
        };
        assert_eq!(feedback.estimated_saved_keys, -4);
        for (index, invalid) in [
            (0, ""),
            (1, "1"),
            (2, "18446744073709551616"),
            (3, "+1"),
            (4, "0"),
            (4, "9223372036854775808"),
            (5, "0"),
            (6, "-1"),
            (7, "18446744073709551616"),
            (8, "private command"),
            (9, " 1"),
            (10, "10"),
            (11, "4294967296"),
            (12, "-1"),
            (12, "9223372036854775808"),
            (13, "9"),
            (14, "9"),
            (15, "0"),
            (16, "4294967296"),
            (17, "0"),
            (17, "9223372036854775808"),
        ] {
            let mut malformed = frame.clone();
            malformed.fields[index] = invalid.as_bytes().to_vec();
            assert!(
                parse(&malformed, 1).is_none(),
                "accepted field {index}: {invalid}"
            );
        }
        for length in [0, 4, 17, 19] {
            let mut malformed = frame.clone();
            malformed
                .fields
                .resize(length, b"unexpected command bytes".to_vec());
            assert!(parse(&malformed, 1).is_none());
        }
        let mut invalid = utility(false);
        invalid.fields[0] = vec![b'x'; 129];
        assert!(parse(&invalid, 1).is_none());
        cancelled.fields[14] = b"1".to_vec();
        assert!(parse(&cancelled, 1).is_none());
    }
    #[tokio::test]
    async fn utility_wire_ack_replay_conflict_reopen_and_readonly_private_fixture() {
        use flazsh_service::{Mode, Service};
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp");
        std::fs::create_dir_all(&directory).unwrap();
        let database = directory.join(format!(
            "utility-wire-{}-{}.sqlite",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let state = DaemonState::new(1);
        let (service, ready) = Service::start(&database, Mode::ReadWrite).unwrap();
        ready.await.unwrap().unwrap();
        state.set_history(service, true);
        let eligible = utility(false);
        let mut episode = utility(true);
        episode.fields[4] = b"2".to_vec();
        // Exercise real field framing before the daemon bridge, not just the
        // typed service seam. A lost reply then reuses this exact decoded event.
        let mut wire = Vec::new();
        let fields: Vec<_> = episode.fields.iter().map(Vec::as_slice).collect();
        encode(&mut wire, episode.reqid, &episode.op, &fields);
        let episode = reply(&wire);
        for frame in [&eligible, &episode, &episode] {
            let ack = reply(&dispatch(frame, 1, &state).await);
            assert_eq!(ack.op, "UTILITY_RECORDED");
            assert_eq!(ack.fields, frame.fields[..5]);
        }
        let mut conflicting = episode.clone();
        conflicting.fields[14] = b"5".to_vec();
        assert_eq!(reply(&dispatch(&conflicting, 1, &state).await).op, "ERROR");
        let mut metrics = eligible.clone();
        metrics.op = "METRICS".into();
        metrics.fields.truncate(4);
        let snapshot = reply(&dispatch(&metrics, 1, &state).await);
        assert_eq!(
            &snapshot.fields[4..],
            &[
                b"1".to_vec(),
                b"1".to_vec(),
                b"1".to_vec(),
                b"3".to_vec(),
                b"1".to_vec(),
                b"0".to_vec()
            ]
        );
        drop(state);
        let reopened = DaemonState::new(2);
        let (service, ready) = Service::start(&database, Mode::ReadWrite).unwrap();
        ready.await.unwrap().unwrap();
        reopened.set_history(service, true);
        assert_eq!(
            reply(&dispatch(&episode, 2, &reopened).await).op,
            "UTILITY_RECORDED"
        );
        assert_eq!(
            reply(&dispatch(&metrics, 2, &reopened).await).fields,
            snapshot.fields
        );
        drop(reopened);
        let readonly = DaemonState::new(3);
        let (service, ready) = Service::start(&database, Mode::ReadOnly).unwrap();
        ready.await.unwrap().unwrap();
        readonly.set_history(service, false);
        assert_eq!(reply(&dispatch(&episode, 3, &readonly).await).op, "ERROR");
        assert_eq!(
            reply(&dispatch(&metrics, 3, &readonly).await).fields,
            snapshot.fields
        );
    }
    fn chunk(total: usize, offset: usize, part: &[u8]) -> Frame {
        Frame {
            reqid: offset as u64 + 1,
            op: "HISTORY_CHUNK".into(),
            fields: vec![
                b"session".to_vec(),
                b"1".to_vec(),
                b"0".to_vec(),
                b"0".to_vec(),
                total.to_string().into_bytes(),
                offset.to_string().into_bytes(),
                part.to_vec(),
                b"fixture-host".to_vec(),
                b"/fixture".to_vec(),
                b"2000".to_vec(),
            ],
        }
    }
    #[test]
    fn history_chunks_preserve_binary_command_and_only_complete_at_exact_total() {
        let bytes = b"printf '\n\t\0\xff'; false";
        let mut chunks = Chunks::default();
        assert!(matches!(
            chunks.accept(&chunk(bytes.len(), 0, &bytes[..7])),
            Ok(ChunkReply::Pending(_))
        ));
        let Ok(ChunkReply::Complete(frame)) = chunks.accept(&chunk(bytes.len(), 7, &bytes[7..]))
        else {
            panic!("chunk not completed")
        };
        assert_eq!(frame.op, "BEGIN");
        assert_eq!(frame.fields[4], bytes);
        let Some(Request::Commit(events)) = parse(&frame, 1) else {
            panic!("completed begin not parsed")
        };
        assert!(matches!(&events[0].kind,EventKind::Begin {command,..} if command==bytes));
    }
    #[test]
    fn malformed_oversized_or_reordered_chunks_cannot_commit_partial_data() {
        let mut chunks = Chunks::default();
        assert!(chunks.accept(&chunk(8, 1, b"x")).is_err());
        assert!(chunks.accept(&chunk(usize::MAX, 0, b"x")).is_err());
        assert!(matches!(
            chunks.accept(&chunk(8, 0, b"ab")),
            Ok(ChunkReply::Pending(_))
        ));
        assert!(chunks.accept(&chunk(8, 3, b"c")).is_err());
        assert!(matches!(
            chunks.accept(&chunk(2, 0, b"ok")),
            Ok(ChunkReply::Complete(_))
        ));
        assert!(matches!(
            chunks.accept(&chunk(8, 0, b"a")),
            Ok(ChunkReply::Pending(_))
        ));
        let mut changed = chunk(8, 1, b"b");
        changed.fields[1] = b"2".to_vec();
        assert!(chunks.accept(&changed).is_err());
    }
    #[tokio::test]
    async fn gap_visibility_is_explicitly_not_a_durable_acknowledgement() {
        let mut frame = chunk(2, 0, b"ok");
        frame.op = "GAP".into();
        frame.fields.truncate(4);
        frame.fields.extend([b"129".to_vec(), b"200".to_vec()]);
        let out = dispatch(&frame, 1, &DaemonState::new(1)).await;
        let mut parser = crate::framing::Parser::new(8192);
        let mut reply = None;
        parser
            .feed(&out, |frame| reply = Some(frame.clone()))
            .unwrap();
        let reply = reply.unwrap();
        assert_eq!(reply.op, "GAP_STATUS");
        assert_eq!(reply.field_str(6), Some("0"));
    }

    fn context(extra: &[&[u8]]) -> Frame {
        Frame {
            reqid: 1,
            op: "CONTEXT".into(),
            fields: [b"session".as_slice(), b"0", b"3", b"4", b"/fixture"]
                .into_iter()
                .chain(extra.iter().copied())
                .map(Vec::from)
                .collect(),
        }
    }

    #[test]
    fn recent_context_preserves_command_bytes_order_and_outcomes() {
        let frame = context(&[b"2", b"printf 'a\nb'", b"1", b"git status", b"0"]);
        let Some(Request::PrepareContextRich { token, context }) = parse(&frame, 42) else {
            panic!("rich context was not parsed");
        };
        assert_eq!(token, 42);
        assert_eq!(context.recent[0].command, b"printf 'a\nb'");
        assert_eq!(context.recent[0].exit_status, Some(1));
        assert_eq!(context.recent[1].command, b"git status");
        assert_eq!(context.recent[1].exit_status, Some(0));
    }

    #[test]
    fn malformed_recent_context_is_rejected_without_partial_application() {
        for extra in [
            vec![b"9".as_slice()],
            vec![b"1", b"command"],
            vec![b"0", b"extra"],
            vec![b"1", b"command", b"not-status"],
        ] {
            assert!(parse(&context(&extra), 42).is_none());
        }
        assert!(matches!(
            parse(&context(&[]), 42),
            Some(Request::PrepareContext { .. })
        ));
        assert!(matches!(
            parse(&context(&[b"0"]), 42),
            Some(Request::PrepareContextRich { .. })
        ));
    }
}
