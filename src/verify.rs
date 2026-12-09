//! Generic verification of a checkout: run declared commands and collect their checks.
//!
//! A caller decides *what* must hold (which commands, whether the tree must have changed, which
//! files the work declared); this module owns the mechanics that are the same every time: one
//! bounded, timed child per command, a machine-readable [`Check`] per command, and the bounded
//! output tail kept for evidence. It also carries the porcelain-status parser the tree-change
//! decision needs.
//!
//! Nothing here runs a shell: a command is an argv array, and the child environment is the
//! caller's scrubbed map ([`crate::launch::EnvPolicy`] decides it). The caller wraps the argv
//! directly in the checkout, with the caller responsible for any boundary; this
//! module only spawns it through [`crate::process`], so capture and timeout are bounded for every
//! command alike.

use std::time::Instant;

use crate::process;
use crate::types::{
    AbsolutePath, Argv, ByteLimit, CheckId, CheckName, DurationMillis, Env, ExitCode, RelativePath,
    Timeout,
};

/// One check's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// The check, as a reader recognizes it.
    pub name: CheckName,
    /// Whether it passed.
    pub ok: bool,
    /// What happened, with the failing output when it failed.
    pub detail: String,
    /// Wall-clock milliseconds spent running this command (zero for synthetic checks).
    pub duration_ms: DurationMillis,
    /// Process exit code; absent for timeout, signal, or failure to start.
    pub exit: Option<ExitCode>,
    /// Whether the deadline expired.
    pub timed_out: bool,
    /// Captured stdout followed by stderr, bounded for persistence.
    pub output: String,
    /// A configured command rather than a synthetic repository check.
    pub is_command: bool,
    /// The caller's configured name for a command, when one was assigned.
    pub logical_id: Option<CheckId>,
}

impl Default for Check {
    fn default() -> Self {
        Self {
            name: CheckName::synthetic(String::new()),
            ok: false,
            detail: String::new(),
            duration_ms: DurationMillis::default(),
            exit: None,
            timed_out: false,
            output: String::new(),
            is_command: false,
            logical_id: None,
        }
    }
}

/// The verification result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verification {
    /// Whether every required check passed.
    pub ok: bool,
    /// The checks, in the order they ran.
    pub checks: Vec<Check>,
    /// The caller's advisory warning line, when there is one.
    pub warning: Option<String>,
    /// The changed paths the caller's tree comparison reported.
    pub changed_paths: Vec<RelativePath>,
}

impl Verification {
    /// Total command time, saturating rather than overflowing for synthetic inputs.
    #[must_use]
    pub fn total_duration_ms(&self) -> u64 {
        self.checks
            .iter()
            .filter(|check| check.is_command)
            .fold(0_u64, |sum, check| {
                sum.saturating_add(check.duration_ms.get())
            })
    }

    /// The one-line rendering of every check and its status.
    #[must_use]
    pub fn summary_line(&self) -> String {
        self.checks
            .iter()
            .map(|check| {
                let status = if check.ok { "ok" } else { "FAILED" };
                format!("`{}` {status}", check.name)
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// The failing checks.
    #[must_use]
    pub fn failed_checks(&self) -> Vec<&Check> {
        self.checks.iter().filter(|check| !check.ok).collect()
    }
}

/// Run one declared command with bounded capture and a timeout.
///
/// The argv must already be substituted and, when the command must run behind a boundary,
/// already wrapped. An empty argv is a failed check rather than an error: it means the caller's
/// configuration declared an empty command, and the record must say so.
pub async fn run_command(
    argv: &Argv,
    root: &AbsolutePath,
    env: &Env,
    timeout: Timeout,
    output_tail: ByteLimit,
    logical_id: Option<CheckId>,
) -> Check {
    let mut check = Check {
        name: CheckName::synthetic(argv.to_strings().join(" ")),
        is_command: true,
        logical_id,
        ..Check::default()
    };
    if argv.is_empty() {
        check.name = CheckName::synthetic("(empty command)");
        check.detail = "an empty command was declared".to_owned();
        return check;
    }
    let started = Instant::now();
    let outcome = match process::capture(argv.clone(), root.clone(), env.clone(), timeout).await {
        Ok(outcome) => outcome,
        Err(error) => {
            check.duration_ms = DurationMillis::from_duration(started.elapsed());
            check.detail = format!("could not start: {error}");
            return check;
        }
    };
    check.duration_ms = DurationMillis::from_duration(started.elapsed());
    let combined = combine_streams(&outcome.stdout, &outcome.stderr);
    check.output = tail_bounded(&combined, output_tail.get());
    if outcome.timed_out {
        check.timed_out = true;
        let duration = timeout.as_duration();
        check.detail = if duration.as_secs() == 0 && duration.as_millis() > 0 {
            format!("timed out after {}ms", duration.as_millis())
        } else {
            format!("timed out after {}s", duration.as_secs())
        };
        return check;
    }
    check.exit = outcome.exit_code;
    check.ok = outcome.exit_code == Some(ExitCode::new(0));
    check.detail = if check.ok {
        "exit 0".to_owned()
    } else {
        let code = check
            .exit
            .map_or_else(|| "signal".to_owned(), |code| code.to_string());
        let tail = tail_characters(&combined, output_tail.get());
        if tail.is_empty() {
            format!("exit {code}")
        } else {
            format!("exit {code}\n{tail}")
        }
    };
    check
}

/// Join stdout and stderr without introducing blank lines when either stream is empty.
fn combine_streams(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (false, false) => {
            if stdout.ends_with('\n') {
                format!("{stdout}{stderr}")
            } else {
                format!("{stdout}\n{stderr}")
            }
        }
    }
}

/// The last at most `max` bytes, starting at a UTF-8 character boundary.
#[must_use]
pub fn tail_bounded(text: &str, max: usize) -> String {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

/// The last at most `max` characters, trimmed at both ends.
#[must_use]
pub fn tail_characters(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let start = text
        .char_indices()
        .rev()
        .nth(max - 1)
        .map_or(0, |(index, _)| index);
    text[start..].trim().to_owned()
}

/// The changed paths in a porcelain v1 status.
///
/// A rename is two paths on one line (`R  old -> new`); the new path is what changed. A quoted
/// path (a name with non-ASCII bytes) is unquoted rather than dropped. A status path that is not a
/// usable relative path is skipped: a changed path the caller cannot name safely is not a path the
/// caller can act on.
#[must_use]
pub fn parse_status(status: &str) -> Vec<RelativePath> {
    status
        .lines()
        .filter_map(|line| {
            let bytes = line.as_bytes();
            if bytes.len() <= 3 || bytes[2] != b' ' {
                return None;
            }
            let path = line.get(3..)?;
            let is_rename_or_copy =
                matches!(bytes[0], b'R' | b'C') || matches!(bytes[1], b'R' | b'C');
            let path = if is_rename_or_copy {
                split_rename_target(path)
            } else {
                path
            };
            let unquoted = unquote_git_path(path)?;
            RelativePath::new(unquoted).ok()
        })
        .collect()
}

/// Extract the destination path from a porcelain v1 rename/copy entry (`old -> new`),
/// ignoring ` -> ` sequences that occur inside a quoted filename.
fn split_rename_target(entry: &str) -> &str {
    let bytes = entry.as_bytes();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
            i += 1;
        } else if b == b'"' {
            in_quotes = true;
            i += 1;
        } else if entry[i..].starts_with(" -> ") {
            return &entry[i + 4..];
        } else {
            i += 1;
        }
    }
    entry
}

/// Unquote a Git porcelain v1 C-quoted path (decoding `\\`, `\"`, standard escapes, and `\ooo` octal bytes).
fn unquote_git_path(raw: &str) -> Option<String> {
    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return Some(raw.to_owned());
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 1;
            let esc = *bytes.get(i)?;
            match esc {
                b'\\' => out.push(b'\\'),
                b'"' => out.push(b'"'),
                b'a' => out.push(0x07),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0c),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'v' => out.push(0x0b),
                b'0'..=b'3' => {
                    let b1 = *bytes.get(i + 1)?;
                    let b2 = *bytes.get(i + 2)?;
                    if !matches!(b1, b'0'..=b'7') || !matches!(b2, b'0'..=b'7') {
                        return None;
                    }
                    let val = ((esc - b'0') << 6) | ((b1 - b'0') << 3) | (b2 - b'0');
                    out.push(val);
                    i += 2;
                }
                other => out.push(other),
            }
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(values: &[&str]) -> Argv {
        Argv::new(values.iter().copied()).expect("argv")
    }

    fn root() -> AbsolutePath {
        AbsolutePath::new(std::env::current_dir().expect("cwd")).expect("absolute cwd")
    }

    fn env() -> Env {
        Env::empty()
    }

    #[test]
    fn an_empty_command_is_a_failed_check_not_a_panic() {
        let check = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(run_command(
                &Argv::default(),
                &root(),
                &env(),
                Timeout::new(std::time::Duration::from_secs(1)),
                ByteLimit::new(100),
                Some(CheckId::new("lint").expect("id")),
            ));
        assert!(!check.ok);
        assert!(check.is_command);
        assert_eq!(check.name.as_str(), "(empty command)");
        assert_eq!(check.detail, "an empty command was declared");
        assert_eq!(check.logical_id.as_ref().map(CheckId::as_str), Some("lint"));
    }

    #[test]
    fn a_missing_program_is_a_failed_check_with_the_reason() {
        let check = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(run_command(
                &argv(&["/definitely/not/a/program"]),
                &root(),
                &env(),
                Timeout::new(std::time::Duration::from_secs(1)),
                ByteLimit::new(100),
                None,
            ));
        assert!(!check.ok);
        assert!(
            check.detail.starts_with("could not start:"),
            "{}",
            check.detail
        );
    }

    #[test]
    fn tail_bounded_starts_at_a_character_boundary() {
        let text = "αβγδε";
        assert_eq!(tail_bounded(text, 4), "δε");
        assert_eq!(tail_bounded("short", 100), "short");
    }

    #[test]
    fn tail_characters_counts_characters_not_bytes() {
        assert_eq!(tail_characters("αβγδε", 3), "γδε");
        assert_eq!(tail_characters("short\n", 100), "short");
    }

    #[test]
    fn a_rename_reports_the_new_path_and_a_quoted_path_is_unquoted() {
        let status = " M src/lib.rs\nR  old/name.rs -> new/name.rs\n?? \"spaced name.rs\"\n";
        let paths: Vec<String> = parse_status(status)
            .iter()
            .map(RelativePath::to_string)
            .collect();
        assert_eq!(paths, vec!["src/lib.rs", "new/name.rs", "spaced name.rs"]);
    }

    #[test]
    fn a_short_or_empty_status_line_is_ignored() {
        assert_eq!(parse_status(""), Vec::<RelativePath>::new());
        assert_eq!(parse_status(" M\n"), Vec::<RelativePath>::new());
    }

    fn run(argv_values: &[&str], timeout_ms: u64, tail: usize) -> Check {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(run_command(
                &argv(argv_values),
                &root(),
                &env(),
                Timeout::new(std::time::Duration::from_millis(timeout_ms)),
                ByteLimit::new(tail),
                None,
            ))
    }

    #[test]
    fn a_passing_command_is_ok_with_its_output() {
        let check = run(&["/bin/sh", "-c", "echo out; echo err >&2"], 10_000, 1024);
        assert!(check.ok, "{check:?}");
        assert!(check.is_command);
        assert_eq!(check.exit, Some(ExitCode::new(0)));
        assert_eq!(check.detail, "exit 0");
        assert_eq!(check.name.as_str(), "/bin/sh -c echo out; echo err >&2");
        assert!(check.output.contains("out\n"), "{}", check.output);
        assert!(check.output.contains("err\n"), "{}", check.output);
    }

    #[test]
    fn a_failing_command_reports_its_code_and_a_bounded_tail() {
        let check = run(
            &[
                "/bin/sh",
                "-c",
                "head -c 5000 /dev/zero | tr '\\0' x; echo LAST; exit 3",
            ],
            10_000,
            64,
        );
        assert!(!check.ok);
        assert_eq!(check.exit, Some(ExitCode::new(3)));
        assert!(check.detail.starts_with("exit 3\n"), "{}", check.detail);
        assert!(check.detail.contains("LAST"), "{}", check.detail);
        assert!(check.output.len() <= 64, "{}", check.output.len());
        assert!(check.output.contains("LAST"), "{}", check.output);
    }

    #[test]
    fn a_command_past_its_deadline_is_a_timed_out_failure() {
        let check = run(&["/bin/sleep", "30"], 200, 1024);
        assert!(!check.ok);
        assert!(check.timed_out);
        assert_eq!(check.exit, None);
        assert!(check.detail.starts_with("timed out"), "{}", check.detail);
    }

    #[test]
    fn a_verification_summarises_and_totals_only_commands() {
        let command = Check {
            name: CheckName::synthetic("cargo test"),
            ok: false,
            duration_ms: DurationMillis::new(u64::MAX),
            is_command: true,
            ..Check::default()
        };
        let other = Check {
            name: CheckName::synthetic("tree changed"),
            ok: true,
            duration_ms: DurationMillis::new(5),
            ..Check::default()
        };
        let verification = Verification {
            ok: false,
            checks: vec![command.clone(), other, command],
            warning: None,
            changed_paths: Vec::new(),
        };
        assert_eq!(verification.total_duration_ms(), u64::MAX);
        assert_eq!(
            verification.summary_line(),
            "`cargo test` FAILED; `tree changed` ok; `cargo test` FAILED"
        );
        assert_eq!(verification.failed_checks().len(), 2);
    }

    #[test]
    fn a_status_path_that_is_not_relative_is_skipped() {
        let status = "?? ../escape\n M /abs\n M ok.rs\n";
        let paths: Vec<String> = parse_status(status)
            .iter()
            .map(RelativePath::to_string)
            .collect();
        assert_eq!(paths, vec!["ok.rs"]);
    }

    #[test]
    fn tails_of_zero_keep_nothing() {
        assert_eq!(tail_bounded("abc", 0), "");
        assert_eq!(tail_characters("abc", 0), "");
    }

    #[test]
    fn tail_characters_trims_both_ends_for_short_and_long_text() {
        assert_eq!(tail_characters("  short\n", 100), "short");
        assert_eq!(tail_characters("prefix  tail\n\n", 8), "tail");
    }

    #[test]
    fn parse_status_handles_multibyte_malformed_lines_and_arrow_filenames() {
        // Multi-byte UTF-8 across byte index 3 must not panic.
        assert_eq!(parse_status("🦀a\néabc\n"), Vec::<RelativePath>::new());
        // A regular file containing ` -> ` is not treated as a rename.
        let status = "?? a -> b.txt\nC  src.rs -> dst.rs\n";
        let paths: Vec<String> = parse_status(status)
            .iter()
            .map(RelativePath::to_string)
            .collect();
        assert_eq!(paths, vec!["a -> b.txt", "dst.rs"]);
    }

    #[test]
    fn a_timed_out_command_keeps_captured_output_and_reports_subsecond_timeout() {
        let check = run(
            &["/bin/sh", "-c", "echo before-timeout; /bin/sleep 30"],
            500,
            1024,
        );
        assert!(!check.ok);
        assert!(check.timed_out);
        assert_eq!(check.detail, "timed out after 500ms");
        assert!(check.output.contains("before-timeout"), "{}", check.output);
    }

    #[test]
    fn a_silent_command_has_empty_output_and_clean_failure_detail() {
        let ok = run(&["/bin/sh", "-c", "exit 0"], 5_000, 1024);
        assert!(ok.ok);
        assert_eq!(ok.output, "");

        let fail = run(&["/bin/sh", "-c", "exit 7"], 5_000, 1024);
        assert!(!fail.ok);
        assert_eq!(fail.output, "");
        assert_eq!(fail.detail, "exit 7");
    }

    #[test]
    fn parse_status_unquotes_git_octal_and_quoted_arrow_renames() {
        let status = "?? \"caf\\303\\251.txt\"\nR  \"old -> a.txt\" -> \"new -> \\\"b\\\".txt\"\n";
        let paths: Vec<String> = parse_status(status)
            .iter()
            .map(RelativePath::to_string)
            .collect();
        assert_eq!(paths, vec!["café.txt", "new -> \"b\".txt"]);
    }
}
