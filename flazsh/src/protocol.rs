//! Protocol: operation names and request/response dispatch.
//!
//! This module owns the transport-level ops (HELLO, PING, CHPWD, PROMPT_CONTEXT);
//! history and suggestion ops are bridged to the history service in `history.rs`.

use crate::framing::{encode, Frame};
use crate::state::{DaemonState, PROTOCOL_VERSION};

/// Request operation names (client → daemon).
pub mod op {
    pub const HELLO: &str = "HELLO";
    pub const PING: &str = "PING";
    pub const PROMPT_CONTEXT: &str = "PROMPT_CONTEXT";
    pub const CHPWD: &str = "CHPWD";
}

/// Response / push operation names (daemon → client).
pub mod resp {
    pub const WELCOME: &str = "HELLO_ACK";
    pub const PONG: &str = "PONG";
    pub const ERROR: &str = "ERROR";
}

/// HELLO request fields (PROTOCOL.md): the standard F0–F3 prefix
/// (`session_token`, `event_sequence`, `editor_generation`, `prompt_generation`)
/// followed by F4 `protocol_version`, F5 `client_caps`, F6 `shell_pid`, F7 `cwd`.
///
/// WELCOME (HELLO_ACK) response fields: F4 `daemon_boot_id`, F5 `server_caps`,
/// F6 `history_index_generation`.
///
/// `server_caps` is a comma-separated list of the op families this daemon serves
/// (the client enables only what it sees).
///
/// Returns the registered `session_id` and the encoded WELCOME frame.
pub fn handle_hello(reqid: u64, frame: &Frame, state: &DaemonState) -> (Option<u64>, Vec<u8>) {
    if !valid_prefix(frame)
        || frame
            .field_str(4)
            .and_then(|value| value.parse::<u32>().ok())
            != Some(PROTOCOL_VERSION)
        || frame.field_str(5).is_none()
        || frame
            .field_str(6)
            .and_then(|pid| pid.parse::<u32>().ok())
            .filter(|pid| *pid > 0)
            .is_none()
        || frame.fields.get(7).is_none()
    {
        return (None, error(reqid, "invalid HELLO"));
    }
    // F6 shell_pid, F7 cwd. (F0–F5 are the standard prefix + HELLO version/caps.)
    let pid: u32 = frame.field_str(6).and_then(|s| s.parse().ok()).unwrap_or(0);
    let cwd = &frame.fields[7];

    let session_id =
        state.register_session_bytes(pid, cwd, String::new(), frame.field_str(0).unwrap().into());
    let boot_id = state.boot_id();
    // Capabilities: transport always; prompt when the prompt lane is enabled.
    let mut caps = String::from("transport");
    if state.prompt.enabled() {
        caps.push_str(",prompt");
    }
    if state.history().is_some() {
        caps.push_str(",suggest,search,detail,jump");
    }
    if state.history_writable() {
        caps.push_str(",hist,gap-audit");
    }
    if state.environment.enabled() {
        caps.push_str(",env");
    }

    let mut out = Vec::new();
    let bid = boot_id.to_string();
    // history_index_generation: 0 until the history lane lands (step 3).
    reply(
        &mut out,
        frame,
        resp::WELCOME,
        &[bid.as_bytes(), caps.as_bytes(), b"0"],
    );
    (Some(session_id), out)
}

/// Dispatch a non-HELLO request. Returns the encoded response frame.
///
/// `session_id` is the registered id (set after HELLO).
pub fn dispatch(reqid: u64, frame: &Frame, session_id: u64, state: &DaemonState) -> Vec<u8> {
    if !valid_prefix(frame) || !state.matches_token(session_id, frame.field_str(0).unwrap_or("")) {
        return error(reqid, "invalid session prefix");
    }
    let mut out = Vec::new();
    match frame.op.as_str() {
        op::PROMPT_CONTEXT => return state.prompt.dispatch(frame),
        op::PING => {
            // Echo the nonce (field 0, if present) so the client can measure RTT.
            let Some(nonce) = frame.fields.get(4) else {
                return error(reqid, "missing nonce");
            };
            reply(&mut out, frame, resp::PONG, &[nonce]);
        }
        op::CHPWD => {
            // Update the session cwd; acknowledge.
            if let Some(cwd) = frame.fields.get(4) {
                state.set_cwd_bytes(session_id, cwd);
            }
            reply(&mut out, frame, "OK", &[]);
        }
        // Not implemented in step 0 — uniform error so the client fails open.
        other => {
            let msg = format!("op `{other}` not implemented in this build");
            encode(&mut out, reqid, resp::ERROR, &[msg.as_ref()]);
        }
    }
    out
}

pub fn valid_prefix(frame: &Frame) -> bool {
    frame
        .field_str(0)
        .is_some_and(|token| !token.is_empty() && token.len() <= 128)
        && (1..4).all(|index| {
            frame
                .field_str(index)
                .and_then(|value| value.parse::<u64>().ok())
                .is_some()
        })
}
fn error(reqid: u64, message: &str) -> Vec<u8> {
    let mut out = Vec::new();
    encode(&mut out, reqid, resp::ERROR, &[message.as_bytes()]);
    out
}
fn reply(out: &mut Vec<u8>, frame: &Frame, operation: &str, extra: &[&[u8]]) {
    let fields: Vec<&[u8]> = frame.fields[..4]
        .iter()
        .map(Vec::as_slice)
        .chain(extra.iter().copied())
        .collect();
    encode(out, frame.reqid, operation, &fields);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(op: &str, fields: &[&str]) -> Frame {
        Frame {
            reqid: 3,
            op: op.into(),
            fields: fields
                .iter()
                .map(|value| value.as_bytes().to_vec())
                .collect(),
        }
    }
    fn decode(bytes: &[u8]) -> Frame {
        let mut frames = Vec::new();
        crate::framing::Parser::new(8192)
            .feed(bytes, |frame| frames.push(frame))
            .unwrap();
        frames.pop().unwrap()
    }
    #[test]
    fn handshake_and_ping_preserve_prefix_and_nonce() {
        let state = DaemonState::new(45);
        let hello = frame(
            "HELLO",
            &["stable", "0", "2", "4", "1", "transport", "17", "/project"],
        );
        let (session, bytes) = handle_hello(hello.reqid, &hello, &state);
        let welcome = decode(&bytes);
        assert_eq!(welcome.op, "HELLO_ACK");
        assert_eq!(welcome.fields[..4], hello.fields[..4]);
        assert_eq!(welcome.field_str(4), Some("45"));
        assert_eq!(welcome.field_str(6), Some("0"));
        let ping = frame("PING", &["stable", "0", "2", "4", "unique-nonce"]);
        let pong = decode(&dispatch(ping.reqid, &ping, session.unwrap(), &state));
        assert_eq!(pong.op, "PONG");
        assert_eq!(pong.field_str(4), Some("unique-nonce"));
    }
    #[test]
    fn malformed_hello_and_cross_session_tokens_are_rejected() {
        let state = DaemonState::new(45);
        let bad = frame("HELLO", &["old-pid", "tty", "/project"]);
        assert!(handle_hello(3, &bad, &state).0.is_none());
        assert_eq!(state.session_count(), 0);
        let session = state.register_session(17, "/project".into(), "".into(), "expected".into());
        let ping = frame("PING", &["other", "0", "0", "0", "nonce"]);
        assert_eq!(decode(&dispatch(3, &ping, session, &state)).op, "ERROR");
    }
    #[test]
    fn retired_operations_are_rejected_without_claiming_a_service_lane() {
        let state = DaemonState::new(45);
        let session = state.register_session(17, "/project".into(), "".into(), "stable".into());
        for operation in ["SHELL_STATE", "PROMPT"] {
            assert!(!crate::history::handles(operation));
            assert!(!crate::environment::handles(operation));
            let request = frame(operation, &["stable", "0", "0", "0"]);
            let response = decode(&dispatch(request.reqid, &request, session, &state));
            assert_eq!(response.reqid, request.reqid);
            assert_eq!(response.op, "ERROR");
            assert!(response.field_str(0).unwrap().contains("not implemented"));
        }
    }
}
