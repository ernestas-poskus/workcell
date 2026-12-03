# Changelog

## 0.4.0

- Added `RepoSpec::prepare_with` and `PrepareOptions`: start from any revision (`with_base`),
  use a caller-named branch (`with_branch`), skip the fetch (`PrepareOptions::local`), and keep
  the integration checkout where it is (`with_advance_root(false)`).
- A remote base ahead of a dirty integration checkout no longer hard-resets it; the worktree
  starts from the remote base and the checkout is left alone.
- Added `RepoSpec::links` (`SiblingLink`) and `RepoSpec::ensure_links`: symlinks in the worktree
  root so `../<sibling>` paths, such as path dependencies, resolve from every worktree. A label
  that names a link is refused. **Breaking:** `RepoSpec` has a new field.
- Added `Git::merge_or_abort`, which restores the checkout when a merge cannot complete.
- Two worktrees with the same directory name in different roots no longer collide on their
  administrative directory.
- `gc` now matches an absolute worktree root behind a symlink (for example macOS `/var`).
- `BranchName` refuses a name starting with `-`.
- `Error` is `#[non_exhaustive]`. **Breaking** for exhaustive matches.
- Corrected the crate docs: Git runs in-process through libgit2.

## 0.3.0

- Added the `types` module of validated primitives (`RepoRoot`, `RelativePath`,
  `BranchName`, `CommitId`, `Argv`, `Env`, `Timeout`, `ByteLimit`, and related types).
- `Git::diff` now takes `ByteLimit` and returns `CommitId`, `RevisionRange`,
  `RelativePath`, and `ByteSize`-typed diff fields.
- `ProcessSpec`/`Outcome`, `Check`/`Verification`, `InstructionSpec`/`InstructionFile`/`Bundle`,
  `ArgvTemplate`/`EnvPolicy`, `RepoSpec`/`Worktree`, and `GcPolicy`/`GcEntry` use the typed
  primitives.
- `Git` takes and returns the typed primitives for every operation: `new(RepoRoot)`,
  `with_env(Env)`, `root() -> &RepoRoot`, branch/reference/remote/revision/commit/digest/path
  arguments and results, and `GitOperation` labels in `run`/`git_error`.
- `Error::Git` now carries a typed `GitOperation` instead of a free-form command string.
- Removed the unused `fs` module and `Git::config_get`.
- Confirmed production Git operations remain in-process through `git2`; the only Git child
  processes are deliberate test/example fixtures and negative controls.
