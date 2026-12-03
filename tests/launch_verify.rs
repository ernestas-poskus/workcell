//! A rendered template and a scrubbed environment, run end to end through the process layer and
//! the verification runner.

use std::collections::BTreeMap;
use std::time::Duration;

use workcell::launch::{ArgvTemplate, EnvPolicy};
use workcell::process::{self, ProcessSpec};
use workcell::types::{
    AbsolutePath, Argv, ByteLimit, CheckId, Env, EnvName, ExitCode, LogPath, Timeout,
};
use workcell::verify;

fn caller_env() -> Env {
    Env::new([
        ("PATH", "/usr/bin:/bin"),
        ("VISIBLE", "yes"),
        ("SERVICE_TOKEN", "t0ken"),
        ("aws_secret_access_key", "s3cret"),
        ("TRACKER_URL", "https://tracker.invalid"),
        ("DROP_ME", "x"),
    ])
    .expect("env")
}

fn policy() -> EnvPolicy {
    EnvPolicy::new()
        .deny_exact(EnvName::new("DROP_ME").expect("name"))
        .deny_suffix("_token")
        .deny_contains("SECRET")
        .deny_prefix("tracker_")
}

#[tokio::test]
async fn a_child_sees_only_the_scrubbed_environment() {
    let dir = tempfile::tempdir().expect("tempdir");
    let env = policy().scrub(caller_env());
    let outcome = process::capture(
        Argv::new(["/usr/bin/env"]).expect("argv"),
        AbsolutePath::new(dir.path()).expect("cwd"),
        env,
        Timeout::new(Duration::from_secs(10)),
    )
    .await
    .expect("capture");
    assert!(outcome.succeeded(), "{outcome:?}");
    let mut seen: Vec<&str> = outcome
        .stdout
        .lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name))
        .collect();
    seen.sort_unstable();
    assert_eq!(seen, vec!["PATH", "VISIBLE"], "{}", outcome.stdout);
}

#[tokio::test]
async fn a_rendered_value_stays_one_argument_and_is_not_re_expanded() {
    let dir = tempfile::tempdir().expect("tempdir");
    let template = ArgvTemplate::new(
        Argv::new([
            "/bin/sh",
            "-c",
            "printf '%s|' \"$@\"",
            "sh",
            "--prompt={prompt}",
            "{label}",
        ])
        .expect("template"),
    );
    let values = BTreeMap::from([("prompt", "a b; rm -rf {label}"), ("label", "x $(id)")]);
    let argv = template.render(&values);
    let outcome = process::capture(
        argv,
        AbsolutePath::new(dir.path()).expect("cwd"),
        Env::empty(),
        Timeout::new(Duration::from_secs(10)),
    )
    .await
    .expect("capture");
    assert!(outcome.succeeded(), "{outcome:?}");
    assert_eq!(outcome.stdout, "--prompt=a b; rm -rf {label}|x $(id)|");
}

#[tokio::test]
async fn a_run_log_holds_both_streams_and_is_appended_across_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("audit/run.log");
    for word in ["first", "second"] {
        let outcome = process::run(
            ProcessSpec {
                argv: Argv::new([
                    "/bin/sh",
                    "-c",
                    &format!("echo {word}; echo {word}-err >&2"),
                ])
                .expect("argv"),
                cwd: AbsolutePath::new(dir.path()).expect("cwd"),
                env: Env::empty(),
                log_path: LogPath::new(log.clone()).expect("log"),
            },
            Timeout::new(Duration::from_secs(10)),
        )
        .await
        .expect("run");
        assert!(outcome.succeeded(), "{outcome:?}");
        assert_eq!(outcome.stdout, format!("{word}\n"));
        assert_eq!(outcome.stderr, format!("{word}-err\n"));
    }
    let text = std::fs::read_to_string(&log).expect("log");
    for line in ["first\n", "first-err\n", "second\n", "second-err\n"] {
        assert!(text.contains(line), "{text}");
    }
}

#[tokio::test]
async fn a_verification_command_runs_in_the_checkout_with_the_scrubbed_environment() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("marker"), "here\n").expect("write");
    let env = policy().scrub(caller_env());
    let check = verify::run_command(
        &Argv::new([
            "/bin/sh",
            "-c",
            "cat marker && test -z \"$SERVICE_TOKEN\" && test \"$VISIBLE\" = yes",
        ])
        .expect("argv"),
        &AbsolutePath::new(dir.path()).expect("root"),
        &env,
        Timeout::new(Duration::from_secs(10)),
        ByteLimit::new(1024),
        Some(CheckId::new("env-check").expect("id")),
    )
    .await;
    assert!(check.ok, "{check:?}");
    assert_eq!(check.exit, Some(ExitCode::new(0)));
    assert!(check.output.contains("here"), "{}", check.output);
    assert_eq!(
        check.logical_id.as_ref().map(CheckId::as_str),
        Some("env-check")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_background_child_left_by_a_command_is_reaped_before_return() {
    let dir = tempfile::tempdir().expect("tempdir");
    let witness = dir.path().join("late-write");
    // The command exits at once but leaves a child that would write after a second.
    let script = format!(
        "(/bin/sleep 1; touch '{}') >/dev/null 2>&1 & exit 0",
        witness.display()
    );
    let outcome = process::capture(
        Argv::new(["/bin/sh", "-c", &script]).expect("argv"),
        AbsolutePath::new(dir.path()).expect("cwd"),
        Env::empty(),
        Timeout::new(Duration::from_secs(20)),
    )
    .await
    .expect("capture");
    assert_eq!(outcome.exit_code, Some(ExitCode::new(0)), "{outcome:?}");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !witness.exists(),
        "a leftover group member outlived the run and wrote into the checkout"
    );
}
