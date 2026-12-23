//! Ctrl-Space on an empty line fills in the resume command an agent printed when it exited.
//! The fixtures are the exit text of five agents as a pane shows it (80 columns): several print
//! with bare line feeds, so a line starts where the last one ended and wraps mid-word.

use std::path::PathBuf;
use std::process::Command;

const WIDTH: usize = 80;
const PROMPT: &str = "~/work/demo % ";
const ID: &str = "0b7e2c1a-5d4f-4e3a-9c8b-7a6f5e4d3c2b";

/// Rows as the terminal shows them: each printed line starts at `column`, wraps at WIDTH.
fn staircase(lines: &[&str]) -> Vec<String> {
    let mut rows = Vec::new();
    let mut column = 0;
    for line in lines {
        let mut text = format!("{}{}", " ".repeat(column), line);
        while text.chars().count() > WIDTH {
            let head: String = text.chars().take(WIDTH).collect();
            text = text.chars().skip(WIDTH).collect();
            rows.push(head);
        }
        column = text.chars().count() % WIDTH;
        rows.push(text);
    }
    rows
}

fn screen(command: &str, exit_text: Vec<String>) -> String {
    let mut rows = vec!["earlier output".to_string()];
    rows.extend(staircase(&[&format!("{PROMPT}{command}")]));
    rows.extend(exit_text);
    rows.push(PROMPT.trim_end().to_string());
    rows.join("\n")
}

fn find(command: &str, rows: &str) -> Option<String> {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("flazsh-module/resume.zsh");
    let mut child = Command::new("zsh")
        .args([
            "-f",
            "-c",
            "add-zsh-hook() { }; source $RESUME || exit 3; _flazsh_resume_find \"$1\" 80",
            "zsh",
            command,
        ])
        .env("RESUME", script)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(rows.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.code() != Some(3), "resume.zsh did not load");
    out.status.success().then(|| {
        String::from_utf8(out.stdout)
            .unwrap()
            .trim_end()
            .to_string()
    })
}

#[test]
fn claude_through_a_wrapper_resumes_with_the_wrapper() {
    let rows = screen(
        "neoclaude --model haiku",
        staircase(&[
            "Resume this session with:",
            &format!("claude --resume {ID}"),
        ]),
    );
    assert_eq!(
        find("neoclaude --model haiku", &rows).as_deref(),
        Some(format!("neoclaude --model haiku --resume {ID}").as_str())
    );
}

#[test]
fn codex_line_split_by_the_wrap_is_joined() {
    let rows = screen(
        "codex",
        staircase(&[
            "Disconnected from this task. Any running work continues.",
            "To reconnect, run:",
            &format!("codex resume {ID}"),
        ]),
    );
    assert_eq!(
        find("codex", &rows).as_deref(),
        Some(format!("codex resume {ID}").as_str())
    );
}

#[test]
fn agy_id_wrapped_mid_way_is_joined() {
    let rows = screen(
        "agy",
        staircase(&[
            "Resume with -c (or command below):",
            &format!("agy --conversation={ID}"),
        ]),
    );
    assert_eq!(
        find("agy", &rows).as_deref(),
        Some(format!("agy --conversation={ID}").as_str())
    );
}

#[test]
fn pi_label_on_the_same_line() {
    let rows = screen(
        "pi",
        vec![format!("To resume this session: pi --session {ID}")],
    );
    assert_eq!(
        find("pi", &rows).as_deref(),
        Some(format!("pi --session {ID}").as_str())
    );
}

#[test]
fn a_restored_resume_offers_the_new_session_not_the_one_it_was_started_with() {
    let command = "openclaude --model m1 --resume 11111111-2222-3333-4444-555555555555; printf '\\033]133;D;%s\\007' \"$?\"";
    let rows = screen(
        command,
        vec![format!("Resume with: openclaude --model m1 --resume {ID}")],
    );
    assert_eq!(
        find(command, &rows).as_deref(),
        Some(format!("openclaude --model m1 --resume {ID}").as_str())
    );
}

#[test]
fn an_exit_line_that_quotes_the_whole_command_is_not_its_echo() {
    let rows = screen(
        "openclaude --model m1",
        vec![format!("Resume with: openclaude --model m1 --resume {ID}")],
    );
    assert_eq!(
        find("openclaude --model m1", &rows).as_deref(),
        Some(format!("openclaude --model m1 --resume {ID}").as_str())
    );
}

#[test]
fn an_earlier_sessions_line_is_never_offered_for_a_run_that_printed_none() {
    let mut rows = staircase(&[
        "Resume this session with:",
        &format!("claude --resume {ID}"),
    ]);
    rows.extend(staircase(&[&format!("{PROMPT}claude")]));
    rows.push("Error: something went wrong".to_string());
    assert_eq!(find("claude", &rows.join("\n")), None);
}

#[test]
fn another_programs_resume_line_is_not_offered() {
    let rows = screen("make test", vec![format!("codex resume {ID}")]);
    assert_eq!(find("make test", &rows), None);
}

#[test]
fn environment_words_before_the_program_are_skipped() {
    let rows = screen(
        "FOO=1 codex",
        vec![format!("To continue this session, run codex resume {ID}")],
    );
    // The id is on the label's line; the program word must lead what follows the label.
    assert_eq!(find("FOO=1 codex", &rows), None);
    let rows = screen(
        "FOO=1 codex",
        staircase(&[
            "To continue this session, run:",
            &format!("codex resume {ID}"),
        ]),
    );
    assert_eq!(
        find("FOO=1 codex", &rows).as_deref(),
        Some(format!("FOO=1 codex resume {ID}").as_str())
    );
}

#[test]
fn any_program_of_a_compound_line_counts() {
    let rows = screen(
        "clear; neoclaude --model haiku",
        staircase(&[
            "Resume this session with:",
            &format!("claude --resume {ID}"),
        ]),
    );
    assert_eq!(
        find("clear; neoclaude --model haiku", &rows).as_deref(),
        Some(format!("neoclaude --model haiku --resume {ID}").as_str())
    );
}

#[test]
fn the_offer_keeps_how_the_agent_was_started() {
    // A builder started with its model, name and settings, then resumed: claude prints only
    // `claude --resume ID`, which would bring it back on the defaults.
    let command = format!(
        "cd ~/work/demo && neoclaude --model haiku --effort medium --name swe-1 \
         --settings '{{\"permissions\":{{\"defaultMode\":\"auto\"}}}}' \
         '--disallowedTools=Agent(x)' --tools=Agent,Bash --resume {ID}"
    );
    let new = "9f8e7d6c-5b4a-4321-8fed-cba987654321";
    let rows = screen(
        &command,
        staircase(&[
            "Resume this session with:",
            &format!("claude --resume {new}"),
        ]),
    );
    assert_eq!(
        find(&command, &rows).as_deref(),
        Some(
            format!(
                "neoclaude --model haiku --effort medium --name swe-1 \
                 --settings '{{\"permissions\":{{\"defaultMode\":\"auto\"}}}}' \
                 '--disallowedTools=Agent(x)' --tools=Agent,Bash --resume {new}"
            )
            .as_str()
        )
    );
}

#[test]
fn the_first_prompt_and_redirections_are_not_offered_again() {
    let command = "codex -m m2 \"fix the flaky test\" 2>/dev/null";
    let rows = screen(
        command,
        staircase(&[
            "To continue this session, run:",
            &format!("codex resume {ID}"),
        ]),
    );
    assert_eq!(
        find(command, &rows).as_deref(),
        Some(format!("codex -m m2 resume {ID}").as_str())
    );
    // A quoted value of a flag stays: it is not a prompt.
    let command = "pi --system-prompt 'be brief please'";
    let rows = screen(
        command,
        vec![format!("To resume this session: pi --session {ID}")],
    );
    assert_eq!(
        find(command, &rows).as_deref(),
        Some(format!("pi --system-prompt 'be brief please' --session {ID}").as_str())
    );
}
