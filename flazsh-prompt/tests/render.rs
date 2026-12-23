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

/// What the person reads: no zsh escapes.
fn plain(prompt: &str) -> String {
    let mut out = String::new();
    let mut chars = prompt.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '%' && chars.peek() == Some(&'{') {
            chars.next();
            while let Some(inner) = chars.next() {
                if inner == '%' && chars.peek() == Some(&'}') {
                    chars.next();
                    break;
                }
            }
        } else if character == '%' && chars.peek() == Some(&'%') {
            chars.next();
            out.push('%');
        } else {
            out.push(character);
        }
    }
    out
}

fn owner(width: u16) -> (String, String) {
    owner_after(width, 0)
}

fn owner_after(width: u16, exit_code: i32) -> (String, String) {
    let home = std::env::var("HOME").unwrap();
    let git = GitInfo {
        branch: "core/store-errors".into(),
        ..Default::default()
    };
    let mut request = request(
        &format!("{home}/dev/Parcel/.worktrees/core-store-errors"),
        width,
    );
    request.exit_code = exit_code;
    let (left, right) = render::render(
        &request,
        "build-host-1",
        1.25,
        LoadLevel::Normal,
        Some(&git),
        false,
        DirectoryFacts::default(),
    );
    (plain(&left), right)
}

const APPLE: char = '\u{F179}';

#[test]
fn a_prompt_that_fits_is_byte_for_byte_what_it_was() {
    let git = GitInfo {
        branch: "dev/next".into(),
        unstaged: 2,
        ..Default::default()
    };
    let (left, right) = draw(&request("/project", 200), Some(&git));
    assert_eq!(
        left,
        "%{%F{7}%}░▒▓%{%K{7}%}%{%F{3}%} dev %{%K{2}%}%{%F{7}%}\u{e0b0}%{%K{2}%}%{%F{0}%} 0.50 %{%K{7}%}%{%F{2}%}\u{e0b0}%{%K{7}%}%{%F{232}%} \u{f179} %{%K{4}%}%{%F{7}%}\u{e0b0}%{%K{4}%}%{%F{254}%} /project %{%K{3}%}%{%F{4}%}\u{e0b0}%{%K{3}%}%{%F{7}%} \u{f126} dev/next !2 ✔ %{%f%k%}%{%F{3}%}\u{e0b0}%{%f%k%} "
    );
    assert_eq!(
        right,
        "%{%F{0}%}\u{e0b2}%{%K{0}%}%{%F{2}%} ✔ %{%K{0}%}%{%F{7}%}\u{e0b2}%{%K{7}%}%{%F{0}%} %D{%I:%M:%S %p} %{%F{7}%}%{%f%k%}▓▒░"
    );
}

#[test]
fn the_owners_long_worktree_path_shrinks_instead_of_collapsing() {
    let (left, right) = owner(94);
    for kept in [
        "build-host-1",
        "1.25",
        &APPLE.to_string(),
        "~/d/P/.w/core-store-errors",
        "core/store-errors",
    ] {
        assert!(left.contains(kept), "{kept} in {left}");
    }
    assert!(right.is_empty(), "no right prompt once the left shrank");
    assert!(!left.contains("~/dev/Parcel"));
}

#[test]
fn a_shrunk_prompt_still_shows_a_failure() {
    let (left, right) = owner_after(100, 127);
    assert!(left.contains("~/d/P/.w/core-store-errors"), "{left}");
    assert!(
        right.contains("\u{2718} 127") && !right.contains("%D{"),
        "{right}"
    );
    let (_, right) = owner_after(94, 127);
    assert!(right.is_empty(), "no room at 94: zsh would hide it anyway");
}

/// Which step drew this left prompt.
fn step(left: &str) -> usize {
    let host = left.contains("build-host-1");
    let load = left.contains("1.25");
    let short = left.contains("~/d/P/.w/core-store-errors");
    let branch = left.contains("core/store-errors");
    let cut = left.contains("core/store-erro…");
    match () {
        _ if left.contains("~/dev/Parcel/.worktrees/core-store-errors") && host && load => 1,
        _ if short && host && load => 2,
        _ if short && host && !load => 3,
        _ if short && !host && branch => 4,
        _ if short && cut => 5,
        _ if cut && left.contains(APPLE) && left.contains(" core-store-errors ") => 6,
        _ => 7,
    }
}

#[test]
fn each_step_is_reached_just_under_the_need_of_the_one_before() {
    let mut seen = Vec::new();
    let mut previous = 1;
    for width in (20..=120).rev() {
        let (left, right) = owner(width);
        let now = step(&left);
        assert!(
            now >= previous,
            "width {width}: step {now} after {previous}"
        );
        assert_eq!(right.is_empty(), now > 1, "width {width}");
        if now == 7 {
            // Compact keeps the directory and never the segments.
            assert!(
                !left.contains(APPLE) && !left.contains("build-host-1"),
                "{left}"
            );
        }
        if seen.last() != Some(&now) {
            seen.push(now);
        }
        previous = now;
    }
    assert_eq!(seen, [1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn widths_sixty_forty_and_twenty_keep_the_most_that_fits() {
    let (at_60, _) = owner(60);
    assert!(at_60.contains(APPLE) && at_60.contains(" core-store-errors ") && at_60.contains('…'));
    let (at_40, _) = owner(40);
    assert!(!at_40.contains(APPLE));
    assert!(at_40.contains("core-store-errors"));
    let (at_20, _) = owner(20);
    assert!(at_20.contains("tore-errors"));
    assert!(unicode_width::UnicodeWidthStr::width(at_20.as_str()) < 20);
}

#[test]
fn short_paths_work_at_every_step() {
    let home = std::env::var("HOME").unwrap();
    for path in [
        "/",
        "/tmp",
        "/tmp/x",
        &home,
        &format!("{home}/x"),
        &format!("{home}/.config/nvim"),
    ] {
        for width in [200, 100, 70, 50, 40, 30, 20, 16] {
            let (left, _) = draw(&request(path, width), None);
            let text = plain(&left);
            assert!(!text.is_empty(), "{path} at {width}");
            assert!(
                width < 16
                    || unicode_width::UnicodeWidthStr::width(text.as_str()) < usize::from(width),
                "{path} at {width}: {text}"
            );
        }
    }
    let (left, _) = draw(&request(&format!("{home}/.config/nvim"), 50), None);
    assert!(plain(&left).contains("~/.config/nvim"));
}
