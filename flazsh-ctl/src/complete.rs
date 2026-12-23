//! Explicit completion request (Tab-time, never the prompt or keystroke path).
use crate::{prefix, Client};
use std::io::Write;

/// Prints each candidate followed by NUL, best first. Returns false when there are none.
/// `recent` asks for Up/Down history (newest first, empty prefix allowed, up to 32).
pub async fn run(words: &[String], recent: bool) -> anyhow::Result<bool> {
    let line = words.join(" ");
    anyhow::ensure!(
        (recent || !line.is_empty()) && line.len() <= 512,
        "prefix is empty or longer than 512 bytes"
    );
    let (op, limit, most) = if recent {
        ("RECENT", &b"32"[..], 32)
    } else {
        ("COMPLETION", &b"8"[..], 16)
    };
    let mut client = Client::connect().await?;
    let capable = client
        .welcome
        .as_ref()
        .and_then(|frame| frame.field_str(5))
        .is_some_and(|caps| caps.split(',').any(|cap| cap == "completion"));
    anyhow::ensure!(capable, "completion provider unavailable");
    let mut fields = prefix();
    fields.push(line.into_bytes());
    fields.push(limit.to_vec());
    let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    let reply = client.roundtrip(op, &refs).await?;
    anyhow::ensure!(
        reply.op == "COMPLETION_RESULT" && reply.fields.len() >= 5,
        "invalid completion response"
    );
    let count: usize = reply
        .field_str(4)
        .and_then(|n| n.parse().ok())
        .unwrap_or(usize::MAX);
    anyhow::ensure!(
        count == reply.fields.len() - 5 && count <= most,
        "invalid completion count"
    );
    let mut stdout = std::io::stdout().lock();
    for candidate in &reply.fields[5..] {
        anyhow::ensure!(!candidate.contains(&0), "invalid completion candidate");
        stdout.write_all(candidate)?;
        stdout.write_all(&[0])?;
    }
    stdout.flush()?;
    Ok(count > 0)
}
