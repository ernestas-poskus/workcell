//! Discovery, per-path status, index, object, comparison and merge-commit primitives against real
//! temporary repositories.

mod support;

use std::path::{Path, PathBuf};

use workcell::git::{
    ChangeKind, CompareOptions, Git, MergeOutcome, NumStat, TreeEntryKind, blocking,
};
use workcell::types::{CommitId, ObjectId, RelativePath, RepoRoot, Revision};

fn git(path: &Path) -> Git {
    Git::new(RepoRoot::new(path).expect("repository root"))
}

fn revision(value: &str) -> Revision {
    Revision::new(value).expect("revision")
}

fn relative(value: &str) -> RelativePath {
    RelativePath::new(value).expect("relative path")
}

fn commit_id(oid: git2::Oid) -> CommitId {
    CommitId::new(oid.to_string()).expect("commit id")
}

fn repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("checkout");
    support::init(&root);
    support::configure_user(&root, "t", "t@example.invalid");
    support::commit(&root, "README.md", "base\n");
    (dir, std::fs::canonicalize(&root).expect("canonical root"))
}

fn write(root: &Path, name: &str, body: &str) {
    let path = root.join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    std::fs::write(path, body).expect("write file");
}

/// A repository with `main` and a `side` branch that both changed `README.md` differently.
fn diverged(conflicting: bool) -> (tempfile::TempDir, PathBuf, git2::Oid) {
    let (dir, root) = repo();
    support::checkout_new(&root, "side");
    let side_file = if conflicting { "README.md" } else { "side.txt" };
    let side = support::commit_file(&root, side_file, "side\n", "side change");
    support::checkout(&root, "main");
    support::commit_file(&root, "README.md", "main\n", "main change");
    (dir, root, side)
}

#[tokio::test]
async fn discover_finds_the_root_and_prefix_from_a_subdirectory() {
    let (_dir, root) = repo();
    std::fs::create_dir_all(root.join("a/b")).expect("subdirectory");

    let found = Git::discover(&root.join("a/b")).await.expect("discover");

    assert_eq!(found.root.as_path(), root, "root is the working tree top");
    assert_eq!(
        found.prefix,
        Some(relative("a/b")),
        "prefix is the subdirectory"
    );
    assert_eq!(
        found.main_root(),
        root,
        "main root of a main checkout is itself"
    );
}

#[test]
fn blocking_discover_from_a_linked_worktree_reports_the_main_root() {
    let (dir, root) = repo();
    support::create_branch(&root, "feature", "main");
    let linked = dir.path().join("linked");
    support::worktree_add(&root, "feature", &linked);

    let found = blocking::discover(&linked).expect("discover");

    assert_eq!(found.prefix, None, "the worktree top has no prefix");
    assert_eq!(
        found.main_root(),
        root,
        "the main root is the original checkout"
    );
}

#[test]
fn blocking_discover_refuses_a_directory_outside_any_repository() {
    let dir = tempfile::tempdir().expect("tempdir");

    let found = blocking::discover(dir.path());

    assert!(
        found.is_err(),
        "a plain directory is not a working tree: {found:?}"
    );
}

#[tokio::test]
async fn status_entries_report_untracked_and_unstaged_deletions_by_kind() {
    let (_dir, root) = repo();
    support::commit(&root, "gone.txt", "x\n");
    std::fs::remove_file(root.join("gone.txt")).expect("delete");
    write(&root, "new/deep.txt", "x\n");

    let entries = git(&root).status_entries().await.expect("status");

    assert_eq!(
        entries.len(),
        2,
        "one deletion and one untracked file: {entries:?}"
    );
    assert_eq!(entries[0].path, relative("gone.txt"));
    assert_eq!(entries[0].unstaged, Some(ChangeKind::Deleted));
    assert_eq!(entries[0].staged, None);
    assert_eq!(
        entries[1].path,
        relative("new/deep.txt"),
        "untracked dirs recurse"
    );
    assert!(entries[1].untracked, "the new file is untracked");
}

#[tokio::test]
async fn is_ignored_matches_a_directory_pattern() {
    let (_dir, root) = repo();
    write(&root, ".gitignore", "vendor/\n");
    std::fs::create_dir_all(root.join("vendor")).expect("vendor dir");

    let ignored = git(&root)
        .is_ignored(&relative("vendor"))
        .await
        .expect("check");
    let kept = git(&root)
        .is_ignored(&relative("src"))
        .await
        .expect("check");

    assert!(ignored, "a `dir/` pattern ignores the existing directory");
    assert!(!kept, "an unlisted path is not ignored");
}

#[test]
fn blocking_is_tracked_answers_for_files_and_directories() {
    let (_dir, root) = repo();
    support::commit(&root, "README.md", "base\n");
    write(&root, "local.toml", "x\n");
    let repo_root = RepoRoot::new(&root).expect("root");

    let readme = blocking::is_tracked(&repo_root, &relative("README.md")).expect("tracked");
    let local = blocking::is_tracked(&repo_root, &relative("local.toml")).expect("tracked");

    assert!(readme, "a committed file is tracked");
    assert!(!local, "an untracked file is not tracked");
}

#[test]
fn blocking_rev_parse_resolves_branches_and_rejects_missing_ones() {
    let (_dir, root) = repo();
    let head = support::commit(&root, "README.md", "base\n");
    let repo_root = RepoRoot::new(&root).expect("root");

    let resolved = blocking::rev_parse(&repo_root, &revision("HEAD")).expect("HEAD resolves");
    let missing = blocking::rev_parse(&repo_root, &revision("refs/heads/absent"));

    assert_eq!(
        resolved,
        commit_id(head),
        "HEAD resolves to the commit just made"
    );
    assert!(
        missing.is_err(),
        "a missing branch does not resolve: {missing:?}"
    );
}

#[tokio::test]
async fn stage_paths_stages_exactly_the_named_files_and_deletions() {
    let (_dir, root) = repo();
    support::commit(&root, "gone.txt", "x\n");
    std::fs::remove_file(root.join("gone.txt")).expect("delete");
    write(&root, "a.txt", "a\n");
    write(&root, "b.txt", "b\n");

    git(&root)
        .stage_paths(&[relative("a.txt"), relative("gone.txt")])
        .await
        .expect("stage");
    let entries = git(&root).status_entries().await.expect("status");

    assert_eq!(entries[0].path, relative("a.txt"));
    assert_eq!(
        entries[0].staged,
        Some(ChangeKind::Added),
        "a.txt is staged"
    );
    assert_eq!(entries[1].path, relative("b.txt"));
    assert!(
        entries[1].untracked,
        "b.txt was not named and stays untracked"
    );
    assert_eq!(entries[2].path, relative("gone.txt"));
    assert_eq!(
        entries[2].staged,
        Some(ChangeKind::Deleted),
        "the deletion is staged"
    );
}

#[tokio::test]
async fn checkout_index_paths_restores_a_deleted_tracked_directory_only() {
    let (_dir, root) = repo();
    write(&root, "keep/one.txt", "1\n");
    support::stage(&root, &["keep/one.txt"]);
    support::commit_staged(&root, "keep");
    std::fs::remove_dir_all(root.join("keep")).expect("delete dir");
    write(&root, "README.md", "edited\n");

    git(&root)
        .checkout_index_paths(&[relative("keep")])
        .await
        .expect("checkout");

    assert!(
        root.join("keep/one.txt").is_file(),
        "the directory is restored"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("README.md")).expect("read"),
        "edited\n",
        "a path outside the pathspec keeps its edit"
    );
}

#[tokio::test]
async fn index_entries_list_stage_zero_paths_with_modes() {
    let (_dir, root) = repo();

    let entries = git(&root).index_entries().await.expect("index");

    assert_eq!(entries.len(), 1, "only README.md is staged: {entries:?}");
    assert_eq!(entries[0].path, relative("README.md"));
    assert_eq!(entries[0].mode, 0o100644, "a regular file mode");
}

#[tokio::test]
async fn list_worktrees_reports_head_locked_and_prunable() {
    let (dir, root) = repo();
    support::create_branch(&root, "feature", "main");
    let linked = dir.path().join("linked");
    support::worktree_add(&root, "feature", &linked);
    git2::Repository::open(&root)
        .and_then(|repo| repo.find_worktree("linked"))
        .and_then(|worktree| worktree.lock(Some("busy")))
        .expect("lock worktree");
    let head = support::rev_parse(&root, "HEAD");

    let entries = git(&root).list_worktrees().await.expect("list");

    assert_eq!(entries.len(), 2, "main and linked: {entries:?}");
    assert_eq!(
        entries[0].head.as_ref().map(CommitId::as_str),
        Some(head.as_str())
    );
    assert!(!entries[0].locked, "the main working tree is never locked");
    assert!(entries[1].locked, "the linked worktree is locked");
    assert!(!entries[1].prunable, "the linked worktree still exists");
}

#[tokio::test]
async fn changed_files_without_renames_report_both_sides_of_a_rename() {
    let (_dir, root) = repo();
    let base = support::rev_parse(&root, "HEAD");
    std::fs::rename(root.join("README.md"), root.join("MOVED.md")).expect("rename");
    support::stage_all(&root);
    let repo = git2::Repository::open(&root).expect("open");
    let mut index = repo.index().expect("index");
    index.remove_path(Path::new("README.md")).expect("drop old");
    index.write().expect("write index");
    support::commit_staged(&root, "rename");

    let paths = git(&root)
        .changed_files_with(
            Some(&revision(&base)),
            &revision("HEAD"),
            CompareOptions::new().with_renames(false),
        )
        .await
        .expect("diff");

    assert_eq!(paths, vec![relative("MOVED.md"), relative("README.md")]);
}

#[tokio::test]
async fn changed_files_from_the_empty_tree_list_every_file() {
    let (_dir, root) = repo();

    let paths = git(&root)
        .changed_files_with(None, &revision("HEAD"), CompareOptions::new())
        .await
        .expect("diff");

    assert_eq!(
        paths,
        vec![relative("README.md")],
        "a root commit adds every file"
    );
}

#[tokio::test]
async fn numstat_sums_text_lines_and_counts_binary_files() {
    let (_dir, root) = repo();
    let base = support::rev_parse(&root, "HEAD");
    write(&root, "README.md", "one\ntwo\n");
    std::fs::write(root.join("blob.bin"), [0u8, 1, 2, 0]).expect("binary");
    support::stage_all(&root);
    support::commit_staged(&root, "change");

    let stat = git(&root)
        .numstat(
            Some(&revision(&base)),
            &revision("HEAD"),
            CompareOptions::new(),
        )
        .await
        .expect("numstat");

    assert_eq!(stat.files, 2, "both files count: {stat:?}");
    assert_eq!(
        (stat.added, stat.deleted),
        (2, 1),
        "only README lines count"
    );
    assert_ne!(stat, NumStat::default());
}

#[tokio::test]
async fn merge_commit_or_abort_creates_a_no_ff_merge_with_the_given_message() {
    let (_dir, root, side) = diverged(false);

    let outcome = git(&root)
        .merge_commit_or_abort(&commit_id(side), "Merge side via test")
        .await
        .expect("merge");

    assert!(matches!(outcome, MergeOutcome::Merged(_)), "{outcome:?}");
    assert_eq!(support::head_subject(&root), "Merge side via test");
    assert_eq!(
        support::parent_count(&root, "HEAD"),
        2,
        "a real merge commit"
    );
    assert!(
        root.join("side.txt").is_file(),
        "the side change is checked out"
    );
}

#[tokio::test]
async fn merge_commit_or_abort_fast_forwardable_still_creates_a_merge_commit() {
    let (_dir, root) = repo();
    support::checkout_new(&root, "side");
    let side = support::commit_file(&root, "side.txt", "side\n", "side change");
    support::checkout(&root, "main");

    let outcome = git(&root)
        .merge_commit_or_abort(&commit_id(side), "Merge side")
        .await
        .expect("merge");

    assert!(matches!(outcome, MergeOutcome::Merged(_)), "{outcome:?}");
    assert_eq!(
        support::parent_count(&root, "HEAD"),
        2,
        "never a fast-forward"
    );
}

#[tokio::test]
async fn merge_commit_or_abort_reports_conflicts_and_restores_the_checkout() {
    let (_dir, root, side) = diverged(true);
    let before = support::rev_parse(&root, "HEAD");

    let outcome = git(&root)
        .merge_commit_or_abort(&commit_id(side), "Merge side")
        .await
        .expect("merge");
    let in_progress = git(&root).merge_in_progress().await.expect("state");

    assert_eq!(outcome, MergeOutcome::Conflict(vec![relative("README.md")]));
    assert_eq!(
        support::rev_parse(&root, "HEAD"),
        before,
        "HEAD is unchanged"
    );
    assert!(!in_progress, "no merge is left in progress");
    assert_eq!(
        support::status_porcelain(&root),
        "",
        "the checkout is clean"
    );
}

#[tokio::test]
async fn commit_summary_and_parents_describe_a_merge() {
    let (_dir, root, side) = diverged(false);
    git(&root)
        .merge_commit_or_abort(&commit_id(side), "Merge side\n\nbody")
        .await
        .expect("merge");

    let summary = git(&root)
        .commit_summary(&revision("HEAD"))
        .await
        .expect("summary");
    let parents = git(&root)
        .commit_parents(&revision("HEAD"))
        .await
        .expect("parents");

    assert_eq!(
        summary.subject, "Merge side",
        "the subject is the first line"
    );
    assert_eq!(parents.len(), 2, "a merge has two parents");
    assert_eq!(
        parents[1],
        commit_id(side),
        "the merged commit is the second parent"
    );
}

#[tokio::test]
async fn first_parent_walk_lists_trunk_commits_newest_first_with_parents() {
    let (_dir, root, side) = diverged(false);
    let base = support::rev_parse(&root, "HEAD~1");
    git(&root)
        .merge_commit_or_abort(&commit_id(side), "Merge side")
        .await
        .expect("merge");

    let walk = git(&root)
        .first_parent_walk(&revision(&base), &revision("HEAD"))
        .await
        .expect("walk");

    assert_eq!(
        walk.len(),
        2,
        "the merge and the main change, not the side commit"
    );
    assert_eq!(
        walk[0].parents[1],
        commit_id(side),
        "the merge lists its side parent"
    );
    assert_eq!(
        walk[1].parents[0].as_str(),
        base,
        "the main change sits on the base"
    );
}

#[tokio::test]
async fn tree_entries_and_read_blobs_return_committed_bytes() {
    let (_dir, root) = repo();
    write(&root, "dir/file.txt", "payload\n");
    support::stage(&root, &["dir/file.txt"]);
    support::commit_staged(&root, "nested");

    let entries = git(&root)
        .tree_entries(&revision("HEAD"))
        .await
        .expect("tree");
    let ids: Vec<ObjectId> = entries.iter().map(|entry| entry.id.clone()).collect();
    let blobs = git(&root).read_blobs(&ids).await.expect("blobs");

    assert_eq!(entries[0].path, relative("README.md"));
    assert_eq!(
        entries[1].path,
        relative("dir/file.txt"),
        "nested paths are full"
    );
    assert_eq!(entries[1].kind, TreeEntryKind::Blob);
    assert_eq!(blobs[1], b"payload\n".to_vec());
}
