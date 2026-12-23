//! The shadow log: one JSON object per line, written by hand (no serde in the
//! workspace). Bytes that are not UTF-8 are written lossily.

use std::io::{self, Write};

/// One fix offered for a failed command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The replacement command bytes.
    pub fix: Vec<u8>,
    /// The source label of the fix.
    pub label: &'static str,
}

/// What the session did after a hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The command the session ran next.
    pub next: Vec<u8>,
    /// It was a candidate, run unedited.
    pub applied: bool,
    /// Exit status of that next command.
    pub exit_status: i32,
}

/// One shadow-log entry: a failure and the hints computed for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Unix epoch milliseconds.
    pub time: i64,
    /// Session the failure ran in.
    pub session: u64,
    /// Exit status of the failed command.
    pub exit_status: i32,
    /// The failed command bytes.
    pub command: Vec<u8>,
    /// Fixes computed for it.
    pub candidates: Vec<Candidate>,
    /// Whether the hint was displayed (false in shadow mode).
    pub shown: bool,
    /// What happened next, once known.
    pub outcome: Option<Outcome>,
}

fn push_string(out: &mut String, bytes: &[u8]) {
    out.push('"');
    for ch in String::from_utf8_lossy(bytes).chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
}

fn render(line: &Line) -> String {
    let mut out = format!(
        "{{\"time\":{},\"session\":{},\"exit_status\":{},\"command\":",
        line.time, line.session, line.exit_status
    );
    push_string(&mut out, &line.command);
    out.push_str(",\"candidates\":[");
    for (at, candidate) in line.candidates.iter().enumerate() {
        if at > 0 {
            out.push(',');
        }
        out.push_str("{\"fix\":");
        push_string(&mut out, &candidate.fix);
        out.push_str(",\"label\":");
        push_string(&mut out, candidate.label.as_bytes());
        out.push('}');
    }
    out.push_str(&format!("],\"shown\":{}", line.shown));
    if let Some(outcome) = &line.outcome {
        out.push_str(",\"outcome\":{\"next\":");
        push_string(&mut out, &outcome.next);
        out.push_str(&format!(
            ",\"applied\":{},\"exit_status\":{}}}",
            outcome.applied, outcome.exit_status
        ));
    }
    out.push_str("}\n");
    out
}

/// Write one log line, rendered as JSON, to `w`.
pub fn write(w: &mut impl Write, line: &Line) -> io::Result<()> {
    w.write_all(render(line).as_bytes())
}

/// Erase every log line that mentions one of `commands` (a forgotten secret
/// survives in the shadow log verbatim). The file is rewritten in place, so a
/// daemon appending to it keeps its handle, and the old bytes are zeroed first
/// so they do not linger in freed blocks. Returns the lines dropped.
pub fn scrub(path: &std::path::Path, commands: &[Vec<u8>]) -> io::Result<usize> {
    use std::io::{Read, Seek, SeekFrom};
    let needles: Vec<String> = commands
        .iter()
        .filter(|command| !command.is_empty())
        .map(|command| {
            let mut quoted = String::new();
            push_string(&mut quoted, command);
            quoted[1..quoted.len() - 1].to_owned()
        })
        .collect();
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut old = Vec::new();
    file.read_to_end(&mut old)?;
    let (mut kept, mut dropped) = (Vec::with_capacity(old.len()), 0);
    for line in old.split_inclusive(|byte| *byte == b'\n') {
        let text = String::from_utf8_lossy(line);
        if needles.iter().any(|needle| text.contains(needle.as_str())) {
            dropped += 1;
        } else {
            kept.extend_from_slice(line);
        }
    }
    if dropped > 0 {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&vec![0; old.len()])?;
        file.sync_all()?;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&kept)?;
        file.sync_all()?;
    }
    Ok(dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(outcome: Option<Outcome>) -> Line {
        Line {
            time: 1_700_000_000_000,
            session: 42,
            exit_status: 127,
            command: b"gti status".to_vec(),
            candidates: vec![Candidate {
                fix: b"git status".to_vec(),
                label: "your history",
            }],
            shown: true,
            outcome,
        }
    }

    fn text(line: &Line) -> String {
        let mut out = Vec::new();
        write(&mut out, line).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_line_without_outcome() {
        assert_eq!(
            text(&line(None)),
            "{\"time\":1700000000000,\"session\":42,\"exit_status\":127,\"command\":\"gti status\",\"candidates\":[{\"fix\":\"git status\",\"label\":\"your history\"}],\"shown\":true}\n"
        );
    }

    #[test]
    fn a_line_with_outcome() {
        let outcome = Outcome {
            next: b"git status".to_vec(),
            applied: true,
            exit_status: 0,
        };
        assert!(text(&line(Some(outcome))).ends_with(
            ",\"shown\":true,\"outcome\":{\"next\":\"git status\",\"applied\":true,\"exit_status\":0}}\n"
        ));
    }

    #[test]
    fn quotes_backslashes_and_control_bytes_are_escaped() {
        let mut odd = line(None);
        odd.command = b"echo \"a\\b\"\n\x01\xff".to_vec();
        let out = text(&odd);
        assert!(
            out.contains(r#""command":"echo \"a\\b\"\u000a\u0001�""#),
            "{out}"
        );
        assert_eq!(out.matches('\n').count(), 1);
    }

    #[test]
    fn scrub_drops_only_the_lines_that_mention_a_command() {
        let dir = std::env::temp_dir().join(format!("fz-scrub-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hints.log");
        let mut secret = line(None);
        secret.command = b"curl -H \"token: s3cr3t\"".to_vec();
        let mut kept = text(&line(None));
        let mut body = text(&secret);
        body.push_str(&kept);
        std::fs::write(&path, &body).unwrap();
        assert_eq!(scrub(&path, &[secret.command.clone()]).unwrap(), 1);
        kept = std::fs::read_to_string(&path).unwrap();
        assert_eq!(kept, text(&line(None)));
        assert!(!kept.contains("s3cr3t"));
        assert_eq!(scrub(&dir.join("missing"), &[b"x".to_vec()]).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
