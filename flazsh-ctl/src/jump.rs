//! Explicit directory commands may wait; editor and prompt paths never call this.
use crate::{prefix, Client};
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

pub async fn run(terms: &[String]) -> anyhow::Result<bool> {
    // Ordered terms match across intervening directory bytes, including separators.
    let query: String = terms
        .iter()
        .flat_map(|term| term.split_whitespace())
        .collect();
    anyhow::ensure!(query.len() <= 4096, "query too long");
    let mut client = Client::connect().await?;
    let capable = client
        .welcome
        .as_ref()
        .and_then(|frame| frame.field_str(5))
        .is_some_and(|caps| caps.split(',').any(|cap| cap == "jump"));
    anyhow::ensure!(capable, "directory provider unavailable");
    let mut fields = prefix();
    fields.push(query.into_bytes());
    fields.push(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_secs()
            .to_string()
            .into_bytes(),
    );
    let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    let reply = client.roundtrip("JUMP", &refs).await?;
    anyhow::ensure!(
        reply.op == "JUMP_RESULT" && reply.fields.len() == 5,
        "invalid jump response"
    );
    let directory = &reply.fields[4];
    if directory.is_empty() {
        return Ok(false);
    }
    anyhow::ensure!(
        directory[0] == b'/' && directory.len() <= 4096 && !directory.contains(&0),
        "invalid destination"
    );
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(directory)?;
    stdout.write_all(&[0])?;
    stdout.flush()?;
    Ok(true)
}
