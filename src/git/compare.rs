//! Tree-to-tree comparison with explicit rename and submodule handling.

use git2::{DiffFindOptions, Patch, Repository};

use super::{Git, delta_path_bytes, git_error, open, path_from_bytes, resolve_commit};
use crate::error::Result;
use crate::types::{GitOperation, RelativePath, Revision};

/// How two trees are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct CompareOptions {
    renames: bool,
    submodules: bool,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl CompareOptions {
    /// Rename detection on, submodule changes reported: the behavior of
    /// [`Git::changed_files_between`].
    pub const fn new() -> Self {
        Self {
            renames: true,
            submodules: true,
        }
    }

    /// Whether a rename is collapsed into its new path (`false` is `--no-renames`: the old path
    /// is reported as deleted and the new path as added).
    pub const fn with_renames(mut self, renames: bool) -> Self {
        self.renames = renames;
        self
    }

    /// Whether a changed gitlink is reported (`false` is `--ignore-submodules=all`).
    pub const fn with_submodules(mut self, submodules: bool) -> Self {
        self.submodules = submodules;
        self
    }
}

/// File and line totals of a comparison (`git diff --numstat`, summed).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct NumStat {
    /// Changed files, binary ones included.
    pub files: u64,
    /// Lines added across text files.
    pub added: u64,
    /// Lines deleted across text files.
    pub deleted: u64,
}

impl Git {
    /// The paths changed from `base` to `head`; a `None` base compares against the empty tree.
    ///
    /// With renames off each side of a rename is reported; with renames on only the new path is.
    pub async fn changed_files_with(
        &self,
        base: Option<&Revision>,
        head: &Revision,
        options: CompareOptions,
    ) -> Result<Vec<RelativePath>> {
        let root = self.root.clone();
        let base = base.cloned();
        let head = head.clone();
        self.run(GitOperation::ChangedFilesBetween, move || {
            let repo = open(root.as_path())?;
            let diff = tree_diff(&repo, base.as_ref(), &head, options)?;
            let mut paths = Vec::new();
            for delta in diff.deltas() {
                if let Some(path) = delta_path_bytes(&delta) {
                    paths.push(RelativePath::new(path_from_bytes(path))?);
                }
            }
            Ok(paths)
        })
        .await
    }

    /// File and line totals from `base` to `head`; a `None` base compares against the empty
    /// tree. A binary file counts toward [`NumStat::files`] with no line changes.
    pub async fn numstat(
        &self,
        base: Option<&Revision>,
        head: &Revision,
        options: CompareOptions,
    ) -> Result<NumStat> {
        const OPERATION: GitOperation = GitOperation::Other("git diff --numstat");
        let root = self.root.clone();
        let base = base.cloned();
        let head = head.clone();
        self.run(OPERATION, move || {
            let repo = open(root.as_path())?;
            let diff = tree_diff(&repo, base.as_ref(), &head, options)?;
            let mut stat = NumStat::default();
            for index in 0..diff.deltas().len() {
                stat.files = stat.files.saturating_add(1);
                let Some(patch) =
                    Patch::from_diff(&diff, index).map_err(|error| git_error(OPERATION, error))?
                else {
                    continue;
                };
                if patch.delta().flags().is_binary() {
                    continue;
                }
                let (_, added, deleted) = patch
                    .line_stats()
                    .map_err(|error| git_error(OPERATION, error))?;
                stat.added = stat.added.saturating_add(added as u64);
                stat.deleted = stat.deleted.saturating_add(deleted as u64);
            }
            Ok(stat)
        })
        .await
    }
}

fn tree_diff<'repo>(
    repo: &'repo Repository,
    base: Option<&Revision>,
    head: &Revision,
    options: CompareOptions,
) -> Result<git2::Diff<'repo>> {
    let operation = GitOperation::ChangedFilesBetween;
    let base_tree = match base {
        Some(base) => Some(
            resolve_commit(repo, base.as_str())?
                .tree()
                .map_err(|error| git_error(operation, error))?,
        ),
        None => None,
    };
    let head_tree = resolve_commit(repo, head.as_str())?
        .tree()
        .map_err(|error| git_error(operation, error))?;
    let mut diff_options = git2::DiffOptions::new();
    diff_options.ignore_submodules(!options.submodules);
    let mut diff = repo
        .diff_tree_to_tree(
            base_tree.as_ref(),
            Some(&head_tree),
            Some(&mut diff_options),
        )
        .map_err(|error| git_error(operation, error))?;
    if options.renames {
        let mut find = DiffFindOptions::new();
        find.renames(true);
        diff.find_similar(Some(&mut find))
            .map_err(|error| git_error(operation, error))?;
    }
    Ok(diff)
}
