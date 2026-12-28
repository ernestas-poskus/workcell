//! Commit metadata, first-parent history, trees and blobs.

use git2::{ObjectType, Oid, Sort, TreeWalkMode, TreeWalkResult};

use super::{Git, git_error, open, path_from_bytes, resolve_commit, typed_commit_id};
use crate::error::{Error, Result};
use crate::types::{CommitId, GitOperation, ObjectId, RelativePath, Revision};

/// A commit's id and the first line of its message.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CommitSummary {
    /// The commit.
    pub id: CommitId,
    /// The subject: the message's first line, without its newline (`git log --format=%s`).
    pub subject: String,
}

/// A commit and its parents, first parent first (`git rev-list --parents`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CommitParents {
    /// The commit.
    pub id: CommitId,
    /// Its parents in order; empty for a root commit.
    pub parents: Vec<CommitId>,
}

/// What a tree entry names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TreeEntryKind {
    /// A file or a symlink.
    Blob,
    /// A submodule gitlink.
    Commit,
}

/// One non-tree entry of a recursive tree listing (`git ls-tree -r --full-tree`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TreeEntry {
    /// The full path from the tree root.
    pub path: RelativePath,
    /// The Git file mode, for example `0o100644`, `0o100755`, `0o120000` or `0o160000`.
    pub mode: u32,
    /// What the entry names.
    pub kind: TreeEntryKind,
    /// The named object.
    pub id: ObjectId,
}

impl Git {
    /// The commit `rev` resolves to and its subject line.
    pub async fn commit_summary(&self, rev: &Revision) -> Result<CommitSummary> {
        let root = self.root.clone();
        let rev = rev.clone();
        self.run(GitOperation::Other("git log -1"), move || {
            let repo = open(root.as_path())?;
            let commit = resolve_commit(&repo, rev.as_str())?;
            let message = String::from_utf8_lossy(commit.message_bytes());
            let subject = message.lines().next().unwrap_or("").trim_end().to_owned();
            Ok(CommitSummary {
                id: typed_commit_id(commit.id())?,
                subject,
            })
        })
        .await
    }

    /// The parents of the commit `rev` resolves to, first parent first.
    pub async fn commit_parents(&self, rev: &Revision) -> Result<Vec<CommitId>> {
        let root = self.root.clone();
        let rev = rev.clone();
        self.run(GitOperation::RevParse, move || {
            let repo = open(root.as_path())?;
            resolve_commit(&repo, rev.as_str())?
                .parent_ids()
                .map(typed_commit_id)
                .collect()
        })
        .await
    }

    /// The commits on `tip`'s first-parent chain that are not reachable from `base`, newest
    /// first, each with all of its parents (`git rev-list --first-parent --parents base..tip`).
    pub async fn first_parent_walk(
        &self,
        base: &Revision,
        tip: &Revision,
    ) -> Result<Vec<CommitParents>> {
        const OPERATION: GitOperation = GitOperation::Other("git rev-list --first-parent");
        let root = self.root.clone();
        let base = base.clone();
        let tip = tip.clone();
        self.run(OPERATION, move || {
            let repo = open(root.as_path())?;
            let base = resolve_commit(&repo, base.as_str())?.id();
            let tip = resolve_commit(&repo, tip.as_str())?.id();
            let mut walk = repo
                .revwalk()
                .map_err(|error| git_error(OPERATION, error))?;
            walk.set_sorting(Sort::TOPOLOGICAL)
                .and_then(|()| walk.simplify_first_parent())
                .and_then(|()| walk.push(tip))
                .and_then(|()| walk.hide(base))
                .map_err(|error| git_error(OPERATION, error))?;
            let mut commits = Vec::new();
            for oid in walk {
                let oid = oid.map_err(|error| git_error(OPERATION, error))?;
                let commit = repo
                    .find_commit(oid)
                    .map_err(|error| git_error(OPERATION, error))?;
                commits.push(CommitParents {
                    id: typed_commit_id(oid)?,
                    parents: commit
                        .parent_ids()
                        .map(typed_commit_id)
                        .collect::<Result<_>>()?,
                });
            }
            Ok(commits)
        })
        .await
    }

    /// Every blob and gitlink in the tree of `rev`, recursively, in Git's tree order.
    pub async fn tree_entries(&self, rev: &Revision) -> Result<Vec<TreeEntry>> {
        const OPERATION: GitOperation = GitOperation::Other("git ls-tree -r");
        let root = self.root.clone();
        let rev = rev.clone();
        self.run(OPERATION, move || {
            let repo = open(root.as_path())?;
            let tree = resolve_commit(&repo, rev.as_str())?
                .tree()
                .map_err(|error| git_error(OPERATION, error))?;
            let mut entries = Vec::new();
            let mut failure = None;
            tree.walk(TreeWalkMode::PreOrder, |parent, entry| {
                let kind = match entry.kind() {
                    Some(ObjectType::Blob) => TreeEntryKind::Blob,
                    Some(ObjectType::Commit) => TreeEntryKind::Commit,
                    _ => return TreeWalkResult::Ok,
                };
                let mut path = parent.as_bytes().to_vec();
                path.extend_from_slice(entry.name_bytes());
                let built = RelativePath::new(path_from_bytes(&path)).and_then(|path| {
                    Ok(TreeEntry {
                        path,
                        mode: u32::try_from(entry.filemode()).unwrap_or_default(),
                        kind,
                        id: ObjectId::new(entry.id().to_string())?,
                    })
                });
                match built {
                    Ok(entry) => {
                        entries.push(entry);
                        TreeWalkResult::Ok
                    }
                    Err(error) => {
                        failure = Some(error);
                        TreeWalkResult::Abort
                    }
                }
            })
            .map_err(|error| {
                failure
                    .take()
                    .unwrap_or_else(|| git_error(OPERATION, error))
            })?;
            match failure {
                Some(error) => Err(error),
                None => Ok(entries),
            }
        })
        .await
    }

    /// The content of each blob in `ids`, in order (`git cat-file --batch`).
    ///
    /// # Errors
    ///
    /// [`Error::Git`] when an id is missing or names something other than a blob.
    pub async fn read_blobs(&self, ids: &[ObjectId]) -> Result<Vec<Vec<u8>>> {
        const OPERATION: GitOperation = GitOperation::Other("git cat-file --batch");
        let root = self.root.clone();
        let ids = ids.to_vec();
        self.run(OPERATION, move || {
            let repo = open(root.as_path())?;
            ids.iter()
                .map(|id| {
                    let oid =
                        Oid::from_str(id.as_str()).map_err(|error| git_error(OPERATION, error))?;
                    let blob = repo.find_blob(oid).map_err(|error| {
                        if error.code() == git2::ErrorCode::NotFound {
                            Error::git(OPERATION, format!("`{id}` is not a blob"))
                        } else {
                            git_error(OPERATION, error)
                        }
                    })?;
                    Ok(blob.content().to_vec())
                })
                .collect()
        })
        .await
    }
}
