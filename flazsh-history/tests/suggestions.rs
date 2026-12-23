use flazsh_history::{
    search::Index,
    suggest::{Catalog, Evidence, Origin, Usage},
    Command,
};
use std::sync::Arc;

fn usage(id: i64, text: &str, count: u64) -> Usage {
    Usage {
        command_id: id,
        text: Arc::from(text.as_bytes()),
        occurrences: count,
        short_count: count as f64,
        long_count: count as f64,
        last_seen: 100,
        origin: Origin::Unknown,
        not_found: 0,
    }
}

#[test]
fn clear_beats_recent_generated_file_chain_without_removing_search_history() {
    let clear = usage(1, "clear", 100);
    let chain = usage(2, "clear; cat /tmp/generated-unique-file", 1);
    let catalog = Catalog::new(1, 100, vec![clear, chain]);
    let snapshot = catalog.prepare(7, &[]);
    let suggestion = snapshot.suggest(b"cl").unwrap();
    assert_eq!(suggestion.text.as_ref(), b"clear");
    assert_eq!(suggestion.context_generation, 7);
    let history = Index::new(
        1,
        vec![Command {
            id: 2,
            text: b"clear; cat /tmp/generated-unique-file".to_vec(),
            last_seen: 101,
        }],
    );
    assert_eq!(
        history
            .search(b"generated", Default::default(), 20)
            .commands
            .len(),
        1
    );
}

#[test]
fn sparse_directory_evidence_cannot_overpower_established_habit() {
    let catalog = Catalog::new(
        1,
        100,
        vec![usage(1, "clear", 100), usage(2, "cloudctl once", 1)],
    );
    let snapshot = catalog.prepare(
        2,
        &[Evidence {
            command_id: 2,
            directory: 1,
            samples: 1,
            ..Default::default()
        }],
    );
    assert_eq!(snapshot.suggest(b"cl").unwrap().text.as_ref(), b"clear");
}

#[test]
fn established_directory_and_transition_context_change_the_prediction() {
    let catalog = Catalog::new(
        1,
        100,
        vec![usage(1, "cargo check", 50), usage(2, "cargo test", 30)],
    );
    assert_eq!(
        catalog
            .prepare(1, &[])
            .suggest(b"cargo ")
            .unwrap()
            .text
            .as_ref(),
        b"cargo check"
    );
    let context = catalog.prepare(
        2,
        &[Evidence {
            command_id: 2,
            directory: 20,
            transition: 10,
            samples: 40,
            ..Default::default()
        }],
    );
    assert_eq!(
        context.suggest(b"cargo ").unwrap().text.as_ref(),
        b"cargo test"
    );
}

#[test]
fn repeatedly_used_pipelines_can_earn_suggestions() {
    let catalog = Catalog::new(1, 100, vec![usage(1, "cargo test && cargo clippy", 100)]);
    assert!(catalog.prepare(1, &[]).suggest(b"cargo t").is_some());
}

#[test]
fn weak_singleton_and_nonprefix_results_abstain() {
    let catalog = Catalog::new(1, 100, vec![usage(1, "cloudctl oneoff", 1)]);
    let snapshot = catalog.prepare(1, &[]);
    assert!(snapshot.suggest(b"cl").is_none());
    assert!(snapshot.suggest(b"clear").is_none());
    assert!(snapshot.suggest(b"").is_none());
}

#[test]
fn quoted_separator_is_not_a_compound_command() {
    let catalog = Catalog::new(1, 100, vec![usage(1, "printf ';'", 3)]);
    assert!(catalog.prepare(1, &[]).suggest(b"printf ").is_some());
}

#[test]
fn unsafe_display_bytes_and_multiline_records_remain_out_of_ghost_text() {
    let catalog = Catalog::new(
        1,
        100,
        vec![
            usage(1, "print first\nprint second", 100),
            usage(2, "print \u{1b}[31m", 100),
        ],
    );
    assert!(catalog.prepare(1, &[]).suggest(b"print").is_none());
}

#[test]
fn frozen_search_update_preserves_prior_generation_and_advances_new_one() {
    let old = Index::new(
        1,
        vec![Command {
            id: 1,
            text: b"git status".to_vec(),
            last_seen: 1,
        }],
    );
    let new = old.updated(
        2,
        &[Command {
            id: 2,
            text: b"git diff".to_vec(),
            last_seen: 2,
        }],
    );
    assert_eq!(old.suggest(b"git").unwrap().as_ref(), b"git status");
    assert_eq!(new.suggest(b"git").unwrap().as_ref(), b"git diff");
    assert_eq!(new.generation(), 2);
}
