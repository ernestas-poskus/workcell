//! Per-path status, the index, and path-scoped staging and checkout.

use git2::{Status, StatusOptions};

use super::{Git, discover::blocking, git_error, open, path_from_bytes};
use crate::error::Result;
use crate::types::{GitOperation, ObjectId, RelativePath};

/// How one side of a status entry changed a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChangeKind {
    /// The path is new on this side.
    Added,
    /// The path's content or mode changed.
    Modified,
    /// The path was removed on this side.
    Deleted,
    /// The path changed between a file, a symlink, and a submodule.
    TypeChanged,
    /// The path was renamed (reported only when rename detection is on).
    Renamed,
}

/// One path from `git status --porcelain --untracked-files=all --no-renames`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StatusEntry {
    /// The path, relative to the working tree root.
    pub path: RelativePath,
    /// The change between `HEAD` and the index (porcelain column one).
    pub staged: Option<ChangeKind>,
    /// The change between the index and the working tree (porcelain column two).
    pub unstaged: Option<ChangeKind>,
    /// The path is untracked and not ignored (porcelain `??`).
    pub untracked: bool,
    /// The path has an unresolved conflict in the index.
    pub conflicted: bool,
}

/// One stage-zero index entry (`git ls-files --cached --stage`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndexEntry {
    /// The path, relative to the working tree root.
    pub path: RelativePath,
    /// The Git file mode, for example `0o100644`, `0o120000` or `0o160000`.
    pub mode: u32,
    /// The staged object.
    pub id: ObjectId,
}

impl Git {
    /// Every changed path with its staged and unstaged kind, untracked files listed one by one.
    ///
    /// Rename detection is off, so a rename is reported as a deletion and an addition. Ignored
    /// files are not reported.
    pub async fn status_entries(&self) -> Result<Vec<StatusEntry>> {
        let root = self.root.clone();
        self.run(GitOperation::Status, move || {
            let repo = open(root.as_path())?;
            let mut options = StatusOptions::new();
            options
                .include_untracked(true)
                .recurse_untracked_dirs(true)
                .include_ignored(false)
                .renames_head_to_index(false)
                .renames_index_to_workdir(false);
            let statuses = repo
                .statuses(Some(&mut options))
                .map_err(|error| git_error(GitOperation::Status, error))?;
            let mut entries = Vec::new();
            for entry in statuses.iter() {
                let status = entry.status();
                if status == Status::CURRENT || status.contains(Status::IGNORED) {
                    continue;
                }
                entries.push(StatusEntry {
                    path: RelativePath::new(path_from_bytes(entry.path_bytes()))?,
                    staged: staged_kind(status),
                    unstaged: unstaged_kind(status),
                    untracked: status.contains(Status::WT_NEW),
                    conflicted: status.contains(Status::CONFLICTED),
                });
            }
            Ok(entries)
        })
        .await
    }

    /// Whether `path` is ignored by `.gitignore`, `.git/info/exclude` or `core.excludesFile`
    /// (`git check-ignore -q`).
    pub async fn is_ignored(&self, path: &RelativePath) -> Result<bool> {
        let root = self.root.clone();
        let path = path.clone();
        self.run(GitOperation::Other("git check-ignore"), move || {
            let repo = open(root.as_path())?;
            repo.is_path_ignored(path.as_path())
                .map_err(|error| git_error(GitOperation::Other("git check-ignore"), error))
        })
        .await
    }

    /// Whether `path` is in the index, or is a directory holding an index entry
    /// (`git ls-files --error-unmatch`).
    pub async fn is_tracked(&self, path: &RelativePath) -> Result<bool> {
        let root = self.root.clone();
        let path = path.clone();
        self.run(GitOperation::Other("git ls-files"), move || {
            let repo = open(root.as_path())?;
            blocking::tracked(&repo, &path)
        })
        .await
    }

    /// Every stage-zero index entry, in index (path) order.
    pub async fn index_entries(&self) -> Result<Vec<IndexEntry>> {
        let root = self.root.clone();
        self.run(GitOperation::Other("git ls-files --stage"), move || {
            let repo = open(root.as_path())?;
            let index = repo
                .index()
                .map_err(|error| git_error(GitOperation::Other("git ls-files --stage"), error))?;
            let mut entries = Vec::new();
            for entry in index.iter() {
                // Stage bits live in the flags; a conflicted path has no stage-zero entry.
                if (entry.flags >> 12) & 0x3 != 0 {
                    continue;
                }
                entries.push(IndexEntry {
                    path: RelativePath::new(path_from_bytes(&entry.path))?,
                    mode: entry.mode,
                    id: ObjectId::new(entry.id.to_string())?,
                });
            }
            Ok(entries)
        })
        .await
    }

    /// Stage exactly `paths` (`git add --literal-pathspecs -- <paths>`).
    ///
    /// A path present in the working tree is added; a tracked path missing from it is removed
    /// from the index. Nothing else in the index changes, and no path is expanded as a pattern.
    pub async fn stage_paths(&self, paths: &[RelativePath]) -> Result<()> {
        let root = self.root.clone();
        let paths = paths.to_vec();
        self.run(GitOperation::Other("git add"), move || {
            let repo = open(root.as_path())?;
            let mut index = repo
                .index()
                .map_err(|error| git_error(GitOperation::Other("git add"), error))?;
            for path in &paths {
                let on_disk = root.as_path().join(path.as_path());
                let result = if std::fs::symlink_metadata(&on_disk).is_ok() {
                    index.add_path(path.as_path())
                } else {
                    index.remove_path(path.as_path())
                };
                result.map_err(|error| git_error(GitOperation::Other("git add"), error))?;
            }
            index
                .write()
                .map_err(|error| git_error(GitOperation::Other("git add"), error))
        })
        .await
    }

    /// Restore `paths` (files or directories) in the working tree from the index
    /// (`git checkout -- <paths>`).
    ///
    /// Local changes to those paths are overwritten; untracked files are left alone.
    pub async fn checkout_index_paths(&self, paths: &[RelativePath]) -> Result<()> {
        let root = self.root.clone();
        let paths = paths.to_vec();
        self.run(GitOperation::Other("git checkout --"), move || {
            let repo = open(root.as_path())?;
            let mut checkout = git2::build::CheckoutBuilder::new();
            checkout.force().disable_pathspec_match(false);
            for path in &paths {
                checkout.path(path.as_path());
            }
            repo.checkout_index(None, Some(&mut checkout))
                .map_err(|error| git_error(GitOperation::Other("git checkout --"), error))
        })
        .await
    }
}

fn staged_kind(status: Status) -> Option<ChangeKind> {
    if status.contains(Status::INDEX_NEW) {
        Some(ChangeKind::Added)
    } else if status.contains(Status::INDEX_DELETED) {
        Some(ChangeKind::Deleted)
    } else if status.contains(Status::INDEX_TYPECHANGE) {
        Some(ChangeKind::TypeChanged)
    } else if status.contains(Status::INDEX_RENAMED) {
        Some(ChangeKind::Renamed)
    } else if status.contains(Status::INDEX_MODIFIED) {
        Some(ChangeKind::Modified)
    } else {
        None
    }
}

fn unstaged_kind(status: Status) -> Option<ChangeKind> {
    if status.contains(Status::WT_DELETED) {
        Some(ChangeKind::Deleted)
    } else if status.contains(Status::WT_TYPECHANGE) {
        Some(ChangeKind::TypeChanged)
    } else if status.contains(Status::WT_RENAMED) {
        Some(ChangeKind::Renamed)
    } else if status.contains(Status::WT_MODIFIED) {
        Some(ChangeKind::Modified)
    } else {
        None
    }
}
