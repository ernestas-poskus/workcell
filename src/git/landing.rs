//! Merging one resolved commit with an explicit message, and the merge state of a checkout.

use git2::{RepositoryState, ResetType, StatusOptions};

use super::{
    Git, committer_signature, git_error, head_commit, open, path_from_bytes, typed_commit_id,
};
use crate::error::{Error, Result};
use crate::types::{CommitId, GitOperation, RelativePath};

/// The result of [`Git::merge_commit_or_abort`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MergeOutcome {
    /// A merge commit was created; `HEAD` is now this commit.
    Merged(CommitId),
    /// The merge conflicted on these paths; the checkout was restored to its previous `HEAD`.
    Conflict(Vec<RelativePath>),
}

impl Git {
    /// Merge `commit` into the current branch with a merge commit carrying `message`, never
    /// fast-forwarding (`git merge --no-ff --no-edit -m <message> <commit>`).
    ///
    /// A conflicted merge is not left in progress: the conflicted paths are collected, then
    /// `HEAD`, the index and the working tree are restored and the merge state is cleared. No
    /// repository hook runs.
    ///
    /// # Errors
    ///
    /// [`Error::Path`] for a checkout with tracked changes or a merge already in progress, and a
    /// Git error for any other failure (after the checkout has been restored).
    pub async fn merge_commit_or_abort(
        &self,
        commit: &CommitId,
        message: &str,
    ) -> Result<MergeOutcome> {
        let root = self.root.clone();
        let commit = commit.clone();
        let message = message.to_owned();
        let env = self.env.clone();
        self.run(GitOperation::Merge, move || {
            let repo = open(root.as_path())?;
            if repo.state() != RepositoryState::Clean {
                return Err(Error::Path {
                    detail: "cannot merge: another operation is in progress".to_owned(),
                });
            }
            let mut options = StatusOptions::new();
            options.include_untracked(false).include_ignored(false);
            let dirty = repo
                .statuses(Some(&mut options))
                .map_err(|error| git_error(GitOperation::Merge, error))?
                .iter()
                .any(|entry| entry.status() != git2::Status::CURRENT);
            if dirty {
                return Err(Error::Path {
                    detail: format!("cannot merge `{commit}`: the checkout has tracked changes"),
                });
            }
            let head = head_commit(&repo)?;
            let restore = |repo: &git2::Repository| {
                let _ = repo.reset(head.as_object(), ResetType::Hard, None);
                let _ = repo.cleanup_state();
            };
            let target = git2::Oid::from_str(commit.as_str())
                .and_then(|oid| repo.find_commit(oid))
                .map_err(|error| git_error(GitOperation::Merge, error))?;
            let annotated = repo
                .find_annotated_commit(target.id())
                .map_err(|error| git_error(GitOperation::Merge, error))?;
            if let Err(error) = repo.merge(&[&annotated], None, None) {
                restore(&repo);
                return Err(git_error(GitOperation::Merge, error));
            }
            let result = (|| {
                let mut index = repo
                    .index()
                    .map_err(|error| git_error(GitOperation::Merge, error))?;
                if index.has_conflicts() {
                    let mut paths = std::collections::BTreeSet::new();
                    for conflict in index
                        .conflicts()
                        .map_err(|error| git_error(GitOperation::Merge, error))?
                    {
                        let conflict =
                            conflict.map_err(|error| git_error(GitOperation::Merge, error))?;
                        if let Some(entry) = conflict.our.or(conflict.their).or(conflict.ancestor) {
                            paths.insert(path_from_bytes(&entry.path));
                        }
                    }
                    let paths = paths
                        .into_iter()
                        .map(RelativePath::new)
                        .collect::<Result<Vec<_>>>()?;
                    return Ok(MergeOutcome::Conflict(paths));
                }
                let tree_id = index
                    .write_tree()
                    .map_err(|error| git_error(GitOperation::Merge, error))?;
                let tree = repo
                    .find_tree(tree_id)
                    .map_err(|error| git_error(GitOperation::Merge, error))?;
                let signature = committer_signature(&repo, &env)?;
                let merged = repo
                    .commit(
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
                Ok(MergeOutcome::Merged(typed_commit_id(merged)?))
            })();
            if !matches!(result, Ok(MergeOutcome::Merged(_))) {
                restore(&repo);
            }
            result
        })
        .await
    }

    /// Whether a merge is in progress (`MERGE_HEAD` exists).
    pub async fn merge_in_progress(&self) -> Result<bool> {
        let root = self.root.clone();
        self.run(GitOperation::Merge, move || {
            let repo = open(root.as_path())?;
            Ok(repo.state() == RepositoryState::Merge)
        })
        .await
    }
}
