//! `flazsh-ctl status-line` — a tmux status-bar line from the daemon's STATUS op.
//!
//! One socket round trip, no forked helpers: the daemon already caches each
//! worktree's git state for the prompt, so the status bar reads it instead of
//! forking `git status` per pane per refresh.

use crate::{prefix, Client};
use flazsh::framing::Frame;

/// Query the daemon for `dir`'s per-pane state and print a compact status line.
pub async fn run(dir: &str, pid: Option<&str>) -> anyhow::Result<()> {
    let mut client = Client::connect().await?;
    let mut fields = prefix();
    fields.push(dir.as_bytes().to_vec()); // F4 cwd
    if let Some(pid) = pid {
        fields.push(pid.as_bytes().to_vec()); // F5 shell pid
    }
    let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    let response = client.roundtrip("STATUS", &refs).await?;
    anyhow::ensure!(
        response.op == "STATUS_RESULT",
        "unexpected STATUS response: {}",
        response.op
    );
    println!("{}", render(&response));
    Ok(())
}

/// Render a STATUS_RESULT frame as a compact status-bar line.
///
/// Layout: `<dir> <branch> +<staged> ~<unstaged> ?<untracked> ↑<ahead>↓<behind>
/// [*] J:<jobs>`. Empty segments are omitted; `*` marks a stale snapshot.
pub(crate) fn render(frame: &Frame) -> String {
    let dir = basename(frame.field_str(4).unwrap_or(""));
    let branch = frame.field_str(5).unwrap_or("");
    let staged = count(frame, 6);
    let unstaged = count(frame, 7);
    let untracked = count(frame, 8);
    let ahead = count(frame, 9);
    let behind = count(frame, 10);
    let stale = frame.field_str(12) == Some("1");
    let jobs: u64 = frame.field_str(15).unwrap_or("0").parse().unwrap_or(0);

    let mut line = dir.to_string();
    if !branch.is_empty() {
        line.push(' ');
        line.push_str(branch);
        if staged > 0 {
            line.push_str(&format!(" +{staged}"));
        }
        if unstaged > 0 {
            line.push_str(&format!(" ~{unstaged}"));
        }
        if untracked > 0 {
            line.push_str(&format!(" ?{untracked}"));
        }
        if ahead > 0 || behind > 0 {
            line.push_str(&format!(" ↑{ahead}↓{behind}"));
        }
        if stale {
            line.push_str(" *");
        }
    }
    if jobs > 0 {
        line.push_str(&format!(" J:{jobs}"));
    }
    line
}

fn count(frame: &Frame, index: usize) -> u32 {
    frame.field_str(index).unwrap_or("0").parse().unwrap_or(0)
}

fn basename(path: &str) -> &str {
    path.rsplit('/')
        .find(|name| !name.is_empty())
        .unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(fields: &[&str]) -> Frame {
        Frame {
            reqid: 1,
            op: "STATUS_RESULT".into(),
            fields: fields
                .iter()
                .map(|value| value.as_bytes().to_vec())
                .collect(),
        }
    }

    #[test]
    fn renders_git_dirty_ahead_behind_and_jobs() {
        // F0-F3 prefix, then F4 cwd … F16 exit.
        let frame = frame(&[
            "t",
            "0",
            "0",
            "0",
            "/data/user/proj",
            "main",
            "1",
            "2",
            "3",
            "4",
            "5",
            "0",
            "0",
            "/data/user/proj",
            "rust",
            "2",
            "0",
        ]);
        assert_eq!(render(&frame), "proj main +1 ~2 ?3 ↑4↓5 J:2");
    }

    #[test]
    fn omits_empty_segments_and_marks_stale() {
        let frame = frame(&[
            "t", "0", "0", "0", "/tmp", "main", "0", "0", "0", "0", "0", "0", "1", "", "", "0", "",
        ]);
        assert_eq!(render(&frame), "tmp main *");
    }

    #[test]
    fn a_non_repo_directory_is_just_its_name() {
        let frame = frame(&[
            "t", "0", "0", "0", "/var/log", "", "0", "0", "0", "0", "0", "0", "1", "", "", "0", "",
        ]);
        assert_eq!(render(&frame), "log");
    }

    #[test]
    fn trailing_slash_does_not_yield_an_empty_name() {
        let frame = frame(&[
            "t",
            "0",
            "0",
            "0",
            "/data/user/",
            "",
            "0",
            "0",
            "0",
            "0",
            "0",
            "0",
            "1",
            "",
            "",
            "0",
            "",
        ]);
        assert_eq!(render(&frame), "user");
    }
}
