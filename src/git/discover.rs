//! Repository discovery from any directory inside a working tree, and the few synchronous queries a
//! synchronous caller needs.

use std::path::{Path, PathBuf};

use git2::Repository;

use super::{Git, canonical, git_error, open, path_from_bytes, resolve_commit, typed_commit_id};
use crate::error::{Error, Result};
use crate::types::{CommitId, GitCommonDirectory, GitOperation, RelativePath, RepoRoot, Revision};

/// Where a directory sits inside a working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Discovered {
    /// The working tree's root (canonical), as `git rev-parse --show-toplevel` reports it.
    pub root: RepoRoot,
    /// The directory relative to [`Discovered::root`], or `None` at the root itself
    /// (`git rev-parse --show-prefix` without its trailing `/`).
    pub prefix: Option<RelativePath>,
    /// The repository's common Git directory, shared by every linked worktree.
    pub common_dir: GitCommonDirectory,
}

impl Discovered {
    /// The main working tree: the parent of the common Git directory.
    ///
    /// For a linked worktree this is the checkout the worktree was added from; for the main
    /// working tree it is [`Discovered::root`].
    #[must_use]
    pub fn main_root(&self) -> PathBuf {
        let common = self.common_dir.as_path();
        common
            .parent()
            .map_or_else(|| common.to_path_buf(), Path::to_path_buf)
    }
}

impl Git {
    /// Find the working tree that contains `path`, searching upward like Git does.
    ///
    /// # Errors
    ///
    /// [`Error::Git`] when `path` is not inside a working tree (including a bare repository).
    pub async fn discover(path: &Path) -> Result<Discovered> {
        let path = path.to_path_buf();
        Self::new(RepoRoot::new(path.clone())?)
            .run(
                GitOperation::Other("git rev-parse --show-toplevel"),
                move || blocking::discover(&path),
            )
            .await
    }
}

/// Synchronous forms of a few read-only queries.
///
/// These block the calling thread on libgit2. They exist for synchronous callers (a CLI's startup
/// path, a configuration loader); an async caller uses the [`Git`] methods instead.
pub mod blocking {
    use super::*;

    /// [`Git::discover`] on the calling thread.
    ///
    /// # Errors
    ///
    /// As [`Git::discover`].
    pub fn discover(path: &Path) -> Result<Discovered> {
        const OPERATION: GitOperation = GitOperation::Other("git rev-parse --show-toplevel");
        let repo = Repository::discover(path).map_err(|error| git_error(OPERATION, error))?;
        let Some(workdir) = repo.workdir() else {
            return Err(Error::git(OPERATION, "the repository has no working tree"));
        };
        let root = canonical(workdir);
        let here = canonical(path);
        let prefix = match here.strip_prefix(&root) {
            Ok(rest) if rest.as_os_str().is_empty() => None,
            Ok(rest) => Some(RelativePath::new(rest)?),
            Err(_) => None,
        };
        Ok(Discovered {
            root: RepoRoot::new(root)?,
            prefix,
            common_dir: GitCommonDirectory::new(canonical(repo.commondir()))?,
        })
    }

    /// Whether `path` is in the index of the working tree at `root`
    /// (`git ls-files --error-unmatch`).
    ///
    /// # Errors
    ///
    /// [`Error::Git`] when `root` is not a working tree or its index cannot be read.
    pub fn is_tracked(root: &RepoRoot, path: &RelativePath) -> Result<bool> {
        let repo = open(root.as_path())?;
        tracked(&repo, path)
    }

    /// [`Git::rev_parse`] on the calling thread: the commit `rev` resolves to in the working tree
    /// at `root` (`git rev-parse --verify <rev>^{commit}`).
    ///
    /// # Errors
    ///
    /// [`Error::Git`] when `root` is not a working tree or `rev` does not resolve to a commit.
    pub fn rev_parse(root: &RepoRoot, rev: &Revision) -> Result<CommitId> {
        let repo = open(root.as_path())?;
        typed_commit_id(resolve_commit(&repo, rev.as_str())?.id())
    }

    /// The commit checked out at `root`, when `root` is a repository with a born `HEAD`.
    #[must_use]
    pub fn head(root: &Path) -> Option<CommitId> {
        let repo = Repository::open(root).ok()?;
        let commit = repo.head().ok()?.peel_to_commit().ok()?;
        typed_commit_id(commit.id()).ok()
    }

    /// Whether `path` names an index entry, or is a directory holding one.
    pub(in crate::git) fn tracked(repo: &Repository, path: &RelativePath) -> Result<bool> {
        let index = repo
            .index()
            .map_err(|error| git_error(GitOperation::Other("git ls-files"), error))?;
        let wanted = path.as_path();
        Ok(index.iter().any(|entry| {
            let entry = path_from_bytes(&entry.path);
            entry == wanted || entry.starts_with(wanted)
        }))
    }
}
