use flazsh_prompt::{
    render,
    types::{GitInfo, LoadLevel, Request},
    DirectoryFacts,
};
fn request(path: &str, width: u16) -> Request {
    Request {
        pwd: path.into(),
        term_width: width,
        ..Default::default()
    }
}
fn draw(request: &Request, git: Option<&GitInfo>) -> (String, String) {
    render::render(
        request,
        "dev",
        0.5,
        LoadLevel::Normal,
        git,
        false,
        DirectoryFacts::default(),
    )
}

#[test]
fn preserves_existing_segments_and_status_colors() {
    let request = request("/project", 200);
    let (left, right) = draw(&request, None);
    assert!(left.contains("dev") && left.contains("0.50") && left.contains("/project"));
    assert!(right.contains("%F{2}") && right.contains("%D{%I:%M:%S %p}"));
    let mut failed = request;
    failed.exit_code = 17;
    assert!(draw(&failed, None).1.contains("17"));
}
#[test]
fn git_freshness_changes_only_one_cell_without_changing_colors() {
    for unstaged in [0, 3] {
        let mut git = GitInfo {
            branch: "dev/next".into(),
            stashes: 34,
            unstaged,
            ..Default::default()
        };
        let fresh = draw(&request("/project", 200), Some(&git)).0;
        git.stale = true;
        let stale = draw(&request("/project", 200), Some(&git)).0;
        assert!(fresh.contains(" ✔"));
        assert!(stale.contains(" ⚠"));
        assert_eq!(stale.replace('⚠', "✔"), fresh);
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(stale.as_str()),
            unicode_width::UnicodeWidthStr::width(fresh.as_str())
        );
    }
}
#[test]
fn hostile_path_and_branch_text_cannot_add_prompt_expansions_or_terminal_controls() {
    let git = GitInfo {
        branch: "feature%F{red}\u{1b}[2J".into(),
        ..Default::default()
    };
    let (left, _) = draw(&request("/project%F{red}\nnext", 200), Some(&git));
    assert!(left.contains("%%F{red}"));
    assert!(!left.contains('\u{1b}') && !left.contains('\n'));
}
#[test]
fn multibyte_branch_truncation_never_slices_inside_utf8() {
    let git = GitInfo {
        branch: "修复分支🦀".repeat(20),
        ..Default::default()
    };
    let (left, _) = draw(&request("/project", 300), Some(&git));
    assert!(left.contains("..."));
    assert!(!left.contains('\u{fffd}'));
}
#[test]
fn narrow_terminals_keep_a_small_editable_prompt_and_surface_failure() {
    let mut request = request(&format!("/{}", "目录".repeat(80)), 40);
    request.exit_code = 3;
    let (left, right) = draw(&request, None);
    assert!(right.is_empty());
    assert!(left.contains('3'));
    assert!(left.len() < 200);
    request.term_width = 8;
    assert!(draw(&request, None).0.contains('>'));
}
#[test]
fn cached_directory_facts_drive_venv_and_lock_indicators_without_probing_disk() {
    let request = request("/a/path/that/does/not/exist", 200);
    let (left, _) = render::render(
        &request,
        "dev",
        0.5,
        LoadLevel::Normal,
        None,
        false,
        DirectoryFacts {
            has_venv: true,
            writable: false,
        },
    );
    assert!(left.contains("venv") && left.contains('\u{f023}'));
}
#[test]
fn zero_width_text_and_bidirectional_overrides_are_bounded_and_sanitized() {
    let path = format!("/project\u{202e}{}", "\u{301}".repeat(8000));
    let (left, _) = draw(&request(&path, 200), None);
    assert!(left.len() < 2000);
    assert!(!left.contains('\u{202e}'));
}
