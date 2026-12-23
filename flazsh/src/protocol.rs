//! Protocol: operation names and request/response dispatch.
//!
//! This module owns the transport-level ops (HELLO, PING, CHPWD, PROMPT_CONTEXT);
//! history and suggestion ops are bridged to the history service in `history.rs`.

use crate::framing::{encode, Frame};
use crate::state::{DaemonState, PROTOCOL_VERSION};
use std::os::unix::ffi::OsStrExt;

/// Request operation names (client → daemon).
pub mod op {
    pub const HELLO: &str = "HELLO";
    pub const PING: &str = "PING";
    pub const PROMPT_CONTEXT: &str = "PROMPT_CONTEXT";
    pub const CHPWD: &str = "CHPWD";
    pub const STATUS: &str = "STATUS";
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
        caps.push_str(",suggest,search,detail,jump,completion");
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
        op::STATUS => {
            if !state.status_enabled() {
                return error(reqid, "STATUS disabled (set FLAZSH_STATUS=on)");
            }
            return handle_status(reqid, frame, session_id, state);
        }
        // Not implemented in step 0 — uniform error so the client fails open.
        other => {
            let msg = format!("op `{other}` not implemented in this build");
            encode(&mut out, reqid, resp::ERROR, &[msg.as_ref()]);
        }
    }
    out
}

/// STATUS (PROTOCOL.md): the session's per-pane state — directory, cached git
/// state, and the last prompt's exit status and background jobs. A pure cache
/// read: it never schedules a git job, so a status bar polling it adds no work.
///
/// Request: the F0–F3 prefix, then optional F4 `cwd` (bytes; empty or absent
/// means the session's cwd) and optional F5 `shell_pid` (the pane's shell, so
/// its jobs and exit status are reported; absent means this connection). Reply STATUS_RESULT echoes F0–F3, then:
/// F4 cwd, F5 branch, F6 staged, F7 unstaged, F8 untracked, F9 ahead, F10
/// behind, F11 stashes, F12 stale (1 = no snapshot or stale), F13 project_root,
/// F14 project_kind, F15 jobs, F16 exit_status (empty when none).
pub fn handle_status(reqid: u64, frame: &Frame, session_id: u64, state: &DaemonState) -> Vec<u8> {
    // F5 pid targets another session's shell (the status bar's own connection
    // has no jobs or exit); an unknown pid reports the connection's cwd only.
    let target = frame
        .field_str(5)
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|pid| *pid > 0);
    let status = match target.and_then(|pid| state.session_status_for_pid(pid)) {
        Some(status) => status,
        None => match state.session_status(session_id) {
            Some(mut status) => {
                if target.is_some() {
                    status.prompt_jobs = 0;
                    status.prompt_exit = None;
                }
                status
            }
            None => return error(reqid, "unknown session"),
        },
    };
    // Validation: a client cwd is validated, not silently replaced. NUL, non-UTF-8 and
    // over-long values are typed errors, matching VISIT's directory bounds; an
    // empty or absent field still means the session's own cwd.
    let cwd = match frame.fields.get(4) {
        Some(field) if !field.is_empty() => {
            if field.contains(&0) {
                return error(reqid, "STATUS cwd contains NUL");
            }
            if field.len() > 4096 {
                return error(reqid, "STATUS cwd too long");
            }
            match std::str::from_utf8(field) {
                Ok(text) => text.to_owned(),
                Err(_) => return error(reqid, "STATUS cwd must be UTF-8"),
            }
        }
        _ => status.cwd.clone(),
    };
    if !cwd.starts_with('/') {
        return error(reqid, "STATUS cwd must be absolute");
    }
    let snapshot = state.prompt.snapshot(std::path::Path::new(&cwd));
    let git = snapshot.as_ref().and_then(|snapshot| snapshot.git.as_ref());
    let (branch, staged, unstaged, untracked, ahead, behind, stashes, stale) = match git {
        Some(git) => (
            git.branch.as_str(),
            git.staged,
            git.unstaged,
            git.untracked,
            git.ahead,
            git.behind,
            git.stashes,
            git.stale as u8,
        ),
        None => ("", 0, 0, 0, 0, 0, 0, 1),
    };
    let project = snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.project.as_ref());
    let root = project
        .map(|project| project.root.as_os_str().as_bytes().to_vec())
        .unwrap_or_default();
    let kind = project
        .and_then(|project| project.kind.as_deref())
        .unwrap_or("")
        .as_bytes()
        .to_vec();
    let jobs = status.prompt_jobs.to_string().into_bytes();
    let exit = status
        .prompt_exit
        .map(|exit| exit.to_string().into_bytes())
        .unwrap_or_default();
    let fields: Vec<Vec<u8>> = vec![
        cwd.into_bytes(),
        branch.as_bytes().to_vec(),
        staged.to_string().into_bytes(),
        unstaged.to_string().into_bytes(),
        untracked.to_string().into_bytes(),
        ahead.to_string().into_bytes(),
        behind.to_string().into_bytes(),
        stashes.to_string().into_bytes(),
        stale.to_string().into_bytes(),
        root,
        kind,
        jobs,
        exit,
    ];
    let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    let mut out = Vec::new();
    reply(&mut out, frame, "STATUS_RESULT", &refs);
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
    fn status_is_flag_gated_reads_session_state_and_schedules_no_git_work() {
        let state = DaemonState::new(45);
        state.prompt.start().unwrap();
        let session = state.register_session(17, "/project".into(), "".into(), "stable".into());
        // Off by default: STATUS is refused without claiming the lane.
        let request = frame("STATUS", &["stable", "0", "0", "0"]);
        let response = decode(&dispatch(request.reqid, &request, session, &state));
        assert_eq!(response.op, "ERROR");
        assert!(response.field_str(0).unwrap().contains("disabled"));

        state.enable_status();
        let queued_before = state.prompt.work_stats().queued;
        // On: a cold directory (no cached snapshot) reports no git and stale,
        // and the session's jobs/exit until a PROMPT_CONTEXT has landed.
        let request = frame("STATUS", &["stable", "0", "0", "0", "/project"]);
        let response = decode(&dispatch(request.reqid, &request, session, &state));
        assert_eq!(response.op, "STATUS_RESULT");
        assert_eq!(response.field_str(4), Some("/project"));
        assert_eq!(response.field_str(5), Some(""), "no branch when cold");
        assert_eq!(response.field_str(12), Some("1"), "stale when cold");
        assert_eq!(response.field_str(15), Some("0"), "no jobs recorded yet");
        assert_eq!(response.field_str(16), Some(""), "no exit recorded yet");
        // The measurement: a status-bar poll schedules no git job.
        assert_eq!(
            state.prompt.work_stats().queued,
            queued_before,
            "STATUS must not schedule a git job"
        );

        // A relative cwd is refused.
        let bad = frame("STATUS", &["stable", "0", "0", "0", "relative"]);
        assert_eq!(
            decode(&dispatch(bad.reqid, &bad, session, &state)).op,
            "ERROR"
        );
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
