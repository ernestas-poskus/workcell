//! Worktree preparation, base selection, and removal, against real temporary Git repositories.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use workcell::error::Error;
use workcell::types::{
    AbsolutePath, BranchName, BranchPrefix, Env, RemoteName, RepoRoot, Revision, WorktreeName,
    WorktreePath, WorktreeRoot,
};
use workcell::worktree::{PrepareOptions, RepoSpec, SiblingLink};

fn env() -> Env {
    std::env::vars().collect::<BTreeMap<_, _>>().into()
}

/// A checkout whose `main` is on a bare origin, with the worktree root already ignored.
fn repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("checkout");
    let remote = dir.path().join("remote.git");
    support::init(&root);
    support::configure_user(&root, "t", "t@example.invalid");
    support::commit(&root, ".gitignore", ".worktrees/\n");
    support::init_bare(&remote);
    support::add_remote(&root, "origin", &remote);
    support::push_branch(&root, "origin", "main");
    (dir, root, remote)
}

fn spec(root: &Path) -> RepoSpec {
    RepoSpec {
        root: RepoRoot::new(root).expect("repository root"),
        remote: RemoteName::new("origin").expect("remote"),
        base_branch: BranchName::new("main").expect("base branch"),
        worktree_root: WorktreeRoot::new(".worktrees").expect("worktree root"),
        branch_prefix: BranchPrefix::new("agent").expect("branch prefix"),
        require_clean_root: true,
        env: env(),
        links: Vec::new(),
    }
}

fn clone_of(remote: &Path, into: &Path) {
    support::clone(remote, into);
    support::configure_user(into, "t", "t@example.invalid");
}

#[tokio::test]
async fn a_worktree_is_cut_from_the_base_removed_cleanly_and_its_git_dirs_are_recorded() {
    let (_dir, root, _remote) = repo();
    let spec = spec(&root);
    let (branch, path) = spec.names("demo-93 run-1").expect("names");
    let tree = spec.prepare("demo-93 run-1").await.expect("prepare");

    assert_eq!(tree.branch, branch);
    assert_eq!(tree.path, path);
    assert_eq!(tree.branch.as_str(), "agent/demo-93-run-1/head");
    assert!(tree.path.as_path().is_dir());
    assert_eq!(
        tree.base_sha,
        spec.remote_base().await.expect("remote base")
    );
    assert_eq!(
        tree.base_sha,
        spec.current_base().await.expect("current base")
    );
    assert!(
        tree.git_dir.as_path().is_dir(),
        "{}",
        tree.git_dir.as_path().display()
    );
    assert!(
        tree.git_dir
            .as_path()
            .ends_with(Path::new(".git/worktrees/demo-93-run-1")),
        "{}",
        tree.git_dir.as_path().display()
    );
    let dot_git = std::fs::read_to_string(tree.path.as_path().join(".git")).expect(".git file");
    let recorded = dot_git
        .trim()
        .strip_prefix("gitdir: ")
        .expect("a linked worktree's `.git` file names its git dir");
    assert_eq!(
        std::fs::canonicalize(recorded).expect("recorded git dir"),
        std::fs::canonicalize(tree.git_dir.as_path()).expect("git dir")
    );
    assert_eq!(
        std::fs::canonicalize(tree.git_common_dir.as_path()).expect("common dir"),
        std::fs::canonicalize(root.join(".git")).expect("root git dir")
    );
    assert!(
        tree.git_common_dir
            .as_path()
            .join("refs")
            .join("heads")
            .join("agent")
            .join("demo-93-run-1")
            .is_dir(),
        "both ref directories must exist after prepare"
    );
    assert!(
        tree.git_common_dir
            .as_path()
            .join("logs")
            .join("refs")
            .join("heads")
            .join("agent")
            .join("demo-93-run-1")
            .is_dir(),
        "both reflog directories must exist after prepare"
    );

    support::commit(tree.path.as_path(), "feature.txt", "feature\n");
    spec.remove(&tree).await.expect("remove");
    assert!(!tree.path.as_path().exists());
    assert!(!support::show_ref_exists(
        &root,
        &format!("refs/heads/{}", tree.branch)
    ));
}

#[tokio::test]
async fn a_dirty_integration_checkout_is_refused() {
    let (_dir, root, _remote) = repo();
    let spec = spec(&root);
    std::fs::write(root.join("dirty.txt"), "dirty\n").expect("write");
    let error = spec.prepare("x").await.expect_err("dirty root");
    match error {
        Error::Path { detail } => assert!(detail.contains("dirty"), "{detail}"),
        other => panic!("unexpected error: {other:?}"),
    }
    let error = spec.ensure_clean().await.expect_err("dirty root");
    assert!(matches!(error, Error::Path { .. }), "{error}");
    std::fs::remove_file(root.join("dirty.txt")).expect("cleanup");
    spec.ensure_clean().await.expect("clean");
}

#[tokio::test]
async fn a_branch_or_path_collision_is_refused() {
    let (_dir, root, _remote) = repo();
    let spec = spec(&root);
    let tree = spec.prepare("same").await.expect("first");
    let error = spec.prepare("same").await.expect_err("collision");
    match error {
        Error::Path { detail } => assert!(detail.contains("already exists"), "{detail}"),
        other => panic!("unexpected error: {other:?}"),
    }
    spec.remove(&tree).await.expect("remove");
}

#[tokio::test]
async fn a_local_base_beyond_the_remote_is_the_starting_point() {
    let (_dir, root, _remote) = repo();
    let spec = spec(&root);
    support::commit(&root, "queued.txt", "queued\n");
    let local = support::rev_parse(&root, "HEAD");
    let remote = spec.remote_base().await.expect("remote base");
    assert_ne!(
        local.as_str(),
        remote.as_str(),
        "the fixture must have a local commit beyond origin"
    );

    let tree = spec.prepare("local-ahead").await.expect("prepare");
    assert_eq!(
        tree.base_sha.as_str(),
        local,
        "a worktree must start from the local integration point"
    );
    spec.remove(&tree).await.expect("remove");
}

#[tokio::test]
async fn a_remote_base_beyond_the_local_branch_is_fast_forwarded() {
    let (dir, root, remote) = repo();
    let spec = spec(&root);
    let other = dir.path().join("other");
    clone_of(&remote, &other);
    support::commit(&other, "remote.txt", "remote\n");
    support::push_branch(&other, "origin", "main");
    let advanced = support::rev_parse(&remote, "main");

    let tree = spec.prepare("remote-ahead").await.expect("prepare");
    assert_eq!(tree.base_sha.as_str(), advanced);
    assert_eq!(support::rev_parse(&root, "HEAD"), advanced);
    assert_eq!(support::status_porcelain(&root), "");
    spec.remove(&tree).await.expect("remove");
}

#[tokio::test]
async fn a_diverged_base_is_refused() {
    let (dir, root, remote) = repo();
    let spec = spec(&root);
    let other = dir.path().join("other");
    clone_of(&remote, &other);
    support::commit(&other, "remote.txt", "remote\n");
    support::push_branch(&other, "origin", "main");
    support::commit(&root, "local.txt", "local\n");

    let error = spec.prepare("diverged").await.expect_err("diverged");
    match error {
        Error::Git { detail, .. } => assert!(detail.contains("diverged"), "{detail}"),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn prune_drops_metadata_for_a_worktree_directory_that_disappeared() {
    let (_dir, root, _remote) = repo();
    let spec = spec(&root);
    let tree = spec.prepare("vanished").await.expect("prepare");
    std::fs::remove_dir_all(tree.path.as_path()).expect("remove directory");
    assert!(support::worktree_list_porcelain(&root).contains("vanished"));
    spec.prune().await.expect("prune");
    assert!(!support::worktree_list_porcelain(&root).contains("vanished"));
    assert!(support::show_ref_exists(
        &root,
        &format!("refs/heads/{}", tree.branch)
    ));
    spec.remove(&tree).await.expect("remove");
}

#[test]
fn names_produces_the_nested_branch_and_absolute_path() {
    let spec = spec(Path::new("/repo"));
    let (branch, path) = spec.names("demo-93 run-1").expect("names");
    assert_eq!(branch.as_str(), "agent/demo-93-run-1/head");
    assert_eq!(
        path.as_path(),
        PathBuf::from("/repo/.worktrees/demo-93-run-1")
    );
}

#[tokio::test]
async fn an_ancestor_ref_collision_is_refused_with_the_existing_collision_error() {
    let (_dir, root, _remote) = repo();
    let spec = spec(&root);
    // An existing ancestor ref at <prefix>/<label>
    support::create_branch(&root, "agent/demo-93", "main");
    let error = spec
        .prepare("demo-93")
        .await
        .expect_err("ancestor collision");
    match error {
        Error::Path { detail } => {
            assert!(
                detail.contains("worktree collision: branch `agent/demo-93` already exists"),
                "{detail}"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn a_base_branch_inside_the_run_ref_directory_is_refused() {
    let (_dir, root, _remote) = repo();
    let mut spec = spec(&root);
    // Base branch at or under run ref directory `agent/demo-93`
    spec.base_branch = BranchName::new("agent/demo-93").expect("base branch");
    let error = spec
        .prepare("demo-93")
        .await
        .expect_err("base branch inside run ref dir");
    match error {
        Error::Config { detail } => {
            assert!(
                detail.contains("at or under the run ref directory"),
                "{detail}"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn discover_creates_the_directories_for_a_pre_upgrade_branch() {
    let (_dir, root, _remote) = repo();
    support::create_branch(&root, "agent/legacy", "main");
    let legacy_path = root.join(".worktrees").join("legacy");
    support::worktree_add(&root, "agent/legacy", &legacy_path);
    let git = workcell::git::Git::new(RepoRoot::new(&legacy_path).expect("repository root"));
    let common_dir = root.join(".git");
    let ref_dir = common_dir.join("refs").join("heads").join("agent");
    let reflog_dir = common_dir
        .join("logs")
        .join("refs")
        .join("heads")
        .join("agent");
    let _ = std::fs::remove_dir_all(&reflog_dir);
    let worktree = workcell::worktree::Worktree::discover(&git)
        .await
        .expect("discover");
    assert_eq!(worktree.branch.as_str(), "agent/legacy");
    assert!(ref_dir.is_dir(), "ref dir: {}", ref_dir.display());
    assert!(reflog_dir.is_dir(), "reflog dir: {}", reflog_dir.display());
}

#[tokio::test]
async fn branches_with_prefix_filters_and_sorts() {
    let (_dir, root, _remote) = repo();
    support::create_branch(&root, "prefix/beta", "main");
    support::create_branch(&root, "prefix/alpha", "main");
    support::create_branch(&root, "other/gamma", "main");

    let git = workcell::git::Git::new(RepoRoot::new(&root).expect("repository root"));
    let matched = git
        .branches_with_prefix(&BranchPrefix::new("prefix/").expect("prefix"))
        .await
        .expect("prefix");
    let matched: Vec<&str> = matched.iter().map(BranchName::as_str).collect();
    assert_eq!(matched, vec!["prefix/alpha", "prefix/beta"]);
}

#[tokio::test]
async fn worktree_add_existing_checks_out_branch_and_validates_path_and_branch() {
    let (_dir, root, _remote) = repo();
    support::create_branch(&root, "prefix/beta", "main");
    support::commit(&root, "main-advance.txt", "advance\n");
    let tip = support::rev_parse(&root, "prefix/beta");

    let git = workcell::git::Git::new(RepoRoot::new(&root).expect("repository root"));
    let existing_path = root.join(".worktrees").join("existing");
    let existing_branch = BranchName::new("prefix/beta").expect("branch");
    let existing_worktree = WorktreePath::new(&existing_path).expect("worktree path");
    git.worktree_add_existing(&existing_branch, &existing_worktree)
        .await
        .expect("worktree_add_existing");

    let worktree_git =
        workcell::git::Git::new(RepoRoot::new(&existing_path).expect("repository root"));
    assert_eq!(
        worktree_git
            .head()
            .await
            .map(workcell::types::CommitId::into_string),
        Some(tip.clone())
    );
    assert_eq!(
        worktree_git
            .branch_name()
            .await
            .expect("branch")
            .map(workcell::types::BranchName::into_string),
        Some("prefix/beta".to_owned())
    );

    // Existing path fails
    let error = git
        .worktree_add_existing(&existing_branch, &existing_worktree)
        .await
        .expect_err("existing path");
    match error {
        Error::Path { detail } => {
            assert!(detail.contains("already exists"), "{detail}");
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // Missing branch fails
    let missing_path = root.join(".worktrees").join("missing");
    let error = git
        .worktree_add_existing(
            &BranchName::new("missing-branch").expect("branch"),
            &WorktreePath::new(&missing_path).expect("worktree path"),
        )
        .await
        .expect_err("missing branch");
    match error {
        Error::Path { detail } => {
            assert!(detail.contains("not a local branch"), "{detail}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!missing_path.exists());
}

/// A checkout on `main` with no remote at all, the worktree root ignored.
fn local_repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("checkout");
    support::init(&root);
    support::configure_user(&root, "t", "t@example.invalid");
    support::commit(&root, ".gitignore", ".worktrees/\n");
    (dir, root)
}

fn local_spec(root: &Path) -> RepoSpec {
    RepoSpec {
        require_clean_root: false,
        ..spec(root)
    }
}

fn revision(value: &str) -> Revision {
    Revision::new(value).expect("revision")
}

fn sibling(name: &str, target: &Path) -> SiblingLink {
    SiblingLink {
        name: WorktreeName::new(name).expect("link name"),
        target: AbsolutePath::new(target).expect("link target"),
    }
}

#[tokio::test]
async fn a_local_prepare_starts_from_the_requested_base_without_a_remote() {
    let (_dir, root) = local_repo();
    support::create_branch(&root, "lead", "main");
    support::checkout(&root, "lead");
    let lead_tip = support::commit(&root, "lead.txt", "lead\n").to_string();
    support::checkout(&root, "main");
    let options = PrepareOptions::local().with_base(revision("lead"));

    let tree = local_spec(&root)
        .prepare_with("worker", &options)
        .await
        .expect("prepare from the lead branch without a remote");

    assert_eq!(
        tree.base_sha.as_str(),
        lead_tip,
        "the worktree starts from the requested base, not main"
    );
    assert_eq!(tree.branch.as_str(), "agent/worker/head");
}

#[tokio::test]
async fn a_caller_named_branch_is_used_as_is() {
    let (_dir, root) = local_repo();
    let options = PrepareOptions::local().with_branch(BranchName::new("feature").expect("branch"));

    let tree = local_spec(&root)
        .prepare_with("feature", &options)
        .await
        .expect("prepare on a caller-named branch");

    assert_eq!(tree.branch.as_str(), "feature");
    assert_eq!(
        support::rev_parse(tree.path.as_path(), "HEAD"),
        support::rev_parse(&root, "main")
    );
}

#[tokio::test]
async fn a_remote_base_ahead_leaves_the_checkout_alone_unless_asked_to_advance() {
    let (dir, root, remote) = repo();
    let other = dir.path().join("other");
    clone_of(&remote, &other);
    support::commit(&other, "remote.txt", "remote\n");
    support::push_branch(&other, "origin", "main");
    let before = support::rev_parse(&root, "HEAD");
    let options = PrepareOptions::default().with_advance_root(false);

    let tree = spec(&root)
        .prepare_with("no-advance", &options)
        .await
        .expect("prepare");

    assert_eq!(tree.base_sha.as_str(), support::rev_parse(&remote, "main"));
    assert_eq!(
        support::rev_parse(&root, "HEAD"),
        before,
        "the integration checkout must not move without advance_root"
    );
}

#[tokio::test]
async fn a_dirty_checkout_is_never_fast_forwarded() {
    let (dir, root, remote) = repo();
    let other = dir.path().join("other");
    clone_of(&remote, &other);
    support::commit(&other, ".gitignore", ".worktrees/\nremote\n");
    support::push_branch(&other, "origin", "main");
    std::fs::write(root.join(".gitignore"), "local edit\n").expect("edit");

    local_spec(&root)
        .prepare("dirty-root")
        .await
        .expect("prepare");

    assert_eq!(
        std::fs::read_to_string(root.join(".gitignore")).expect("read"),
        "local edit\n",
        "a hard reset would have discarded the uncommitted edit"
    );
}

#[tokio::test]
async fn sibling_links_are_created_once_next_to_the_worktrees() {
    let (dir, root) = local_repo();
    let target = dir.path().join("dep");
    std::fs::create_dir(&target).expect("dep");
    let mut spec = local_spec(&root);
    spec.links = vec![sibling("dep", &target)];

    let first = spec
        .prepare_with("one", &PrepareOptions::local())
        .await
        .expect("first");
    let second = spec
        .prepare_with("two", &PrepareOptions::local())
        .await
        .expect("second");

    assert_eq!(
        std::fs::read_link(root.join(".worktrees/dep")).expect("link"),
        target
    );
    assert!(
        first.path.as_path().join("../dep").is_dir(),
        "../dep resolves from a worktree"
    );
    assert!(
        second.path.as_path().join("../dep").is_dir(),
        "an existing link is kept"
    );
}

#[tokio::test]
async fn a_sibling_link_path_holding_something_else_is_refused() {
    let (dir, root) = local_repo();
    std::fs::create_dir_all(root.join(".worktrees/dep")).expect("occupied");
    let mut spec = local_spec(&root);
    spec.links = vec![sibling("dep", dir.path())];

    let error = spec
        .prepare_with("one", &PrepareOptions::local())
        .await
        .expect_err("occupied link path");

    assert!(matches!(error, Error::Path { .. }), "{error}");
}

#[tokio::test]
async fn a_label_that_names_a_sibling_link_is_refused() {
    let (dir, root) = local_repo();
    let mut spec = local_spec(&root);
    spec.links = vec![sibling("dep", dir.path())];

    let error = spec
        .prepare_with("dep", &PrepareOptions::local())
        .await
        .expect_err("label collides with a link");

    assert!(matches!(error, Error::Path { .. }), "{error}");
}

#[tokio::test]
async fn worktrees_with_the_same_directory_name_under_different_roots_coexist() {
    let (dir, root) = local_repo();
    let mut first = local_spec(&root);
    first.worktree_root = WorktreeRoot::new(dir.path().join("a")).expect("root a");
    let mut second = local_spec(&root);
    second.worktree_root = WorktreeRoot::new(dir.path().join("b")).expect("root b");
    let options =
        |name: &str| PrepareOptions::local().with_branch(BranchName::new(name).expect("branch"));

    let one = first
        .prepare_with("same", &options("one"))
        .await
        .expect("first");
    let two = second
        .prepare_with("same", &options("two"))
        .await
        .expect("second");

    assert_ne!(
        one.git_dir, two.git_dir,
        "each worktree has its own admin directory"
    );
}

#[tokio::test]
async fn a_local_branch_named_like_the_remote_base_cannot_shadow_it() {
    let (_dir, root, _remote) = repo();
    let spec = spec(&root);
    let real_remote = support::rev_parse(&root, "refs/remotes/origin/main");
    // A local branch spelled `origin/main`, one commit ahead of the base: a fast-forward Git's
    // DWIM lookup of `origin/main` would prefer over `refs/remotes/origin/main`.
    support::checkout_new(&root, "origin/main");
    let planted = support::commit(&root, "planted.txt", "planted\n").to_string();
    support::checkout(&root, "main");
    assert_ne!(planted, real_remote);

    assert_eq!(
        spec.remote_base().await.expect("remote base").as_str(),
        real_remote
    );
    let tree = spec.prepare("shadow").await.expect("prepare");
    assert_eq!(tree.base_sha.as_str(), real_remote);
    assert_eq!(support::rev_parse(&root, "HEAD"), real_remote);
    assert!(!root.join("planted.txt").exists());
    assert!(!tree.path.as_path().join("planted.txt").exists());
}

fn worktree_dir(tree: &workcell::worktree::Worktree) -> PathBuf {
    tree.path.as_path().to_path_buf()
}

#[tokio::test]
async fn remove_checked_reports_what_it_removed_and_a_second_call_reports_nothing() {
    let (_dir, root, _remote) = repo();
    let spec = spec(&root);
    let tree = spec
        .prepare_with("done", &PrepareOptions::local())
        .await
        .expect("prepare");

    let first = spec.remove_checked(&tree).await.expect("first removal");
    let second = spec.remove_checked(&tree).await.expect("second removal");

    assert_eq!(
        (first.worktree_removed, first.branch_deleted),
        (true, true),
        "the first removal must report both the worktree and the branch: {first:?}"
    );
    assert_eq!(
        (second.worktree_removed, second.branch_deleted),
        (false, false),
        "removing again must report nothing left to remove: {second:?}"
    );
}

#[tokio::test]
async fn remove_checked_refuses_a_directory_that_is_not_a_worktree_of_the_repository() {
    let (dir, root, _remote) = repo();
    let spec = spec(&root);
    let tree = spec
        .prepare_with("stray", &PrepareOptions::local())
        .await
        .expect("prepare");
    let stranger = dir.path().join("stranger");
    std::fs::create_dir_all(stranger.join("sub")).expect("stranger dir");
    std::fs::write(stranger.join("keep.txt"), "mine").expect("stranger file");
    let impostor = workcell::worktree::Worktree {
        path: WorktreePath::new(&stranger).expect("worktree path"),
        ..tree
    };

    let result = spec.remove_checked(&impostor).await;

    assert!(
        matches!(result, Err(Error::Path { .. })),
        "a directory Git does not list must be refused, got {result:?}"
    );
    assert!(
        stranger.join("keep.txt").exists(),
        "the refused directory must be left untouched"
    );
}

#[tokio::test]
async fn the_default_branch_is_main_when_there_is_no_remote_head() {
    let (_dir, root, _remote) = repo();

    let branch = spec(&root).detect_base_branch().await.expect("default");

    assert_eq!(branch.as_str(), "main", "main is the first fallback");
}

#[tokio::test]
async fn the_default_branch_is_master_when_only_master_exists() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("checkout");
    support::init(&root);
    support::configure_user(&root, "t", "t@example.invalid");
    support::commit(&root, "a.txt", "a");
    support::rename_branch(&root, "main", "master");

    let branch = spec(&root).detect_base_branch().await.expect("default");

    assert_eq!(branch.as_str(), "master", "master is the second fallback");
}

#[tokio::test]
async fn the_default_branch_follows_the_remote_head_when_it_is_set() {
    let (_dir, root, _remote) = repo();
    support::create_branch(&root, "trunk", "main");
    support::push_branch(&root, "origin", "trunk");
    support::symbolic_ref_set(
        &root,
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/trunk",
    );

    let branch = spec(&root).detect_base_branch().await.expect("default");

    assert_eq!(branch.as_str(), "trunk", "origin/HEAD wins over main");
}

#[tokio::test]
async fn landing_rebases_the_branch_and_fast_forwards_the_base_linearly() {
    let (_dir, root, _remote) = repo();
    let spec = spec(&root);
    let tree = spec
        .prepare_with("feature", &PrepareOptions::local())
        .await
        .expect("prepare");
    support::commit_file(&worktree_dir(&tree), "feature.txt", "f", "add feature");
    support::commit_file(&root, "other.txt", "o", "add other");

    let landing = spec.land(&tree).await.expect("land");

    let workcell::worktree::Landing::Landed { head } = landing else {
        panic!("a disjoint change must land, got {landing:?}");
    };
    assert_eq!(
        head.as_str(),
        support::rev_parse(&root, "HEAD"),
        "the integration checkout must point at the rebased head"
    );
    assert_eq!(
        support::parent_count(&root, "HEAD"),
        1,
        "landing must be linear, with no merge commit"
    );
    assert!(
        root.join("feature.txt").exists() && root.join("other.txt").exists(),
        "the base must hold both the feature and the commit that moved it"
    );
}

#[tokio::test]
async fn a_conflicting_branch_is_aborted_and_leaves_the_base_and_branch_untouched() {
    let (_dir, root, _remote) = repo();
    support::commit_file(&root, "shared.txt", "base\n", "add shared");
    let spec = spec(&root);
    let tree = spec
        .prepare_with("clash", &PrepareOptions::local())
        .await
        .expect("prepare");
    support::commit_file(
        &worktree_dir(&tree),
        "shared.txt",
        "branch\n",
        "branch edit",
    );
    support::commit_file(&root, "shared.txt", "main\n", "main edit");
    let base_before = support::rev_parse(&root, "HEAD");
    let branch_before = support::rev_parse(&worktree_dir(&tree), "HEAD");

    let landing = spec.land(&tree).await.expect("land");

    let workcell::worktree::Landing::Conflict { paths } = landing else {
        panic!("an overlapping edit must conflict, got {landing:?}");
    };
    assert_eq!(
        paths.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["shared.txt"],
        "the conflict must name the clashing file"
    );
    assert_eq!(
        support::rev_parse(&root, "HEAD"),
        base_before,
        "a conflict must not move the base"
    );
    assert_eq!(
        support::rev_parse(&worktree_dir(&tree), "HEAD"),
        branch_before,
        "the aborted rebase must restore the branch head"
    );
}

#[tokio::test]
async fn land_refuses_when_integration_checkout_is_on_another_branch_or_dirty() {
    let (_dir, root, _remote) = repo();
    let spec = spec(&root);
    let tree = spec
        .prepare_with("feature", &PrepareOptions::local())
        .await
        .expect("prepare");
    support::commit_file(&worktree_dir(&tree), "feature.txt", "f", "add feature");

    // Wrong branch checked out in the integration root.
    support::checkout_new(&root, "other");
    let err = spec.land(&tree).await.expect_err("wrong branch");
    assert!(matches!(err, Error::Git { .. }), "{err}");
    assert!(!root.join("feature.txt").exists());
    support::checkout(&root, "main");

    // Tracked modification in the integration root must not be clobbered by hard reset.
    std::fs::write(root.join(".gitignore"), "local edit\n").expect("edit");
    let err = spec.land(&tree).await.expect_err("dirty root");
    assert!(matches!(err, Error::Path { .. }), "{err}");
    assert_eq!(
        std::fs::read_to_string(root.join(".gitignore")).expect("read"),
        "local edit\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_dangling_symlink_at_the_worktree_path_is_refused() {
    let (_dir, root) = local_repo();
    std::fs::create_dir_all(root.join(".worktrees")).expect("mkdir");
    std::os::unix::fs::symlink(
        root.join("does-not-exist"),
        root.join(".worktrees/dangling"),
    )
    .expect("symlink");

    let err = local_spec(&root)
        .prepare_with("dangling", &PrepareOptions::local())
        .await
        .expect_err("dangling symlink must be refused");
    assert!(matches!(err, Error::Path { .. }), "{err}");
}

#[tokio::test]
async fn a_higher_level_ancestor_branch_collision_is_refused() {
    let (_dir, root) = local_repo();
    support::create_branch(&root, "agent", "main");
    let err = local_spec(&root)
        .prepare_with("demo-93", &PrepareOptions::local())
        .await
        .expect_err("ancestor branch collision");
    assert!(
        matches!(err, Error::Path { ref detail } if detail.contains("branch `agent` already exists")),
        "{err}"
    );
}

#[tokio::test]
async fn concurrent_ensure_links_succeeds_without_race_failure() {
    let (dir, root) = local_repo();
    let target = dir.path().join("dep");
    std::fs::create_dir(&target).expect("dep");
    let mut spec = local_spec(&root);
    spec.links = vec![sibling("dep", &target)];

    let mut handles = Vec::new();
    for _ in 0..8 {
        let cloned = spec.clone();
        handles.push(tokio::spawn(async move { cloned.ensure_links().await }));
    }
    for handle in handles {
        handle
            .await
            .expect("join")
            .expect("concurrent ensure_links must succeed");
    }
    assert_eq!(
        std::fs::read_link(root.join(".worktrees/dep")).expect("link"),
        target
    );
}

#[tokio::test]
async fn land_refuses_dirty_or_wrong_branch_worktree() {
    let (_dir, root, _remote) = repo();
    let spec = spec(&root);
    let tree = spec
        .prepare_with("guard", &PrepareOptions::local())
        .await
        .expect("prepare");
    support::commit_file(&worktree_dir(&tree), "feature.txt", "v1\n", "v1");

    // Uncommitted tracked change inside the worktree must be refused and preserved.
    std::fs::write(worktree_dir(&tree).join("feature.txt"), "uncommitted\n").expect("write");
    let err = spec.land(&tree).await.expect_err("dirty worktree");
    assert!(matches!(err, Error::Path { .. }), "{err}");
    assert_eq!(
        std::fs::read_to_string(worktree_dir(&tree).join("feature.txt")).expect("read"),
        "uncommitted\n"
    );
    std::fs::write(worktree_dir(&tree).join("feature.txt"), "v1\n").expect("restore");

    // A worktree switched to a different branch must be refused.
    support::checkout_new(&worktree_dir(&tree), "unrelated");
    let err = spec.land(&tree).await.expect_err("wrong branch");
    assert!(matches!(err, Error::Git { .. }), "{err}");
}
