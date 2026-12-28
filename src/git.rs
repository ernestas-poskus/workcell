//! A typed Git runner and the primitives a coding workspace needs.
//!
//! Every operation is performed in-process through `git2`/libgit2 against one working tree. That
//! is a security property, not an implementation detail: libgit2 does not execute repository
//! hooks, and it does not spawn the external diff or textconv programs a repository can name in
//! `.gitattributes`/`diff.<driver>` configuration. A repository therefore cannot execute code in
//! the caller's process tree through Git.
//!
//! The runner is confined to the working tree it was created for. Filesystem and network work run
//! on the blocking pool, never on an async worker, and each operation has a wall-clock budget
//! ([`GIT_TIMEOUT`]). A failure reports the logical operation and a bounded libgit2 message, never
//! an environment or a credential.
//!
//! One operation, `fetch`, negotiates credentials: see the `auth` submodule for the
//! ssh-agent/default-key and global-credential-helper policy. A repository-local `credential.helper` is ignored on purpose,
//! and a helper runs with the caller-supplied environment instead of the parent process.env.
//!
//! The public surface speaks the validated primitives in [`crate::types`]: paths, branch and
//! reference names, revisions, commit ids, digests, and operation labels. The conversion to the
//! untyped values libgit2 takes happens here, at the `git2` boundary.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use git2::{
    BranchType, Config, DiffFindOptions, DiffFormat, DiffOptions, DiffStatsFormat, ErrorCode,
    FetchOptions, FetchPrune, IndexAddOption, Oid, RebaseOperationType, RebaseOptions,
    RemoteCallbacks, Repository, ResetType, Signature, StatusOptions, WorktreeAddOptions,
    WorktreePruneOptions,
};
use sha2::{Digest as Sha256Digest, Sha256};
use tokio::task;

mod auth;
mod compare;
mod discover;
mod index;
mod landing;
mod objects;

pub use compare::{CompareOptions, NumStat};
pub use discover::{Discovered, blocking};
pub use index::{ChangeKind, IndexEntry, StatusEntry};
pub use landing::MergeOutcome;
pub use objects::{CommitParents, CommitSummary, TreeEntry, TreeEntryKind};

use crate::error::{Error, Result};
use crate::types::{
    BranchName, BranchPrefix, ByteLimit, ByteSize, CommitId, Digest, Env, GitCommonDirectory,
    GitDirectory, GitOperation, ReferenceName, RelativePath, RemoteName, RepoRoot, Revision,
    RevisionRange, WorktreePath,
};

/// Default wall-clock budget for one Git operation.
///
/// For local operations this is a hard timeout: the operation runs on the blocking pool and the
/// caller returns after this long. For `fetch` it is best-effort: libgit2 reports progress through
/// a callback that aborts at the deadline, but an in-process connection that blocks before the
/// first callback cannot be killed (there is no child process to signal).
pub const GIT_TIMEOUT: Duration = Duration::from_secs(300);

/// The most repository-configuration bytes the shared-checkout guard will hash.
const MAX_CONFIG_BYTES: usize = 1_048_576;

/// A tracked diff, bounded for a reviewer while keeping its complete path list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diff {
    /// The resolved base commit the diff compares against.
    pub base: CommitId,
    /// The range as reported, e.g. `<base>..HEAD`.
    pub range: RevisionRange,
    /// The repository stat output (libgit2's format).
    pub stat: String,
    /// The bounded patch text.
    pub patch: String,
    /// Every changed path.
    pub changed_files: Vec<RelativePath>,
    /// The original patch size when [`Diff::patch`] was truncated.
    pub truncated_from: Option<ByteSize>,
}

/// One worktree entry (`git worktree list --porcelain`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WorktreeEntry {
    /// The worktree's path.
    pub path: WorktreePath,
    /// Its checked-out branch, when one is checked out.
    pub branch: Option<BranchName>,
    /// Its checked-out commit, when its `HEAD` is born and readable.
    pub head: Option<CommitId>,
    /// Whether the worktree is locked (`git worktree lock`); the main working tree never is.
    pub locked: bool,
    /// Whether `git worktree prune` would remove it: its directory or Git link is gone.
    pub prunable: bool,
}

/// The Git directories of one checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDirectories {
    /// This worktree's Git directory (`.git`, or `.git/worktrees/<name>` for a linked worktree).
    pub git_dir: GitDirectory,
    /// The repository's common Git directory.
    pub common_dir: GitCommonDirectory,
}

/// A Git runner confined to one working tree.
#[derive(Debug, Clone)]
pub struct Git {
    root: RepoRoot,
    env: Env,
}

impl Git {
    /// A runner for `root`.
    #[must_use]
    pub fn new(root: RepoRoot) -> Self {
        Self {
            root,
            env: Env::empty(),
        }
    }

    /// The environment supplied to commit signatures and credential helpers.
    ///
    /// There is no Git child process: this map is not a full environment replacement. It provides
    /// `GIT_AUTHOR_*`/`GIT_COMMITTER_*` when present, and it is the environment a credential
    /// helper runs with. `HOME`/`PATH` should be included when a caller expects the helper or the
    /// default SSH keys to resolve.
    #[must_use]
    pub fn with_env(mut self, env: Env) -> Self {
        self.env = env;
        self
    }

    /// The working tree this runner is confined to.
    #[must_use]
    pub fn root(&self) -> &RepoRoot {
        &self.root
    }

    /// The current commit, when the tree is a repository with a born HEAD.
    pub async fn head(&self) -> Option<CommitId> {
        let root = self.root.clone();
        self.run(GitOperation::Head, move || {
            let repo = match Repository::open(root.as_path()) {
                Ok(repo) => repo,
                Err(_) => return Ok(None),
            };
            match repo.head().ok().and_then(|head| head.peel_to_commit().ok()) {
                Some(commit) => typed_commit_id(commit.id()).map(Some),
                None => Ok(None),
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// The branch name `HEAD` is on, or `None` when detached or unborn.
    pub async fn branch_name(&self) -> Result<Option<BranchName>> {
        let root = self.root.clone();
        self.run(GitOperation::BranchName, move || {
            let repo = open(root.as_path())?;
            match repo.head() {
                Ok(head) if head.is_branch() => match head.shorthand() {
                    Ok(name) => Ok(Some(BranchName::new(name)?)),
                    // A non-UTF-8 shorthand has no typed name; it is reported as detached, which
                    // is the pre-typing answer for a branch this runner cannot name.
                    Err(_) => Ok(None),
                },
                Ok(_) => Ok(None),
                Err(error)
                    if matches!(error.code(), ErrorCode::UnbornBranch | ErrorCode::NotFound) =>
                {
                    Ok(None)
                }
                Err(error) => Err(git_error(GitOperation::BranchName, error)),
            }
        })
        .await
    }

    /// Resolve a revision to a commit id.
    pub async fn rev_parse(&self, rev: &Revision) -> Result<CommitId> {
        let root = self.root.clone();
        let rev = rev.clone();
        self.run(GitOperation::RevParse, move || {
            let repo = open(root.as_path())?;
            typed_commit_id(resolve_commit(&repo, rev.as_str())?.id())
        })
        .await
    }

    /// Whether `reference` exists.
    pub async fn show_ref(&self, reference: &ReferenceName) -> Result<bool> {
        let root = self.root.clone();
        let reference = reference.clone();
        self.run(GitOperation::ShowRef, move || {
            let repo = open(root.as_path())?;
            match repo.find_reference(reference.as_str()) {
                Ok(_) => Ok(true),
                Err(error) if error.code() == ErrorCode::NotFound => Ok(false),
                Err(error) => Err(git_error(GitOperation::ShowRef, error)),
            }
        })
        .await
    }

    /// The repository's default branch.
    ///
    /// The branch `refs/remotes/<remote>/HEAD` points at when it exists; otherwise the local
    /// `main`, then the local `master`. Nothing is fetched.
    ///
    /// # Errors
    ///
    /// [`Error::Config`] when no candidate exists.
    pub async fn default_branch(&self, remote: &RemoteName) -> Result<BranchName> {
        let root = self.root.clone();
        let remote = remote.clone();
        self.run(GitOperation::ShowRef, move || {
            let repo = open(root.as_path())?;
            let prefix = format!("refs/remotes/{}/", remote.as_str());
            let target = repo
                .find_reference(&format!("{prefix}HEAD"))
                .ok()
                .and_then(|head| head.symbolic_target().ok().flatten().map(str::to_owned));
            if let Some(name) = target.as_deref().and_then(|t| t.strip_prefix(&prefix)) {
                return BranchName::new(name);
            }
            for candidate in ["main", "master"] {
                if repo
                    .find_reference(&format!("refs/heads/{candidate}"))
                    .is_ok()
                {
                    return BranchName::new(candidate);
                }
            }
            Err(Error::Config {
                detail: format!(
                    "no default branch: {prefix}HEAD is unset and neither main nor master exists"
                ),
            })
        })
        .await
    }

    /// The paths with unresolved conflicts in the index, sorted and deduplicated.
    pub async fn conflicted_paths(&self) -> Result<Vec<RelativePath>> {
        let root = self.root.clone();
        self.run(GitOperation::Status, move || {
            let repo = open(root.as_path())?;
            let index = repo
                .index()
                .map_err(|error| git_error(GitOperation::Status, error))?;
            let conflicts = index
                .conflicts()
                .map_err(|error| git_error(GitOperation::Status, error))?;
            let mut paths = std::collections::BTreeSet::new();
            for conflict in conflicts {
                let conflict = conflict.map_err(|error| git_error(GitOperation::Status, error))?;
                if let Some(entry) = conflict.our.or(conflict.their).or(conflict.ancestor) {
                    paths.insert(path_from_bytes(&entry.path));
                }
            }
            paths.into_iter().map(RelativePath::new).collect()
        })
        .await
    }

    /// Whether `ancestor` is an ancestor of `descendant`.
    ///
    /// A revision that does not resolve to a commit answers `false`, matching the old exit-status
    /// contract of `git merge-base --is-ancestor`.
    pub async fn is_ancestor(&self, ancestor: &Revision, descendant: &Revision) -> Result<bool> {
        let root = self.root.clone();
        let ancestor = ancestor.clone();
        let descendant = descendant.clone();
        self.run(GitOperation::IsAncestor, move || {
            let repo = open(root.as_path())?;
            let (Some(ancestor), Some(descendant)) = (
                commit_id(&repo, ancestor.as_str()),
                commit_id(&repo, descendant.as_str()),
            ) else {
                return Ok(false);
            };
            // libgit2's descendant test is strict; Git's `--is-ancestor` answers true for the
            // same commit, which is the contract callers depend on (for example an unchanged base).
            if ancestor == descendant {
                return Ok(true);
            }
            repo.graph_descendant_of(descendant, ancestor)
                .map_err(|error| git_error(GitOperation::IsAncestor, error))
        })
        .await
    }

    /// Fast-forward to `reference`; a diverged history is an error.
    ///
    /// `reference` is the local branch `refs/heads/<reference>`, or else the remote-tracking
    /// branch `refs/remotes/<reference>`; a tag or other ref with the same spelling is never used.
    pub async fn merge_ff_only(&self, reference: &BranchName) -> Result<()> {
        let root = self.root.clone();
        let reference = reference.clone();
        self.run(GitOperation::MergeFfOnly, move || {
            let repo = open(root.as_path())?;
            fast_forward(&repo, reference.as_str())
        })
        .await
    }

    /// Fast-forward the current branch to `commit`; a diverged history is an error.
    ///
    /// Unlike [`Git::merge_ff_only`] nothing is looked up by name, so a caller that has already
    /// resolved and checked a commit moves to exactly that commit.
    pub async fn merge_ff_only_to(&self, commit: &CommitId) -> Result<()> {
        let root = self.root.clone();
        let commit = commit.clone();
        self.run(GitOperation::MergeFfOnly, move || {
            let repo = open(root.as_path())?;
            let oid = Oid::from_str(commit.as_str())
                .map_err(|error| git_error(GitOperation::MergeFfOnly, error))?;
            let target = repo
                .find_commit(oid)
                .map_err(|error| git_error(GitOperation::MergeFfOnly, error))?;
            fast_forward_to(&repo, &target, commit.as_str())
        })
        .await
    }

    /// Merge `reference`, creating a merge commit for a non-fast-forward history.
    ///
    /// The merge commit message is `Merge branch '<reference>'`; there is no editor to consult.
    /// `reference` resolves as in [`Git::merge_ff_only`].
    pub async fn merge(&self, reference: &BranchName) -> Result<()> {
        let root = self.root.clone();
        let reference = reference.clone();
        let env = self.env.clone();
        self.run(GitOperation::Merge, move || {
            let repo = open(root.as_path())?;
            merge_into_head(&repo, &reference, &env)
        })
        .await
    }

    /// Merge `reference` like [`Git::merge`], but leave the checkout as it was when the merge
    /// cannot complete.
    ///
    /// [`Git::merge`] leaves a conflicted merge in progress for a caller to resolve; this variant
    /// is for an unattended caller that must never strand a checkout mid-merge. It refuses a
    /// checkout with tracked changes (an abort could not tell them apart from the merge's), and on
    /// any merge failure restores `HEAD`, the index and the working tree, then clears the merge
    /// state.
    ///
    /// # Errors
    ///
    /// [`Error::Path`] for a checkout with tracked changes, and the merge failure (for example
    /// conflicts) after the checkout has been restored.
    pub async fn merge_or_abort(&self, reference: &BranchName) -> Result<()> {
        let root = self.root.clone();
        let reference = reference.clone();
        let env = self.env.clone();
        self.run(GitOperation::Merge, move || {
            let repo = open(root.as_path())?;
            let mut options = StatusOptions::new();
            options.include_untracked(false).include_ignored(false);
            let dirty = repo
                .statuses(Some(&mut options))
                .map_err(|error| git_error(GitOperation::Merge, error))?
                .iter()
                .any(|entry| entry.status() != git2::Status::CURRENT);
            if dirty {
                return Err(Error::Path {
                    detail: format!("cannot merge `{reference}`: the checkout has tracked changes"),
                });
            }
            let head = head_commit(&repo)?;
            merge_into_head(&repo, &reference, &env).inspect_err(|_| {
                let _ = repo.reset(head.as_object(), ResetType::Hard, None);
                let _ = repo.cleanup_state();
            })
        })
        .await
    }

    /// The merge base of two revisions.
    pub async fn merge_base(&self, a: &Revision, b: &Revision) -> Result<CommitId> {
        let root = self.root.clone();
        let a = a.clone();
        let b = b.clone();
        self.run(GitOperation::MergeBase, move || {
            let repo = open(root.as_path())?;
            let (Some(a), Some(b)) = (commit_id(&repo, a.as_str()), commit_id(&repo, b.as_str()))
            else {
                return Err(Error::git(
                    GitOperation::MergeBase,
                    "one of the revisions does not resolve to a commit",
                ));
            };
            let base = repo
                .merge_base(a, b)
                .map_err(|error| git_error(GitOperation::MergeBase, error))?;
            typed_commit_id(base)
        })
        .await
    }

    /// Rebase the current branch onto `onto`, preserving each commit's author and message.
    pub async fn rebase(&self, onto: &Revision) -> Result<()> {
        let root = self.root.clone();
        let onto = onto.clone();
        let env = self.env.clone();
        self.run(GitOperation::Rebase, move || {
            let repo = open(root.as_path())?;
            let onto = resolve_commit(&repo, onto.as_str())?;
            let onto_annotated = repo
                .find_annotated_commit(onto.id())
                .map_err(|error| git_error(GitOperation::Rebase, error))?;
            let mut options = RebaseOptions::new();
            let mut rebase = repo
                .rebase(
                    None,
                    Some(&onto_annotated),
                    Some(&onto_annotated),
                    Some(&mut options),
                )
                .map_err(|error| git_error(GitOperation::Rebase, error))?;
            let signature = committer_signature(&repo, &env)?;
            loop {
                let exec = {
                    let operation = match rebase.next() {
                        Some(Ok(operation)) => operation,
                        Some(Err(error)) => return Err(git_error(GitOperation::Rebase, error)),
                        None => break,
                    };
                    matches!(operation.kind(), Some(RebaseOperationType::Exec))
                };
                if exec {
                    return Err(Error::git(
                        GitOperation::Rebase,
                        "an exec operation in the rebase plan is not supported",
                    ));
                }
                match rebase.commit(None, &signature, None) {
                    Ok(_) => {}
                    // A patch already applied onto `onto` becomes empty; skip it as `git rebase` does.
                    Err(error) if error.code() == ErrorCode::Applied => {}
                    Err(error) => return Err(git_error(GitOperation::Rebase, error)),
                }
            }
            rebase
                .finish(Some(&signature))
                .map_err(|error| git_error(GitOperation::Rebase, error))
        })
        .await
    }

    /// Abort an in-progress rebase.
    pub async fn rebase_abort(&self) -> Result<()> {
        let root = self.root.clone();
        self.run(GitOperation::RebaseAbort, move || {
            let repo = open(root.as_path())?;
            let mut rebase = repo
                .open_rebase(None)
                .map_err(|error| git_error(GitOperation::RebaseAbort, error))?;
            rebase
                .abort()
                .map_err(|error| git_error(GitOperation::RebaseAbort, error))
        })
        .await
    }

    /// Reset the working tree and index to `rev`.
    pub async fn reset_hard(&self, rev: &Revision) -> Result<()> {
        let root = self.root.clone();
        let rev = rev.clone();
        self.run(GitOperation::ResetHard, move || {
            let repo = open(root.as_path())?;
            let commit = resolve_commit(&repo, rev.as_str())?;
            repo.reset(commit.as_object(), ResetType::Hard, None)
                .map_err(|error| git_error(GitOperation::ResetHard, error))
        })
        .await
    }

    /// Compare-and-swap a reference from `old` to `new`.
    ///
    /// The reference is read under libgit2's ref lock; a stale `old` is an error, not a force.
    pub async fn update_ref(
        &self,
        reference: &ReferenceName,
        new: &CommitId,
        old: &CommitId,
    ) -> Result<()> {
        let root = self.root.clone();
        let env = self.env.clone();
        let reference = reference.clone();
        let new = new.clone();
        let old = old.clone();
        self.run(GitOperation::UpdateRef, move || {
            let repo = open(root.as_path())?;
            let new = Oid::from_str(new.as_str())
                .map_err(|error| git_error(GitOperation::UpdateRef, error))?;
            let expected = expected_old(&old)?;
            let signature = committer_signature(&repo, &env)?;
            let mut transaction = repo
                .transaction()
                .map_err(|error| git_error(GitOperation::UpdateRef, error))?;
            transaction
                .lock_ref(reference.as_str())
                .map_err(|error| git_error(GitOperation::UpdateRef, error))?;
            let current = repo
                .find_reference(reference.as_str())
                .ok()
                .and_then(|reference| reference.target());
            if current != expected {
                let current = current.map_or_else(|| "absent".to_owned(), |oid| oid.to_string());
                return Err(Error::git(
                    GitOperation::UpdateRef,
                    format!("`{reference}` is at {current}, not the expected `{old}`"),
                ));
            }
            transaction
                .set_target(
                    reference.as_str(),
                    new,
                    Some(&signature),
                    "update by workcell",
                )
                .map_err(|error| git_error(GitOperation::UpdateRef, error))?;
            transaction
                .commit()
                .map_err(|error| git_error(GitOperation::UpdateRef, error))
        })
        .await
    }

    /// Fetch `remote`, pruning stale remote-tracking refs.
    pub async fn fetch(&self, remote: &RemoteName) -> Result<()> {
        let root = self.root.clone();
        let env = self.env.clone();
        let remote = remote.clone();
        self.run(GitOperation::Fetch, move || {
            let repo = open(root.as_path())?;
            let mut remote = repo
                .find_remote(remote.as_str())
                .map_err(|error| git_error(GitOperation::Fetch, error))?;
            let deadline = Instant::now() + GIT_TIMEOUT;
            let timed_out = Arc::new(AtomicBool::new(false));
            let timed_out_callback = Arc::clone(&timed_out);
            let mut callbacks = RemoteCallbacks::new();
            callbacks.transfer_progress(move |_progress| {
                if Instant::now() >= deadline {
                    timed_out_callback.store(true, Ordering::SeqCst);
                    false
                } else {
                    true
                }
            });
            let mut negotiation =
                auth::Negotiation::new(env.to_strings(), root.as_path().to_path_buf(), deadline);
            callbacks.credentials(move |url, username, allowed| {
                negotiation.next(url, username, allowed)
            });
            let mut options = FetchOptions::new();
            options.remote_callbacks(callbacks).prune(FetchPrune::On);
            let refspecs: &[&str] = &[];
            remote
                .fetch(refspecs, Some(&mut options), None)
                .map_err(|error| {
                    if timed_out.load(Ordering::SeqCst) {
                        Error::git(
                            GitOperation::Fetch,
                            format!("timed out after {}s", GIT_TIMEOUT.as_secs()),
                        )
                    } else {
                        git_error(GitOperation::Fetch, error)
                    }
                })
        })
        .await
    }

    /// Every worktree Git knows about: the main working tree first, then linked worktrees.
    pub async fn list_worktrees(&self) -> Result<Vec<WorktreeEntry>> {
        let root = self.root.clone();
        self.run(GitOperation::ListWorktrees, move || {
            let repo = open(root.as_path())?;
            let mut entries = Vec::new();
            if let Some(workdir) = repo.workdir() {
                let branch = repo
                    .head()
                    .ok()
                    .filter(|head| head.is_branch())
                    .and_then(|head| head.shorthand().ok().map(str::to_owned));
                entries.push(WorktreeEntry {
                    path: WorktreePath::new(canonical(workdir))?,
                    branch: branch.map(BranchName::new).transpose()?,
                    head: head_commit(&repo)
                        .ok()
                        .and_then(|commit| typed_commit_id(commit.id()).ok()),
                    locked: false,
                    prunable: false,
                });
            }
            let names = worktree_names(&repo, GitOperation::ListWorktrees)?;
            for name in names {
                let worktree = repo
                    .find_worktree(&name)
                    .map_err(|error| git_error(GitOperation::ListWorktrees, error))?;
                let opened = Repository::open_from_worktree(&worktree).ok();
                let branch = opened.as_ref().and_then(|repository| {
                    let head = repository.head().ok()?;
                    if head.is_branch() {
                        head.shorthand().ok().map(str::to_owned)
                    } else {
                        None
                    }
                });
                let head = opened
                    .as_ref()
                    .and_then(|repository| head_commit(repository).ok())
                    .and_then(|commit| typed_commit_id(commit.id()).ok());
                let locked =
                    !matches!(worktree.is_locked(), Ok(git2::WorktreeLockStatus::Unlocked));
                entries.push(WorktreeEntry {
                    path: WorktreePath::new(canonical(worktree.path()))?,
                    branch: branch.map(BranchName::new).transpose()?,
                    head,
                    locked,
                    prunable: worktree.validate().is_err(),
                });
            }
            Ok(entries)
        })
        .await
    }

    /// Every local branch whose name begins with `prefix`, sorted.
    ///
    /// The prefix is matched as the validated text it carries (a trailing `/` is not significant:
    /// [`BranchPrefix`] removes it). Non-UTF-8 branch names are skipped.
    pub async fn branches_with_prefix(&self, prefix: &BranchPrefix) -> Result<Vec<BranchName>> {
        let root = self.root.clone();
        let prefix = prefix.clone();
        self.run(GitOperation::BranchesWithPrefix, move || {
            let repo = open(root.as_path())?;
            let branches = repo
                .branches(Some(BranchType::Local))
                .map_err(|error| git_error(GitOperation::BranchesWithPrefix, error))?;
            let mut names = Vec::new();
            for item in branches {
                let (branch, _) =
                    item.map_err(|error| git_error(GitOperation::BranchesWithPrefix, error))?;
                match branch.name() {
                    Ok(Some(name)) => {
                        if name.starts_with(prefix.as_str()) {
                            names.push(BranchName::new(name)?);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => return Err(git_error(GitOperation::BranchesWithPrefix, error)),
                }
            }
            names.sort();
            Ok(names)
        })
        .await
    }

    /// Create a worktree at `path` on a new `branch` cut from `base`.
    pub async fn worktree_add(
        &self,
        branch: &BranchName,
        path: &WorktreePath,
        base: &CommitId,
    ) -> Result<()> {
        let root = self.root.clone();
        let branch = branch.clone();
        let path = path.clone();
        let base = base.clone();
        self.run(GitOperation::WorktreeAdd, move || {
            let repo = open(root.as_path())?;
            if repo.find_branch(branch.as_str(), BranchType::Local).is_ok() {
                return Err(Error::Path {
                    detail: format!("worktree collision: branch `{branch}` already exists"),
                });
            }
            if std::fs::symlink_metadata(path.as_path()).is_ok() {
                return Err(Error::Path {
                    detail: format!(
                        "the worktree path `{}` already exists",
                        path.as_path().display()
                    ),
                });
            }
            if let Some(parent) = path
                .as_path()
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
            {
                std::fs::create_dir_all(parent)
                    .map_err(|error| Error::io(&parent.display().to_string(), error))?;
            }
            let base_oid = Oid::from_str(base.as_str())
                .map_err(|error| git_error(GitOperation::WorktreeAdd, error))?;
            let base_commit = repo
                .find_commit(base_oid)
                .map_err(|error| git_error(GitOperation::WorktreeAdd, error))?;
            let branch_ref = repo
                .branch(branch.as_str(), &base_commit, false)
                .map_err(|error| git_error(GitOperation::WorktreeAdd, error))?;
            let reference = branch_ref.into_reference();
            match add_worktree_reference(
                &repo,
                path.as_path(),
                &reference,
                GitOperation::WorktreeAdd,
            ) {
                Ok(()) => Ok(()),
                Err(error) => {
                    if let Ok(mut branch) = repo.find_branch(branch.as_str(), BranchType::Local) {
                        let _ = branch.delete();
                    }
                    Err(error)
                }
            }
        })
        .await
    }

    /// Check out an existing local `branch` into a new worktree at `path`.
    pub async fn worktree_add_existing(
        &self,
        branch: &BranchName,
        path: &WorktreePath,
    ) -> Result<()> {
        let root = self.root.clone();
        let branch = branch.clone();
        let path = path.clone();
        self.run(GitOperation::WorktreeAddExisting, move || {
            let repo = open(root.as_path())?;
            let branch_ref = repo
                .find_branch(branch.as_str(), BranchType::Local)
                .map_err(|_| Error::Path {
                    detail: format!("branch `{branch}` is not a local branch"),
                })?;
            if std::fs::symlink_metadata(path.as_path()).is_ok() {
                return Err(Error::Path {
                    detail: format!(
                        "the worktree path `{}` already exists",
                        path.as_path().display()
                    ),
                });
            }
            if let Some(parent) = path
                .as_path()
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
            {
                std::fs::create_dir_all(parent)
                    .map_err(|error| Error::io(&parent.display().to_string(), error))?;
            }
            let reference = branch_ref.into_reference();
            add_worktree_reference(
                &repo,
                path.as_path(),
                &reference,
                GitOperation::WorktreeAddExisting,
            )
        })
        .await
    }

    /// Remove the worktree at `path`, force-removing a dirty one.
    ///
    /// A path Git no longer lists is removed only when it is still recognisably a leftover linked
    /// worktree of this repository (its `.git` file points into this repository's
    /// `worktrees/` directory) or an empty directory; anything else is refused, so a wrong path
    /// cannot delete the integration checkout or an unrelated directory. A missing path is not an
    /// error.
    ///
    /// # Errors
    ///
    /// [`Error::Path`] when `path` exists but is not a worktree of this repository.
    pub async fn worktree_remove(&self, path: &WorktreePath) -> Result<()> {
        let root = self.root.clone();
        let path = path.clone();
        self.run(GitOperation::WorktreeRemove, move || {
            let repo = open(root.as_path())?;
            let target = canonical(path.as_path());
            let names = worktree_names(&repo, GitOperation::WorktreeRemove)?;
            for name in names {
                let worktree = repo
                    .find_worktree(&name)
                    .map_err(|error| git_error(GitOperation::WorktreeRemove, error))?;
                if canonical(worktree.path()) == target {
                    let mut options = WorktreePruneOptions::new();
                    options.valid(true).working_tree(true);
                    worktree
                        .prune(Some(&mut options))
                        .map_err(|error| git_error(GitOperation::WorktreeRemove, error))?;
                    return Ok(());
                }
            }
            remove_leftover_worktree(&repo, path.as_path())
        })
        .await
    }

    /// Prune stale worktree metadata.
    pub async fn worktree_prune(&self) -> Result<()> {
        let root = self.root.clone();
        self.run(GitOperation::WorktreePrune, move || {
            let repo = open(root.as_path())?;
            let names = worktree_names(&repo, GitOperation::WorktreePrune)?;
            for name in names {
                if let Ok(worktree) = repo.find_worktree(&name) {
                    let _ = worktree.prune(None);
                }
            }
            Ok(())
        })
        .await
    }

    /// Delete a branch even when it is not merged.
    pub async fn branch_delete(&self, branch: &BranchName) -> Result<()> {
        let root = self.root.clone();
        let branch = branch.clone();
        self.run(GitOperation::BranchDelete, move || {
            let repo = open(root.as_path())?;
            let mut branch = repo
                .find_branch(branch.as_str(), BranchType::Local)
                .map_err(|error| git_error(GitOperation::BranchDelete, error))?;
            branch
                .delete()
                .map_err(|error| git_error(GitOperation::BranchDelete, error))
        })
        .await
    }

    /// The changed paths from `git status --porcelain` (plus untracked files and renames).
    pub async fn status(&self) -> Result<Vec<RelativePath>> {
        let root = self.root.clone();
        self.run(GitOperation::Status, move || {
            let repo = open(root.as_path())?;
            let mut options = StatusOptions::new();
            options
                .include_untracked(true)
                .renames_head_to_index(true)
                .renames_index_to_workdir(true);
            let statuses = repo
                .statuses(Some(&mut options))
                .map_err(|error| git_error(GitOperation::Status, error))?;
            statuses
                .iter()
                .map(|entry| RelativePath::new(path_from_bytes(entry.path_bytes())))
                .collect()
        })
        .await
    }

    /// The tracked changed paths from `git status` (excluding untracked and ignored files).
    pub async fn tracked_status(&self) -> Result<Vec<RelativePath>> {
        let root = self.root.clone();
        self.run(GitOperation::TrackedStatus, move || {
            let repo = open(root.as_path())?;
            let mut options = StatusOptions::new();
            options
                .include_untracked(false)
                .include_ignored(false)
                .renames_head_to_index(true)
                .renames_index_to_workdir(true);
            let statuses = repo
                .statuses(Some(&mut options))
                .map_err(|error| git_error(GitOperation::TrackedStatus, error))?;
            statuses
                .iter()
                .map(|entry| RelativePath::new(path_from_bytes(entry.path_bytes())))
                .collect()
        })
        .await
    }

    /// The untracked, non-ignored paths in the working tree (matching `git ls-files --others --exclude-standard`).
    pub async fn untracked_paths(&self) -> Result<Vec<RelativePath>> {
        let root = self.root.clone();
        self.run(GitOperation::UntrackedPaths, move || {
            let repo = open(root.as_path())?;
            let mut options = StatusOptions::new();
            options
                .show(git2::StatusShow::Workdir)
                .include_untracked(true)
                .recurse_untracked_dirs(true)
                .include_ignored(false);
            let statuses = repo
                .statuses(Some(&mut options))
                .map_err(|error| git_error(GitOperation::UntrackedPaths, error))?;
            statuses
                .iter()
                .filter(|entry| entry.status().contains(git2::Status::WT_NEW))
                .map(|entry| RelativePath::new(path_from_bytes(entry.path_bytes())))
                .collect()
        })
        .await
    }

    /// Stage every change in the working tree and commit it on `HEAD`.
    ///
    /// This is the dispatch plane's completion fallback: an agent that edited the worktree but
    /// did not commit must not lose its work when the run is judged. The commit uses the runner's
    /// configured author/committer signature; callers that need an agent identity should provide
    /// `GIT_COMMITTER_*` in the runner environment.
    ///
    /// A clean tree is not an error: the method commits only when `status()` reports changes.
    /// Returns the new commit id, or `None` when there was nothing to commit.
    pub async fn commit_all(&self, message: &str) -> Result<Option<CommitId>> {
        let root = self.root.clone();
        let env = self.env.clone();
        let message = message.to_owned();
        self.run(GitOperation::CommitAll, move || {
            let repo = open(root.as_path())?;
            let mut options = StatusOptions::new();
            options
                .include_untracked(true)
                .renames_head_to_index(true)
                .renames_index_to_workdir(true);
            let statuses = repo
                .statuses(Some(&mut options))
                .map_err(|error| git_error(GitOperation::CommitAll, error))?;
            if statuses.is_empty() {
                return Ok(None);
            }
            let mut index = repo
                .index()
                .map_err(|error| git_error(GitOperation::CommitAll, error))?;
            // Update tracked entries (including deletions) and add untracked files. The pathspec
            // `*` is intentionally broad: this is the run's own worktree, not the integration
            // checkout.
            index
                .update_all(["*"].iter(), None)
                .map_err(|error| git_error(GitOperation::CommitAll, error))?;
            index
                .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
                .map_err(|error| git_error(GitOperation::CommitAll, error))?;
            index
                .write()
                .map_err(|error| git_error(GitOperation::CommitAll, error))?;
            let tree_id = index
                .write_tree()
                .map_err(|error| git_error(GitOperation::CommitAll, error))?;
            let tree = repo
                .find_tree(tree_id)
                .map_err(|error| git_error(GitOperation::CommitAll, error))?;
            let parent = match repo.head() {
                Ok(head) => Some(
                    head.peel_to_commit()
                        .map_err(|error| git_error(GitOperation::Head, error))?,
                ),
                Err(error) if error.code() == ErrorCode::UnbornBranch => None,
                Err(error) => return Err(git_error(GitOperation::Head, error)),
            };
            let parents: Vec<&git2::Commit<'_>> = parent.iter().collect();
            let author = author_signature(&repo, &env)?;
            let committer = committer_signature(&repo, &env)?;
            let oid = repo
                .commit(Some("HEAD"), &author, &committer, &message, &tree, &parents)
                .map_err(|error| git_error(GitOperation::CommitAll, error))?;
            typed_commit_id(oid).map(Some)
        })
        .await
    }

    /// A tracked diff against `base` (default `HEAD`), with the patch bounded to `max_patch_bytes`.
    pub async fn diff(&self, base: Option<&Revision>, max_patch_bytes: ByteLimit) -> Result<Diff> {
        let root = self.root.clone();
        let base = base.cloned();
        self.run(GitOperation::Diff, move || {
            let repo = open(root.as_path())?;
            let base_commit = match base.as_ref() {
                Some(base) => resolve_commit(&repo, base.as_str())?,
                None => head_commit(&repo)?,
            };
            let base_tree = base_commit
                .tree()
                .map_err(|error| git_error(GitOperation::Diff, error))?;
            let mut options = DiffOptions::new();
            let mut diff = repo
                .diff_tree_to_workdir_with_index(Some(&base_tree), Some(&mut options))
                .map_err(|error| git_error(GitOperation::Diff, error))?;
            let mut find = DiffFindOptions::new();
            find.renames(true);
            diff.find_similar(Some(&mut find))
                .map_err(|error| git_error(GitOperation::Diff, error))?;
            let stats = diff
                .stats()
                .map_err(|error| git_error(GitOperation::Diff, error))?;
            let stat = if stats.files_changed() == 0 {
                String::new()
            } else {
                String::from_utf8_lossy(
                    &stats
                        .to_buf(DiffStatsFormat::FULL, 80)
                        .map_err(|error| git_error(GitOperation::Diff, error))?,
                )
                .into_owned()
            };
            // Only the bytes the cap can keep are stored; the rest is counted, so a huge change
            // reports its size without being held in memory.
            let keep = max_patch_bytes.get();
            let mut patch: Vec<u8> = Vec::new();
            let mut total: u64 = 0;
            let mut append = |bytes: &[u8]| {
                total = total.saturating_add(bytes.len() as u64);
                let room = keep.saturating_sub(patch.len());
                patch.extend_from_slice(&bytes[..bytes.len().min(room)]);
            };
            diff.print(DiffFormat::Patch, |_delta, _hunk, line| {
                // `DiffLine::content` omits the `+`/`-`/space origin column that a unified patch
                // carries; add it back for content lines.
                if matches!(line.origin(), '+' | '-' | ' ') {
                    append(&[line.origin() as u8]);
                }
                append(line.content());
                true
            })
            .map_err(|error| git_error(GitOperation::Diff, error))?;
            if total > keep as u64 {
                trim_incomplete_utf8_tail(&mut patch);
            }
            let mut patch = String::from_utf8_lossy(&patch).into_owned();
            let truncated_from =
                (total > keep as u64 || patch.len() > keep).then_some(ByteSize::new(total));
            if truncated_from.is_some() {
                let mut end = max_patch_bytes.get().min(patch.len());
                while end > 0 && !patch.is_char_boundary(end) {
                    end -= 1;
                }
                patch.truncate(end);
            }
            let mut changed_files = Vec::new();
            for delta in diff.deltas() {
                let Some(path) = delta_path_bytes(&delta) else {
                    continue;
                };
                changed_files.push(RelativePath::new(path_from_bytes(path))?);
            }
            let base = typed_commit_id(base_commit.id())?;
            Ok(Diff {
                range: RevisionRange::new(format!("{base} -> working tree"))?,
                base,
                stat: if stat.is_empty() {
                    "no changes between base and working tree".to_owned()
                } else {
                    stat
                },
                patch,
                changed_files,
                truncated_from,
            })
        })
        .await
    }

    /// The paths changed between two commits.
    pub async fn changed_files_between(
        &self,
        base: &Revision,
        head: &Revision,
    ) -> Result<Vec<RelativePath>> {
        let root = self.root.clone();
        let base = base.clone();
        let head = head.clone();
        self.run(GitOperation::ChangedFilesBetween, move || {
            let repo = open(root.as_path())?;
            let base = resolve_commit(&repo, base.as_str())?;
            let head = resolve_commit(&repo, head.as_str())?;
            let base_tree = base
                .tree()
                .map_err(|error| git_error(GitOperation::ChangedFilesBetween, error))?;
            let head_tree = head
                .tree()
                .map_err(|error| git_error(GitOperation::ChangedFilesBetween, error))?;
            let mut options = DiffOptions::new();
            let mut diff = repo
                .diff_tree_to_tree(Some(&base_tree), Some(&head_tree), Some(&mut options))
                .map_err(|error| git_error(GitOperation::ChangedFilesBetween, error))?;
            let mut find = DiffFindOptions::new();
            find.renames(true);
            diff.find_similar(Some(&mut find))
                .map_err(|error| git_error(GitOperation::ChangedFilesBetween, error))?;
            let mut paths = Vec::new();
            for delta in diff.deltas() {
                let Some(path) = delta_path_bytes(&delta) else {
                    continue;
                };
                paths.push(RelativePath::new(path_from_bytes(path))?);
            }
            paths.sort_unstable();
            paths.dedup();
            Ok(paths)
        })
        .await
    }

    /// The number of commits between `base` and `head`.
    pub async fn commit_count_between(&self, base: &Revision, head: &Revision) -> Result<u64> {
        let root = self.root.clone();
        let base = base.clone();
        let head = head.clone();
        self.run(GitOperation::CommitCountBetween, move || {
            let repo = open(root.as_path())?;
            let base = resolve_commit(&repo, base.as_str())?.id();
            let head = resolve_commit(&repo, head.as_str())?.id();
            let mut walk = repo
                .revwalk()
                .map_err(|error| git_error(GitOperation::CommitCountBetween, error))?;
            walk.push(head)
                .map_err(|error| git_error(GitOperation::CommitCountBetween, error))?;
            walk.hide(base)
                .map_err(|error| git_error(GitOperation::CommitCountBetween, error))?;
            let mut count = 0u64;
            for oid in walk {
                oid.map_err(|error| git_error(GitOperation::CommitCountBetween, error))?;
                count = count.saturating_add(1);
            }
            Ok(count)
        })
        .await
    }

    /// This checkout's Git directory and the repository's common directory.
    pub async fn git_directories(&self) -> Result<GitDirectories> {
        let root = self.root.clone();
        self.run(GitOperation::GitDirectories, move || {
            let repo = open(root.as_path())?;
            Ok(GitDirectories {
                git_dir: GitDirectory::new(canonical(repo.path()))?,
                common_dir: GitCommonDirectory::new(canonical(repo.commondir()))?,
            })
        })
        .await
    }

    /// A digest of this worktree's private config file, or the digest of no configuration.
    ///
    /// A linked worktree may carry `.git/worktrees/<name>/config.worktree`, and the caller grants
    /// the agent write access to that directory. Hashing it (rather than the shared common config,
    /// which the agent cannot write) is the worktree-mode guard's configuration surface. A missing
    /// file and an empty file hash the same, so an untouched worktree has one stable digest.
    pub async fn worktree_config_digest(&self) -> Result<Digest> {
        let root = self.root.clone();
        self.run(GitOperation::WorktreeConfigDigest, move || {
            let repo = open(root.as_path())?;
            let bytes = read_bounded_config(&repo.path().join("config.worktree"))?;
            sha256_digest(&bytes)
        })
        .await
    }

    /// A digest of the repository-local configuration, includes honored.
    ///
    /// The caller uses this as the shared-checkout guard's configuration surface: any change to the
    /// local config, an included file, or the linked worktree's `config.worktree` changes the
    /// digest.
    pub async fn local_config_digest(&self) -> Result<Digest> {
        let root = self.root.clone();
        self.run(GitOperation::LocalConfigDigest, move || {
            let repo = open(root.as_path())?;
            let mut files = vec![repo.commondir().join("config")];
            let worktree_config = repo.path().join("config.worktree");
            if worktree_config.exists() {
                files.push(worktree_config);
            }
            // libgit2 parses a file whole before the entry cap below applies, so a file the agent
            // can write is first checked to be a bounded regular file (not `/dev/zero`).
            for file in &files {
                read_bounded_config(file)?;
            }
            let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            let mut total = 0usize;
            for file in files {
                let config = match Config::open(&file) {
                    Ok(config) => config,
                    Err(error) if error.code() == ErrorCode::NotFound => continue,
                    Err(error) => {
                        return Err(git_error(GitOperation::LocalConfigDigest, error));
                    }
                };
                let mut config_entries = config
                    .entries(None)
                    .map_err(|error| git_error(GitOperation::LocalConfigDigest, error))?;
                while let Some(entry) = config_entries.next() {
                    let entry = entry
                        .map_err(|error| git_error(GitOperation::LocalConfigDigest, error))?;
                    let name = entry.name_bytes().to_vec();
                    let value = entry.value_bytes().to_vec();
                    total = total.saturating_add(name.len() + value.len() + 16);
                    if total > MAX_CONFIG_BYTES {
                        return Err(Error::git(
                            GitOperation::LocalConfigDigest,
                            format!(
                                "the repository configuration is larger than {MAX_CONFIG_BYTES} bytes"
                            ),
                        ));
                    }
                    entries.push((name, value));
                }
            }
            entries.sort();
            let mut hasher = Sha256::new();
            for (name, value) in entries {
                frame(&mut hasher, &name);
                frame(&mut hasher, &value);
            }
            digest_from_hasher(&hasher)
        })
        .await
    }

    /// Run one blocking Git operation off the async worker under [`GIT_TIMEOUT`].
    async fn run<T, F>(&self, operation: GitOperation, operation_fn: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        match tokio::time::timeout(GIT_TIMEOUT, task::spawn_blocking(operation_fn)).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(Error::Process {
                detail: format!("{operation} could not run: {error}"),
            }),
            Err(_) => Err(Error::git(
                operation,
                format!("timed out after {}s", GIT_TIMEOUT.as_secs()),
            )),
        }
    }
}

/// Add a worktree checking out `reference` at `path`.
fn add_worktree_reference(
    repo: &Repository,
    path: &Path,
    reference: &git2::Reference<'_>,
    operation: GitOperation,
) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::Path {
            detail: format!(
                "the worktree path `{}` has no usable final component",
                path.display()
            ),
        })?;
    let name = worktree_admin_name(repo, name, path);
    let mut options = WorktreeAddOptions::new();
    options.reference(Some(reference));
    repo.worktree(&name, path, Some(&options))
        .map_err(|error| git_error(operation, error))?;
    Ok(())
}

/// The administrative name (`<common>/worktrees/<name>`) for a new worktree at `path`.
///
/// libgit2 names it after the final path component, so two worktrees with the same basename in
/// different directories would collide. The basename is kept when it is free; otherwise a short
/// digest of the full path makes it unique.
fn worktree_admin_name(repo: &Repository, basename: &str, path: &Path) -> String {
    let taken = |name: &str| repo.commondir().join("worktrees").join(name).exists();
    if !taken(basename) {
        return basename.to_owned();
    }
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    let suffix: String = digest
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let candidate = format!("{basename}-{suffix}");
    if !taken(&candidate) {
        return candidate;
    }
    for index in 1u64.. {
        let next = format!("{candidate}-{index}");
        if !taken(&next) {
            return next;
        }
    }
    unreachable!("u64 counter exhausted")
}

/// Remove a directory Git no longer lists as a worktree, but only when it is safe to.
fn remove_leftover_worktree(repo: &Repository, path: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::io(&path.display().to_string(), error)),
    };
    let refuse = |why: &str| Error::Path {
        detail: format!("refusing to remove `{}`: {why}", path.display()),
    };
    if !metadata.is_dir() {
        return Err(refuse("it is not a directory"));
    }
    let target = canonical(path);
    let common = canonical(repo.commondir());
    if repo
        .workdir()
        .is_some_and(|workdir| canonical(workdir).starts_with(&target))
        || common.starts_with(&target)
        || target.starts_with(&common)
    {
        return Err(refuse("it is this repository's checkout or Git directory"));
    }
    let empty = std::fs::read_dir(path)
        .map_err(|error| Error::io(&path.display().to_string(), error))?
        .next()
        .is_none();
    if !empty && !points_into(&path.join(".git"), &common) {
        return Err(refuse("it is not a worktree of this repository"));
    }
    std::fs::remove_dir_all(path).map_err(|error| Error::io(&path.display().to_string(), error))
}

/// Whether `dot_git` is a `gitdir:` file naming `<common>/worktrees/<name>`.
///
/// The administrative directory itself may already be pruned, so the comparison is made on the
/// common directory, which always exists.
fn points_into(dot_git: &Path, common: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(dot_git) else {
        return false;
    };
    if !metadata.is_file() || metadata.len() > 4096 {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(dot_git) else {
        return false;
    };
    let Some(gitdir) = text.trim_end().strip_prefix("gitdir:") else {
        return false;
    };
    let gitdir = Path::new(gitdir.trim());
    if !matches!(
        gitdir.components().next_back(),
        Some(std::path::Component::Normal(_))
    ) {
        return false;
    }
    let gitdir = match dot_git.parent() {
        Some(parent) if gitdir.is_relative() => parent.join(gitdir),
        _ => gitdir.to_path_buf(),
    };
    let Some(admin) = gitdir.parent() else {
        return false;
    };
    admin.file_name() == Some(std::ffi::OsStr::new("worktrees"))
        && admin
            .parent()
            .is_some_and(|parent| canonical(parent) == common)
}

/// Read a repository configuration file the agent can write, refusing anything but a bounded
/// regular file; a missing file reads as empty.
fn read_bounded_config(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(crate::sys::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io(&path.display().to_string(), error)),
    };
    let metadata = file
        .metadata()
        .map_err(|error| Error::io(&path.display().to_string(), error))?;
    if !metadata.is_file() {
        return Err(Error::Path {
            detail: format!("`{}` is not a regular file", path.display()),
        });
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| Error::io(&path.display().to_string(), error))?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(Error::Path {
            detail: format!(
                "`{}` is larger than {MAX_CONFIG_BYTES} bytes",
                path.display()
            ),
        });
    }
    Ok(bytes)
}

/// The names of every linked worktree.
fn worktree_names(repo: &Repository, operation: GitOperation) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for name in repo
        .worktrees()
        .map_err(|error| git_error(operation, error))?
        .iter()
    {
        if let Some(name) = name.map_err(|error| git_error(operation, error))? {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// Merge `reference` into `HEAD`: nothing when already contained, a fast-forward when possible,
/// otherwise a merge commit. Conflicts are an error that leaves the merge in progress.
fn merge_into_head(repo: &Repository, reference: &BranchName, env: &Env) -> Result<()> {
    let head = head_commit(repo)?;
    let target = resolve_branch(repo, reference.as_str())?;
    if repo
        .graph_descendant_of(head.id(), target.id())
        .map_err(|error| git_error(GitOperation::Merge, error))?
        || head.id() == target.id()
    {
        return Ok(());
    }
    if repo
        .graph_descendant_of(target.id(), head.id())
        .map_err(|error| git_error(GitOperation::Merge, error))?
    {
        return fast_forward_to(repo, &target, reference.as_str());
    }
    let annotated = repo
        .find_annotated_commit(target.id())
        .map_err(|error| git_error(GitOperation::Merge, error))?;
    repo.merge(&[&annotated], None, None)
        .map_err(|error| git_error(GitOperation::Merge, error))?;
    let mut index = repo
        .index()
        .map_err(|error| git_error(GitOperation::Merge, error))?;
    if index.has_conflicts() {
        return Err(Error::git(
            GitOperation::Merge,
            format!("merging `{reference}` left conflicts"),
        ));
    }
    let tree_id = index
        .write_tree()
        .map_err(|error| git_error(GitOperation::Merge, error))?;
    let tree = repo
        .find_tree(tree_id)
        .map_err(|error| git_error(GitOperation::Merge, error))?;
    let signature = committer_signature(repo, env)?;
    let message = format!("Merge branch '{reference}'");
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        &message,
        &tree,
        &[&head, &target],
    )
    .map_err(|error| git_error(GitOperation::Merge, error))?;
    repo.cleanup_state()
        .map_err(|error| git_error(GitOperation::Merge, error))?;
    Ok(())
}

/// Fast-forward the current branch to `reference`.
fn fast_forward(repo: &Repository, reference: &str) -> Result<()> {
    let target = resolve_branch(repo, reference)?;
    fast_forward_to(repo, &target, reference)
}

/// Fast-forward the current branch to `target`; `label` names it in an error.
fn fast_forward_to(repo: &Repository, target: &git2::Commit<'_>, reference: &str) -> Result<()> {
    let head = head_commit(repo)?;
    if target.id() == head.id() {
        return Ok(());
    }
    if !repo
        .graph_descendant_of(target.id(), head.id())
        .map_err(|error| git_error(GitOperation::MergeFfOnly, error))?
    {
        return Err(Error::git(
            GitOperation::MergeFfOnly,
            format!("`{reference}` is not a fast-forward of HEAD"),
        ));
    }
    let mut checkout = git2::build::CheckoutBuilder::new();
    checkout.safe();
    repo.checkout_tree(target.as_object(), Some(&mut checkout))
        .map_err(|error| git_error(GitOperation::MergeFfOnly, error))?;
    let mut head_ref = repo
        .head()
        .map_err(|error| git_error(GitOperation::MergeFfOnly, error))?;
    if head_ref.is_branch() {
        head_ref
            .set_target(target.id(), "fast-forward")
            .map_err(|error| git_error(GitOperation::MergeFfOnly, error))?;
    } else {
        repo.set_head_detached(target.id())
            .map_err(|error| git_error(GitOperation::MergeFfOnly, error))?;
    }
    Ok(())
}

/// The author signature from `GIT_AUTHOR_*`, falling back to [`committer_signature`].
fn author_signature(repo: &Repository, env: &Env) -> Result<Signature<'static>> {
    if let (Some(name), Some(email)) = (env.get("GIT_AUTHOR_NAME"), env.get("GIT_AUTHOR_EMAIL")) {
        Signature::now(name.as_str(), email.as_str())
            .map_err(|error| git_error(GitOperation::Other("git signature"), error))
    } else {
        committer_signature(repo, env)
    }
}

/// The committer signature from the supplied environment, then the repository config.
fn committer_signature(repo: &Repository, env: &Env) -> Result<Signature<'static>> {
    if let (Some(name), Some(email)) = (
        env.get("GIT_COMMITTER_NAME"),
        env.get("GIT_COMMITTER_EMAIL"),
    ) {
        Signature::now(name.as_str(), email.as_str())
            .map_err(|error| git_error(GitOperation::Other("git signature"), error))
    } else {
        repo.signature()
            .map_err(|error| git_error(GitOperation::Other("git signature"), error))
    }
}

/// The path of a diff delta, preferring the new side and falling back to the old side.
fn delta_path_bytes<'a>(delta: &'a git2::DiffDelta<'a>) -> Option<&'a [u8]> {
    delta
        .new_file()
        .path_bytes()
        .filter(|path| !path.is_empty())
        .or_else(|| {
            delta
                .old_file()
                .path_bytes()
                .filter(|path| !path.is_empty())
        })
}

/// The expected old target of a compare-and-swap update, where an all-zero id means "absent".
fn expected_old(old: &CommitId) -> Result<Option<Oid>> {
    if old.as_str().bytes().all(|byte| byte == b'0') {
        return Ok(None);
    }
    Oid::from_str(old.as_str())
        .map(Some)
        .map_err(|error| git_error(GitOperation::UpdateRef, error))
}

/// Resolve a branch name to a commit: the local branch `refs/heads/<name>`, else the
/// remote-tracking branch `refs/remotes/<name>`.
///
/// Never Git's general DWIM lookup, which also consults `<name>`, `refs/<name>` and
/// `refs/tags/<name>` first, so a tag or a stray ref spelled like the branch cannot stand in for it.
fn resolve_branch<'repo>(repo: &'repo Repository, name: &str) -> Result<git2::Commit<'repo>> {
    for qualified in [format!("refs/heads/{name}"), format!("refs/remotes/{name}")] {
        match repo.find_reference(&qualified) {
            Ok(reference) => {
                return reference
                    .peel_to_commit()
                    .map_err(|error| git_error(GitOperation::RevParse, error));
            }
            Err(error) if error.code() == ErrorCode::NotFound => {}
            Err(error) => return Err(git_error(GitOperation::RevParse, error)),
        }
    }
    Err(Error::git(
        GitOperation::RevParse,
        format!("`{name}` is neither a local nor a remote-tracking branch"),
    ))
}

/// Resolve one revision to a commit.
fn resolve_commit<'repo>(repo: &'repo Repository, rev: &str) -> Result<git2::Commit<'repo>> {
    repo.revparse_single(rev)
        .and_then(|object| object.peel_to_commit())
        .map_err(|error| git_error(GitOperation::RevParse, error))
}

/// Resolve one revision to a commit id, or `None`.
fn commit_id(repo: &Repository, rev: &str) -> Option<Oid> {
    resolve_commit(repo, rev).ok().map(|commit| commit.id())
}

/// A validated commit id from a libgit2 object id.
fn typed_commit_id(oid: Oid) -> Result<CommitId> {
    CommitId::new(oid.to_string())
}

/// The current commit.
fn head_commit<'repo>(repo: &'repo Repository) -> Result<git2::Commit<'repo>> {
    repo.head()
        .and_then(|head| head.peel_to_commit())
        .map_err(|error| git_error(GitOperation::Head, error))
}

/// Open the repository rooted at `root`.
fn open(root: &Path) -> Result<Repository> {
    if !root.is_dir() {
        return Err(Error::Process {
            detail: format!(
                "the working tree `{}` does not exist or is not a directory",
                root.display()
            ),
        });
    }
    Repository::open(root).map_err(|error| git_error(GitOperation::Other("git open"), error))
}

/// Canonicalize a path, falling back to the path itself when it cannot be resolved.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// A path from the raw bytes libgit2 reports (lossless on Unix).
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Hash one length-delimited part.
fn frame(hasher: &mut Sha256, part: &[u8]) {
    hasher.update((part.len() as u64).to_be_bytes());
    hasher.update(part);
}

/// The digest of `bytes`.
fn sha256_digest(bytes: &[u8]) -> Result<Digest> {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    digest_from_hasher(&hasher)
}

/// Finish a SHA-256 hasher as a validated digest.
fn digest_from_hasher(hasher: &Sha256) -> Result<Digest> {
    let mut digest = String::with_capacity(64);
    for byte in hasher.clone().finalize() {
        digest.push_str(&format!("{byte:02x}"));
    }
    Digest::new(digest)
}

/// Drop a trailing incomplete UTF-8 sequence left by slicing raw bytes at a cap.
fn trim_incomplete_utf8_tail(bytes: &mut Vec<u8>) {
    let len = bytes.len();
    let max_back = len.min(3);
    for back in 1..=max_back {
        let start = len - back;
        let b = bytes[start];
        if b < 0x80 {
            return;
        }
        if (b & 0xC0) != 0x80 {
            let expected = if (b & 0xE0) == 0xC0 {
                2
            } else if (b & 0xF0) == 0xE0 {
                3
            } else if (b & 0xF8) == 0xF0 {
                4
            } else {
                return;
            };
            if back < expected {
                bytes.truncate(start);
            }
            return;
        }
    }
}

/// Wrap a libgit2 error with the logical operation, never an environment or a credential.
fn git_error(operation: GitOperation, error: git2::Error) -> Error {
    Error::git(operation, error.message().to_owned())
}
