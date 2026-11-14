use flazsh_prompt::background::{collect, sample_system, workers, GitJob};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static ID: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "flazsh-prompt-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn repository(&self) -> git2::Repository {
        let mut options = git2::RepositoryInitOptions::new();
        options.initial_head("main");
        git2::Repository::init_opts(&self.0, &options).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn native_git_matches_staged_unstaged_and_untracked_states() {
    let fixture = Fixture::new();
    let repository = fixture.repository();
    std::fs::write(fixture.0.join("tracked"), "initial").unwrap();
    let mut index = repository.index().unwrap();
    index.add_path(std::path::Path::new("tracked")).unwrap();
    index.write().unwrap();
    let tree = repository.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("fixture", "fixture@example.invalid").unwrap();
    repository
        .commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
        .unwrap();
    std::fs::write(fixture.0.join("tracked"), "changed").unwrap();
    std::fs::write(fixture.0.join("untracked"), "new").unwrap();
    let snapshot = collect(&fixture.0).unwrap();
    let git = snapshot.git.unwrap();
    assert_eq!(git.branch, "main");
    assert_eq!((git.staged, git.unstaged, git.untracked), (0, 1, 1));
    index.add_path(std::path::Path::new("tracked")).unwrap();
    index.write().unwrap();
    let git = collect(&fixture.0).unwrap().git.unwrap();
    assert_eq!((git.staged, git.unstaged), (1, 0));
}
#[test]
fn nonrepository_is_a_valid_negative_snapshot() {
    let fixture = Fixture::new();
    let snapshot = collect(&fixture.0).unwrap();
    assert!(snapshot.git.is_none() && snapshot.worktree.is_none());
    assert!(snapshot.directory.writable);
}
#[test]
fn background_reply_preserves_generation_and_request_directory() {
    let fixture = Fixture::new();
    let (sender, mut results) = workers().unwrap();
    sender
        .request(GitJob {
            directory: fixture.0.clone(),
            generation: 17,
            cancellation: Default::default(),
        })
        .unwrap();
    let reply = results.blocking_recv().unwrap();
    assert_eq!(reply.generation, 17);
    assert_eq!(reply.directory, fixture.0);
    assert!(reply.result.is_ok());
}
#[test]
fn system_snapshot_uses_native_sampling() {
    let snapshot = sample_system();
    assert!(!snapshot.hostname.is_empty());
    assert!(snapshot.load_1m.is_finite());
}

#[test]
fn project_markers_choose_nearest_explicit_project_and_keep_mixed_types() {
    let fixture = Fixture::new();
    std::fs::write(fixture.0.join("Cargo.toml"), "").unwrap();
    let nested = fixture.0.join("web");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join("package.json"), "{}").unwrap();
    std::fs::write(nested.join("pyproject.toml"), "").unwrap();
    let deep = nested.join("src");
    std::fs::create_dir(&deep).unwrap();
    let project = collect(&deep).unwrap().project.unwrap();
    assert_eq!(project.root, nested);
    assert_eq!(project.kind.as_deref(), Some("node+python"));
    assert_eq!(
        collect(&fixture.0)
            .unwrap()
            .project
            .unwrap()
            .kind
            .as_deref(),
        Some("rust")
    );
}

#[test]
fn project_identity_preserves_logical_symlink_and_stops_at_nested_git_boundary() {
    let fixture = Fixture::new();
    std::fs::write(fixture.0.join("Cargo.toml"), "").unwrap();
    let nested = fixture.0.join("nested");
    std::fs::create_dir(&nested).unwrap();
    git2::Repository::init(&nested).unwrap();
    let nested_project = collect(&nested).unwrap().project.unwrap();
    assert_eq!(nested_project.root, nested);
    assert_eq!(nested_project.kind, None);
    let logical = fixture.0.join("logical");
    std::os::unix::fs::symlink(&nested, &logical).unwrap();
    std::fs::write(nested.join("go.mod"), "").unwrap();
    let project = collect(&logical).unwrap().project.unwrap();
    assert_eq!(project.root, logical);
    assert_eq!(project.kind.as_deref(), Some("go"));
}
