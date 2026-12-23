//! PROTOCOL.md must name every operation the daemon speaks. Operations are the upper-case string
//! literals in the daemon's non-test source (dispatch arms, `encode` calls, reply names); a new
//! one without a PROTOCOL.md entry fails here. Environment variable names are not operations.

use std::collections::BTreeSet;
use std::path::Path;

const SOURCES: [&str; 6] = [
    "protocol",
    "transport",
    "history",
    "hints",
    "prompt",
    "environment",
];

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Upper-case string literals of 3+ chars (`"HELLO_ACK"`), outside comments and `#[cfg(test)]`.
fn operations(source: &str) -> BTreeSet<String> {
    let code = source.split("#[cfg(test)]").next().unwrap();
    let mut found = BTreeSet::new();
    for line in code.lines() {
        let line = line.split("//").next().unwrap();
        for literal in line.split('"').skip(1).step_by(2) {
            let operation = literal.len() >= 3
                && literal.as_bytes()[0].is_ascii_uppercase()
                && literal
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');
            let variable = ["FLAZSH_", "LISTEN_"]
                .iter()
                .any(|prefix| literal.starts_with(prefix));
            if operation && !variable {
                found.insert(literal.to_string());
            }
        }
    }
    found
}

fn mentions(doc: &str, word: &str) -> bool {
    doc.match_indices(word).any(|(at, _)| {
        let before = at.checked_sub(1).map(|i| doc.as_bytes()[i]);
        let after = doc.as_bytes().get(at + word.len()).copied();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

fn missing(doc: &str, operations: &BTreeSet<String>) -> Vec<String> {
    operations
        .iter()
        .filter(|operation| !mentions(doc, operation))
        .cloned()
        .collect()
}

#[test]
fn protocol_md_names_every_operation_in_the_daemon() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let doc = std::fs::read_to_string(root.join("../PROTOCOL.md")).unwrap();
    let mut all = BTreeSet::new();
    for name in SOURCES {
        let source = std::fs::read_to_string(root.join(format!("src/{name}.rs"))).unwrap();
        all.extend(operations(&source));
    }
    // Guard the scan itself: it must keep seeing the protocol, or it passes by finding nothing.
    for known in ["HELLO", "HELLO_ACK", "EDIT_RESULT", "ENV_DIFF", "DURABLE"] {
        assert!(all.contains(known), "scan no longer finds {known}");
    }
    assert!(all.len() > 40, "scan found only {}", all.len());
    let absent = missing(&doc, &all);
    assert!(absent.is_empty(), "PROTOCOL.md lacks: {absent:?}");
}

#[test]
fn a_new_operation_without_an_entry_is_caught() {
    let code = "match op { \"NEW_THING\" => 1, \"PING\" => 2 }\n#[cfg(test)]\n\"TEST_ONLY\"";
    let found = operations(code);
    assert_eq!(found, BTreeSet::from(["NEW_THING".into(), "PING".into()]));
    assert_eq!(missing("### PING\nPING_EXTRA", &found), ["NEW_THING"]);
}
