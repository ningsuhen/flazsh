use flazsh_highlight::{encode, spans, Span, Style, MAX_BYTES, MAX_SPANS};
use std::time::Instant;

fn lex(line: &str) -> Vec<(String, Style)> {
    let chars: Vec<char> = line.chars().collect();
    spans(line.as_bytes())
        .into_iter()
        .map(|Span { start, end, style }| (chars[start..end].iter().collect(), style))
        .collect()
}

fn disjoint(found: &[Span], length: usize) {
    let mut last = 0;
    for span in found {
        assert!(
            span.start >= last && span.end > span.start && span.end <= length,
            "{found:?}"
        );
        last = span.end;
    }
}

#[test]
fn commands_options_strings_and_operators() {
    assert_eq!(
        lex("git commit -m 'fix it' && echo \"$HOME/x\" | wc -l"),
        [
            ("git".into(), Style::Command),
            ("-m".into(), Style::Option),
            ("'fix it'".into(), Style::String),
            ("&&".into(), Style::Operator),
            ("echo".into(), Style::Command),
            ("\"".into(), Style::String),
            ("$HOME".into(), Style::Variable),
            ("/x\"".into(), Style::String),
            ("|".into(), Style::Operator),
            ("wc".into(), Style::Command),
            ("-l".into(), Style::Option),
        ]
    );
}

#[test]
fn command_position_follows_assignments_and_precommands() {
    assert_eq!(
        lex("FOO=1 sudo -u me make; ls"),
        [
            ("FOO=".into(), Style::Variable),
            ("sudo".into(), Style::Command),
            ("-u".into(), Style::Option),
            ("me".into(), Style::Command),
            (";".into(), Style::Operator),
            ("ls".into(), Style::Command),
        ]
    );
}

#[test]
fn redirections_and_comments() {
    assert_eq!(
        lex("cat <in 2>&1 >>out # note"),
        [
            ("cat".into(), Style::Command),
            ("<".into(), Style::Redirect),
            ("2>&".into(), Style::Redirect),
            (">>".into(), Style::Redirect),
            ("# note".into(), Style::Comment),
        ]
    );
}

#[test]
fn unterminated_quotes_are_errors() {
    let error = |line: &str| {
        lex(line)
            .into_iter()
            .find(|(_, style)| *style == Style::Error)
    };
    assert_eq!(error("echo 'open"), Some(("'open".into(), Style::Error)));
    assert_eq!(
        error("echo \"open $x"),
        Some(("\"open ".into(), Style::Error))
    );
    assert!(error("echo $(open").is_some());
    assert!(error("echo `open").is_some());
    assert!(error("echo 'closed' \"closed\" $(closed)").is_none());
}

#[test]
fn offsets_count_characters_not_bytes() {
    let line = "echo 'héllo wörld 日本語' | wc";
    let found = spans(line.as_bytes());
    disjoint(&found, line.chars().count());
    assert_eq!(lex(line)[1], ("'héllo wörld 日本語'".into(), Style::String));
    // Emoji and combining marks are single characters to zsh's CURSOR too.
    let wire = String::from_utf8(encode("echo 👩‍👩‍👧 'é'".as_bytes())).unwrap();
    assert!(wire.starts_with("0 4 command\n"), "{wire}");
}

#[test]
fn hostile_input_is_bounded_and_never_panics() {
    let hostile = [
        "\u{0}echo\u{0}'\u{0}",
        &"(".repeat(10_000),
        &"$(".repeat(5_000),
        &"${".repeat(5_000),
        &"\"$(\"".repeat(1_000),
        &"'".repeat(3_000),
        &"\\".repeat(4_000),
        &"a ".repeat(2_000),
        &"|&;<>".repeat(700),
        "\u{202e}rm -rf \u{200b}/",
    ];
    for line in hostile {
        let found = spans(line.as_bytes());
        assert!(found.len() <= MAX_SPANS);
        disjoint(&found, line.chars().count());
    }
    assert!(spans(&vec![b'a'; MAX_BYTES + 1]).is_empty(), "over the cap");
    assert!(spans(b"echo \xff\xfe bad").is_empty(), "invalid UTF-8");
    assert!(spans(b"").is_empty());
    // Nesting past the depth cap gives up rather than recursing.
    assert!(spans("$(".repeat(200).as_bytes()).is_empty());
}

#[test]
fn every_prefix_of_a_long_line_highlights_within_budget() {
    let line = "FOO=1 git log --oneline -n 20 | rg 'fix: (héllo)' && echo \"$HOME/$(date +%s)\" > out 2>&1 # done";
    let ends: Vec<usize> = line
        .char_indices()
        .map(|(i, _)| i)
        .chain([line.len()])
        .collect();
    let mut costs = Vec::new();
    for _ in 0..50 {
        for &end in &ends {
            let started = Instant::now();
            let found = spans(&line.as_bytes()[..end]);
            costs.push(started.elapsed().as_nanos());
            disjoint(&found, line[..end].chars().count());
        }
    }
    costs.sort_unstable();
    let p50 = costs[costs.len() / 2];
    let p99 = costs[costs.len() * 99 / 100];
    // The budget is a tenth of a keystroke's frame; debug builds get a wider ceiling.
    let (p50_max, p99_max) = if cfg!(debug_assertions) {
        (500_000, 5_000_000)
    } else {
        (50_000, 250_000)
    };
    assert!(
        p50 <= p50_max && p99 <= p99_max,
        "p50 {p50} ns, p99 {p99} ns"
    );
}
