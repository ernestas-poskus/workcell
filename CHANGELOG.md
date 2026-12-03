# Changelog

## Unreleased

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
