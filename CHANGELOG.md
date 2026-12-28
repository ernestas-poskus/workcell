# Changelog

## Unreleased

- **Breaking:** `WorktreeEntry` is `#[non_exhaustive]` and gains `head`, `locked` and `prunable`.
- `Git::discover` (and `git::blocking::discover`) finds the working tree containing any
  directory, with its prefix and common Git directory (`Discovered::main_root` for the main
  checkout). `blocking::is_tracked`, `blocking::rev_parse` and `blocking::head` serve synchronous
  callers.
- `Git::status_entries` reports each changed path with its staged and unstaged `ChangeKind`,
  untracked files one by one and no rename detection.
- `Git::is_ignored`, `Git::is_tracked`, `Git::index_entries`, `Git::stage_paths` (exact paths,
  deletions included) and `Git::checkout_index_paths` (`git checkout -- <paths>`).
- `Git::changed_files_with` and `Git::numstat` compare two trees (or the empty tree) with
  `CompareOptions` for rename detection and submodule changes.
- `Git::merge_commit_or_abort` merges one commit with an explicit message and never
  fast-forwards; a conflict restores the checkout and is returned as `MergeOutcome::Conflict`.
  `Git::merge_in_progress` reports a pending merge.
- `Git::commit_summary`, `Git::commit_parents`, `Git::first_parent_walk`, `Git::tree_entries` and
  `Git::read_blobs` read commits, first-parent history, trees and blob bytes. `ObjectId` names any
  Git object.

- `RepoSpec::remove_checked` (and `remove_path`, for a bare path and branch) removes a worktree and its branch and returns a `Removal` saying what
  existed, instead of swallowing every error as `remove` does. A path Git does not list is refused.
- `Git::default_branch` and `RepoSpec::detect_base_branch` find the default branch: the target of
  `refs/remotes/<remote>/HEAD`, else a local `main`, else a local `master`. Nothing is fetched.
- `Git::conflicted_paths` lists the paths with unresolved index conflicts.
- `RepoSpec::rebase_path` rebases a worktree's branch onto the base inside the worktree and returns
  a `Rebase`, so a caller can verify before landing.
- `RepoSpec::land` rebases a worktree's branch onto the base inside the worktree, then
  fast-forwards the integration checkout to the rebased head. A conflict aborts the rebase and is
  returned as `Landing::Conflict` with the conflicted paths; the base and branch are untouched.

- **Security:** `RepoSpec::prepare`/`prepare_with`/`remote_base` resolve the remote base as
  `refs/remotes/<remote>/<base>`. The short `<remote>/<base>` resolved a local branch with that
  spelling first, so a planted `refs/heads/origin/main` became the base of every new worktree and
  the integration checkout was fast-forwarded to it. The fast-forward now moves to the commit that
  was already resolved and checked (`Git::merge_ff_only_to`, new).
- **Security:** `Git::merge`, `merge_or_abort` and `merge_ff_only` resolve their branch as
  `refs/heads/<name>`, else `refs/remotes/<name>`, never through Git's DWIM lookup, where a tag
  with the same name wins over the branch.
- **Security:** `gc` checks merge state on `refs/heads/<branch>` and `refs/heads/<base>`. A tag
  named like the base made unmerged work look merged, and gc deleted it. The integration checkout
  is never a gc candidate, even when the worktree root contains it.
- **Security:** a run log path that is a symlink is refused (`O_NOFOLLOW`). Otherwise a child
  that can write the log directory could redirect the next run's output into another file.
- **Security:** an instruction file is opened non-blocking and without following a final
  symlink, then checked on the open handle, so a FIFO swapped in after the check can no longer
  hang the loader.
- `Git::diff` keeps at most the cap of patch bytes in memory and counts the rest;
  `truncated_from` reports the full size.
- Userinfo embedded in a remote URL is percent-decoded before it is sent.
- A credential helper request carries the path only when `credential.useHttpPath` is set (or for
  non-HTTP schemes), as Git does; it was always sent.
- **Security:** a `credential.<url>.helper` now matches the fetch URL as Git does (scheme, host
  label by label with `*` wildcards, port, user, and whole path segments). It previously matched
  by text prefix or substring, so a helper scoped to `https://example.com` also answered for
  `https://example.com.attacker.test`.
- **Security:** a credential-helper request is refused when a field carries a newline or NUL.
- **Security:** a fetch offers each credential source (ssh-agent, each default key, the helper
  chain) at most once, with a cap and the fetch deadline as backstops. A rejected agent key
  previously made libgit2 ask again forever.
- **Security:** a credential helper runs in its own process group; its output is read with a cap
  on a separate thread, and the group is killed at the timeout, so a helper whose child keeps
  stdout open can no longer hold a fetch.
- **Behaviour:** `Git::worktree_remove` refuses (`Error::Path`) a path that Git does not list,
  unless the path is empty or its `.git` file points into this repository's `worktrees/`. It
  previously removed any directory it was given, the integration checkout included. A missing
  path is still not an error.
- `Git::worktree_config_digest` and `Git::local_config_digest` refuse a `config.worktree` that is
  not a regular file or is larger than 1 MiB (for example a symlink to `/dev/zero`).
- `process::capture` creates its throwaway log exclusively, with mode `0600`, under a name that is
  never reused, and removes it when the program cannot start. A new run log is created with
  mode `0600`.
- `launch::render_argument` substitutes in one pass: a value that spells `{other}` stays literal.
- The two-stage kill no longer sends `SIGKILL`, or reports one, when the group exited during the
  grace period.
- Removed the unused `serde` and `serde_json` dependencies.
- `RelativePath` now refuses a NUL byte (as its documentation said) and an interior `.` segment
  such as `a/./b`, which `Path::components` had normalised away.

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
