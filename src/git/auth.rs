//! Credential acquisition for an in-process fetch.
//!
//! libgit2 has no interactive prompt and no `~/.ssh/config` reader. This module supplies the
//! credentials a headless fetch can actually use:
//!
//! - SSH: the ssh-agent, then an unencrypted default key in `~/.ssh`.
//! - HTTPS: URL userinfo, then the operator's **global/XDG/system** `credential.helper` chain.
//!
//! The helper chain is deliberately not libgit2's own: this implementation reads helpers only
//! from the global levels (a repository-local `credential.helper` would let a hostile checkout
//! execute a program in the caller's process tree), and it runs each helper with the same scrubbed
//! environment the caller supplied to [`super::Git`], never the parent process environment.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use git2::{Config, ConfigLevel, Cred, CredentialType};
use url::Url;

/// How long one credential helper may take.
#[cfg(not(test))]
const HELPER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long one credential helper may take (shortened so the timeout tests stay fast).
#[cfg(test)]
const HELPER_TIMEOUT: Duration = Duration::from_secs(3);

/// The most helper output that is read.
const HELPER_OUTPUT_LIMIT: usize = 64 * 1024;

/// The most times one fetch may ask for credentials before it gives up.
///
/// libgit2 calls the credentials callback again after every rejected credential, so a callback
/// that keeps offering the same answer (an ssh-agent key the server refuses) loops forever on the
/// blocking pool. Each source is offered once; this cap is the backstop.
const MAX_ATTEMPTS: usize = 8;

/// The SSH keys tried, in order, after the agent.
const DEFAULT_KEYS: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];

/// The credential sources one fetch has already offered.
///
/// Every source is offered at most once, so a remote that rejects all of them ends the fetch with
/// an error instead of an endless authentication loop.
pub(super) struct Negotiation {
    env: BTreeMap<String, String>,
    root: PathBuf,
    deadline: Instant,
    attempts: usize,
    ssh_agent_tried: bool,
    ssh_keys_tried: usize,
    https_tried: bool,
    default_tried: bool,
    username_tried: bool,
}

impl Negotiation {
    /// A negotiation for one fetch that must finish before `deadline`.
    pub(super) fn new(env: BTreeMap<String, String>, root: PathBuf, deadline: Instant) -> Self {
        Self {
            env,
            root,
            deadline,
            attempts: 0,
            ssh_agent_tried: false,
            ssh_keys_tried: 0,
            https_tried: false,
            default_tried: false,
            username_tried: false,
        }
    }

    /// The next credential libgit2 may offer, or an error when every source has been offered.
    pub(super) fn next(
        &mut self,
        url: &str,
        username: Option<&str>,
        allowed: CredentialType,
    ) -> std::result::Result<Cred, git2::Error> {
        self.attempts += 1;
        if self.attempts > MAX_ATTEMPTS {
            return Err(git2::Error::from_str(
                "authentication failed: every available credential was rejected",
            ));
        }
        if Instant::now() >= self.deadline {
            return Err(git2::Error::from_str(
                "authentication did not finish before the fetch deadline",
            ));
        }
        if allowed.contains(CredentialType::SSH_KEY)
            && let Some(credential) = self.ssh(username)
        {
            return Ok(credential);
        }
        if allowed.contains(CredentialType::USER_PASS_PLAINTEXT) && !self.https_tried {
            self.https_tried = true;
            if let Some((user, password)) = https(&self.env, &self.root, url, username) {
                return Cred::userpass_plaintext(&user, &password);
            }
        }
        if allowed.contains(CredentialType::DEFAULT) && !self.default_tried {
            self.default_tried = true;
            return Cred::default();
        }
        if allowed.contains(CredentialType::USERNAME) && !self.username_tried {
            self.username_tried = true;
            return Cred::username(username.unwrap_or("git"));
        }
        if allowed.contains(CredentialType::SSH_KEY) {
            return Err(git2::Error::from_str(
                "SSH authentication failed: no ssh-agent key and no unencrypted key in ~/.ssh was accepted; start an agent (ssh-add) or use an HTTPS remote",
            ));
        }
        Err(git2::Error::from_str(
            "authentication failed: the remote offered no credential type this fetch can answer, or rejected every one",
        ))
    }

    /// SSH credentials: the agent first, then each unencrypted default key, each offered once.
    fn ssh(&mut self, username: Option<&str>) -> Option<Cred> {
        let user = username.unwrap_or("git");
        if !self.ssh_agent_tried {
            self.ssh_agent_tried = true;
            if let Ok(credential) = Cred::ssh_key_from_agent(user) {
                return Some(credential);
            }
        }
        let home = self
            .env
            .get("HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))?;
        while self.ssh_keys_tried < DEFAULT_KEYS.len() {
            let key = home.join(".ssh").join(DEFAULT_KEYS[self.ssh_keys_tried]);
            self.ssh_keys_tried += 1;
            let pub_key = key.with_extension("pub");
            if key.is_file()
                && let Ok(credential) = Cred::ssh_key(
                    user,
                    pub_key.is_file().then_some(pub_key.as_path()),
                    &key,
                    None,
                )
            {
                return Some(credential);
            }
        }
        None
    }
}

/// HTTPS credentials: URL userinfo, then the global credential-helper chain.
fn https(
    env: &BTreeMap<String, String>,
    root: &Path,
    url: &str,
    username: Option<&str>,
) -> Option<(String, String)> {
    let parsed = Url::parse(url).ok()?;
    let mut user = username.map(str::to_owned);
    let mut password = None;
    // The URL keeps userinfo percent-encoded; the server and a helper expect the decoded text.
    if !parsed.username().is_empty() {
        user = Some(percent_decode(parsed.username())?);
        if let Some(raw_password) = parsed.password() {
            password = Some(percent_decode(raw_password)?);
        }
    }
    if let (Some(user), Some(password)) = (user.clone(), password) {
        return Some((user, password));
    }
    let config = Config::open_default().ok()?;
    // As Git: an HTTP(S) helper is keyed by host unless `credential.useHttpPath` asks for the path.
    let use_path = !matches!(parsed.scheme(), "http" | "https")
        || config.get_bool("credential.usehttppath").unwrap_or(false);
    let request = helper_request(&parsed, user.as_deref(), use_path)?;
    for helper in helper_entries(&config, url) {
        if let Some((helper_user, helper_password)) = run_helper(env, root, &helper, &request) {
            return Some((helper_user, helper_password));
        }
    }
    None
}

/// Decode `%XX` escapes; `None` for a malformed escape or a result that is not UTF-8.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes.get(index + 1..index + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// The credential-helper request for one URL.
fn helper_request(parsed: &Url, username: Option<&str>, use_path: bool) -> Option<String> {
    let mut host = parsed.host_str()?.to_owned();
    if let Some(port) = parsed.port() {
        host = format!("{host}:{port}");
    }
    let mut request = format!("protocol={}\nhost={}\n", parsed.scheme(), host);
    // git sends `path` for HTTP(S) only when `credential.useHttpPath` is true; the default keeps
    // the helper keyed by host, which is what keychain helpers expect.
    if use_path {
        let path = parsed.path().trim_start_matches('/');
        if !path.is_empty() {
            request.push_str(&format!("path={path}\n"));
        }
    }
    if let Some(username) = username {
        request.push_str(&format!("username={username}\n"));
    }
    // A field carrying a line break or NUL would let the URL inject its own `host=` line and ask a
    // helper for another host's credentials (git refuses the same input, CVE-2020-5260).
    if host.contains(['\n', '\r', '\0'])
        || username.is_some_and(|username| username.contains(['\n', '\r', '\0']))
        || parsed.path().contains(['\n', '\r', '\0'])
    {
        return None;
    }
    request.push('\n');
    Some(request)
}

/// Every helper that applies to `url`, most specific first, from global levels only.
fn helper_entries(config: &Config, url: &str) -> Vec<String> {
    let mut matched: Vec<(usize, usize, String)> = Vec::new();
    let mut order = 0usize;
    if let Ok(mut entries) = config.entries(None) {
        while let Some(entry) = entries.next() {
            let Ok(entry) = entry else {
                continue;
            };
            if entry.level() == ConfigLevel::Local {
                continue;
            }
            let Ok(name) = entry.name() else {
                continue;
            };
            let Some(rest) = name.strip_prefix("credential.") else {
                continue;
            };
            let specificity = if rest == "helper" {
                0
            } else if let Some(pattern) = rest.strip_suffix(".helper") {
                if pattern.is_empty() || !url_matches(pattern, url) {
                    continue;
                }
                pattern.len()
            } else {
                continue;
            };
            let Ok(value) = entry.value() else {
                continue;
            };
            matched.push((specificity, order, value.to_owned()));
            order += 1;
        }
    }
    // Apply empty-value resets from least specific to most specific (in config order within each
    // specificity), so a global `helper =` clears earlier global entries without wiping a more
    // specific scoped helper, while a scoped `helper =` still overrides global entries.
    matched.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
    let mut surviving: Vec<(usize, usize, String)> = Vec::new();
    for (specificity, order, value) in matched {
        if value.trim().is_empty() {
            surviving.clear();
        } else {
            surviving.push((specificity, order, value));
        }
    }
    surviving.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    surviving.into_iter().map(|(_, _, value)| value).collect()
}

/// Whether a `credential.<pattern>.helper` pattern matches the URL, as Git's URL matching does.
///
/// The scheme, host, port, and user must match exactly (a `*` host label matches one label), and
/// the pattern's path must be a whole-segment prefix of the URL's path. A pattern without a scheme
/// matches any scheme. Text matching would hand a helper scoped to `https://example.com` the
/// request for `https://example.com.attacker.test`.
fn url_matches(pattern: &str, url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let Some(url_host) = url.host_str() else {
        return false;
    };
    let (scheme, rest) = match pattern.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, pattern),
    };
    if scheme.is_some_and(|scheme| !scheme.eq_ignore_ascii_case(url.scheme())) {
        return false;
    }
    let (authority, path) = match rest.find('/') {
        Some(index) => rest.split_at(index),
        None => (rest, ""),
    };
    let (user, host_port) = match authority.rsplit_once('@') {
        Some((user, host_port)) => (Some(user), host_port),
        None => (None, authority),
    };
    if user.is_some_and(|user| user != url.username()) {
        return false;
    }
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, Some(port))
        }
        _ => (host_port, None),
    };
    if !host_matches(host, url_host) {
        return false;
    }
    if let Some(port) = port {
        let Ok(port) = port.parse::<u16>() else {
            return false;
        };
        if url.port_or_known_default() != Some(port) {
            return false;
        }
    }
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return true;
    }
    let url_path = url.path().trim_end_matches('/');
    url_path == path
        || url_path
            .strip_prefix(path)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether a pattern host matches a URL host, label by label, with `*` matching one label.
fn host_matches(pattern: &str, host: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let pattern_labels: Vec<&str> = pattern.split('.').collect();
    let host_labels: Vec<&str> = host.split('.').collect();
    pattern_labels.len() == host_labels.len()
        && pattern_labels
            .iter()
            .zip(&host_labels)
            .all(|(pattern, host)| *pattern == "*" || pattern.eq_ignore_ascii_case(host))
}

/// Run one helper with the `get` operation.
///
/// The helper runs in its own process group, its output is read on a separate thread and capped
/// at [`HELPER_OUTPUT_LIMIT`], and the whole group is killed when it outlives [`HELPER_TIMEOUT`],
/// so neither a slow helper nor one that leaves a child holding its stdout can pin the fetch.
fn run_helper(
    env: &BTreeMap<String, String>,
    root: &Path,
    helper: &str,
    request: &str,
) -> Option<(String, String)> {
    let mut command = helper_command(helper)?;
    command
        .current_dir(root)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + HELPER_TIMEOUT;
    let stdout = child.stdout.take()?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut output = Vec::new();
        let read = stdout
            .take(HELPER_OUTPUT_LIMIT as u64 + 1)
            .read_to_end(&mut output);
        let _ = sender.send(read.map(|_| output));
    });
    // A helper that already knows the answer (e.g. a static token) may exit without reading stdin,
    // causing `BrokenPipe`; Git treats that as normal as long as the helper exits cleanly.
    let written =
        child
            .stdin
            .take()
            .is_some_and(|mut stdin| match stdin.write_all(request.as_bytes()) {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => true,
                Err(_) => false,
            });
    let exited = written && wait_until(&mut child, deadline);
    if !exited {
        kill_helper(&mut child);
        return None;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let output = match receiver.recv_timeout(remaining) {
        Ok(Ok(output)) => output,
        _ => {
            kill_helper(&mut child);
            return None;
        }
    };
    let succeeded = child.wait().is_ok_and(|status| status.success());
    if !succeeded || output.len() > HELPER_OUTPUT_LIMIT {
        return None;
    }
    parse_helper_output(&output)
}

/// Build the command for one helper value.
fn helper_command(helper: &str) -> Option<Command> {
    if let Some(shell) = helper.strip_prefix('!') {
        let mut command = Command::new("/bin/sh");
        // `git` runs `sh -c '<value> "$@"' - get`.
        command
            .arg("-c")
            .arg(format!("{shell} \"$@\""))
            .arg("git-credential")
            .arg("get");
        return Some(command);
    }
    if helper.contains('/') {
        let mut command = Command::new(helper);
        command.arg("get");
        return Some(command);
    }
    let mut command = Command::new(format!("git-credential-{helper}"));
    command.arg("get");
    Some(command)
}

/// Wait for the helper to exit until `deadline`; `false` when it did not.
fn wait_until(child: &mut Child, deadline: Instant) -> bool {
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => return false,
        }
    }
}

/// Kill the helper's process group (or the helper alone, off Unix) and reap it.
fn kill_helper(child: &mut Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Parse a helper's `username=`/`password=` output.
fn parse_helper_output(stdout: &[u8]) -> Option<(String, String)> {
    let text = String::from_utf8_lossy(stdout);
    let mut username = None;
    let mut password = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("username=") {
            username = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("password=") {
            password = Some(value.to_owned());
        }
    }
    username.zip(password)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("helper.sh");
        std::fs::write(&path, body).expect("write helper");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod helper");
        }
        path
    }

    #[test]
    fn a_shell_helper_runs_the_value_with_the_operation_argument() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = script(
            dir.path(),
            "#!/bin/sh\ncase \"$1\" in get) printf 'username=u\\npassword=p\\n' ;; esac\n",
        );
        let env = BTreeMap::new();
        let helper = format!("!{}", path.display());
        let request = "protocol=https\nhost=example.com\n\n";
        assert_eq!(
            run_helper(&env, dir.path(), &helper, request),
            Some(("u".to_owned(), "p".to_owned()))
        );
    }

    #[test]
    fn a_helper_receives_only_the_supplied_environment() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dump = dir.path().join("env.txt");
        let path = script(
            dir.path(),
            &format!(
                "#!/bin/sh\n/usr/bin/env > {}\nprintf 'username=u\\npassword=p\\n'\n",
                dump.display()
            ),
        );
        let mut env = BTreeMap::new();
        env.insert("FAKE_MARKER".to_owned(), "present".to_owned());
        let helper = format!("!{}", path.display());
        assert!(run_helper(&env, dir.path(), &helper, "protocol=https\n\n").is_some());
        let text = std::fs::read_to_string(&dump).expect("env dump");
        assert!(text.contains("FAKE_MARKER=present"), "{text}");
        // HOME is in the parent process but was not supplied, so it must not reach the helper.
        assert!(!text.contains("HOME="), "{text}");
    }

    #[test]
    fn helper_values_come_from_global_config_most_specific_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config");
        std::fs::write(
            &config_path,
            "[credential]\n\thelper = global\n[credential \"https://github.com\"]\n\thelper = scoped\n",
        )
        .expect("write config");
        let mut config = Config::new().expect("config");
        config
            .add_file(&config_path, ConfigLevel::Global, false)
            .expect("add config");
        let helpers = helper_entries(&config, "https://github.com/acme/repo.git");
        assert_eq!(helpers, vec!["scoped".to_owned(), "global".to_owned()]);
    }

    #[test]
    fn a_repository_local_helper_is_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config");
        std::fs::write(&config_path, "[credential]\n\thelper = local\n").expect("write config");
        let mut config = Config::new().expect("config");
        config
            .add_file(&config_path, ConfigLevel::Local, false)
            .expect("add config");
        assert!(helper_entries(&config, "https://example.com/x").is_empty());
    }

    #[test]
    fn an_empty_helper_value_clears_the_previous_list() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config");
        std::fs::write(
            &config_path,
            "[credential]\n\thelper = first\n\thelper =\n\thelper = last\n",
        )
        .expect("write config");
        let mut config = Config::new().expect("config");
        config
            .add_file(&config_path, ConfigLevel::Global, false)
            .expect("add config");
        assert_eq!(
            helper_entries(&config, "https://example.com/x"),
            vec!["last".to_owned()]
        );
    }

    #[test]
    fn a_bare_helper_name_becomes_git_credential_name() {
        let command = helper_command("osxkeychain").expect("command");
        assert_eq!(command.get_program(), "git-credential-osxkeychain");
        assert_eq!(command.get_args().collect::<Vec<_>>(), vec!["get"]);
    }

    #[test]
    fn helper_output_requires_both_fields() {
        assert_eq!(
            parse_helper_output(b"username=u\npassword=p\n"),
            Some(("u".to_owned(), "p".to_owned()))
        );
        assert_eq!(parse_helper_output(b"username=u\n"), None);
        assert_eq!(parse_helper_output(b""), None);
    }

    #[test]
    fn a_scoped_helper_does_not_match_a_lookalike_host() {
        let url = "https://example.com.attacker.test/acme/repo.git";
        assert!(!url_matches("https://example.com", url));
        assert!(!url_matches("example.com", url));
        assert!(!url_matches(
            "example.com",
            "https://attacker.test/example.com/repo.git"
        ));
        assert!(url_matches(
            "https://example.com",
            "https://example.com/acme/repo.git"
        ));
        assert!(url_matches(
            "example.com",
            "https://EXAMPLE.com/acme/repo.git"
        ));
    }

    #[test]
    fn a_scoped_helper_matches_scheme_port_user_and_whole_path_segments() {
        let url = "https://alice@example.com/acme/repo.git";
        assert!(!url_matches("http://example.com", url));
        assert!(url_matches("https://example.com:443", url));
        assert!(!url_matches("https://example.com:8443", url));
        assert!(url_matches("https://alice@example.com", url));
        assert!(!url_matches("https://bob@example.com", url));
        assert!(url_matches("https://example.com/acme", url));
        assert!(url_matches("https://example.com/acme/", url));
        assert!(!url_matches("https://example.com/ac", url));
        assert!(!url_matches("https://example.com/other", url));
    }

    #[test]
    fn a_wildcard_host_label_matches_exactly_one_label() {
        assert!(url_matches(
            "https://*.example.com",
            "https://git.example.com/x"
        ));
        assert!(!url_matches(
            "https://*.example.com",
            "https://example.com/x"
        ));
        assert!(!url_matches(
            "https://*.example.com",
            "https://a.b.example.com/x"
        ));
    }

    #[test]
    fn a_request_field_with_a_newline_is_refused() {
        let parsed = Url::parse("https://example.com/repo.git").expect("url");
        assert!(helper_request(&parsed, Some("user\nhost=attacker.test"), false).is_none());
        assert!(helper_request(&parsed, Some("user\rhost=attacker.test"), false).is_none());
        assert!(helper_request(&parsed, Some("user\0"), false).is_none());
        let request = helper_request(&parsed, Some("user"), false).expect("request");
        assert!(
            request.starts_with("protocol=https\nhost=example.com\n"),
            "{request}"
        );
        assert!(request.ends_with("username=user\n\n"), "{request}");
    }

    #[test]
    fn a_rejected_credential_is_not_offered_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        // No agent, no keys, no helpers: every source is offered at most once, then an error.
        let mut env = BTreeMap::new();
        env.insert("HOME".to_owned(), dir.path().display().to_string());
        let mut negotiation = Negotiation::new(
            env,
            dir.path().to_path_buf(),
            Instant::now() + Duration::from_secs(60),
        );
        let mut answered = 0;
        for _ in 0..(MAX_ATTEMPTS * 2) {
            if negotiation
                .next(
                    "ssh://git@example.com/repo.git",
                    Some("git"),
                    CredentialType::SSH_KEY | CredentialType::USERNAME,
                )
                .is_ok()
            {
                answered += 1;
            } else {
                break;
            }
        }
        assert!(
            answered < MAX_ATTEMPTS,
            "the negotiation must end, not loop: answered {answered} times"
        );
        assert!(
            negotiation
                .next(
                    "ssh://git@example.com/repo.git",
                    Some("git"),
                    CredentialType::SSH_KEY
                )
                .is_err()
        );
    }

    #[test]
    fn a_negotiation_past_its_deadline_offers_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut negotiation =
            Negotiation::new(BTreeMap::new(), dir.path().to_path_buf(), Instant::now());
        assert!(
            negotiation
                .next("https://example.com/r.git", None, CredentialType::DEFAULT)
                .is_err()
        );
    }

    #[test]
    fn oversized_helper_output_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = script(
            dir.path(),
            &format!(
                "#!/bin/sh\nprintf 'username=u\\npassword=p\\n'\nhead -c {} /dev/zero\n",
                HELPER_OUTPUT_LIMIT * 2
            ),
        );
        let helper = format!("!{}", path.display());
        assert_eq!(
            run_helper(&BTreeMap::new(), dir.path(), &helper, "protocol=https\n\n"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_helper_whose_child_holds_stdout_cannot_outlive_the_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        // The helper answers, then leaves a background child holding stdout open.
        let path = script(
            dir.path(),
            "#!/bin/sh\nprintf 'username=u\\npassword=p\\n'\n/bin/sleep 3600 &\nexit 0\n",
        );
        let helper = format!("!{}", path.display());
        let started = Instant::now();
        let answer = run_helper(&BTreeMap::new(), dir.path(), &helper, "protocol=https\n\n");
        assert!(answer.is_none(), "{answer:?}");
        assert!(
            started.elapsed() < HELPER_TIMEOUT + Duration::from_secs(5),
            "the helper wait is bounded: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn url_userinfo_is_percent_decoded() {
        let env = BTreeMap::new();
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            https(
                &env,
                dir.path(),
                "https://us%65r:p%40ss%3Aw0rd@example.com/r.git",
                None
            ),
            Some(("user".to_owned(), "p@ss:w0rd".to_owned()))
        );
        assert_eq!(percent_decode("a%2"), None);
        assert_eq!(percent_decode("a%zz"), None);
        assert_eq!(percent_decode("%ff"), None);
        assert_eq!(percent_decode("plain"), Some("plain".to_owned()));
    }

    #[test]
    fn the_path_is_sent_only_when_asked_for() {
        let parsed = Url::parse("https://example.com/acme/repo.git").expect("url");
        let host_only = helper_request(&parsed, None, false).expect("request");
        assert_eq!(host_only, "protocol=https\nhost=example.com\n\n");
        let with_path = helper_request(&parsed, None, true).expect("request");
        assert_eq!(
            with_path,
            "protocol=https\nhost=example.com\npath=acme/repo.git\n\n"
        );
    }

    #[test]
    fn a_global_clear_does_not_wipe_a_more_specific_helper_while_a_scoped_clear_does() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config");
        std::fs::write(
            &config_path,
            "[credential]\n\thelper =\n\thelper = global\n[credential \"https://github.com\"]\n\thelper = scoped\n",
        )
        .expect("write config");
        let mut config = Config::new().expect("config");
        config
            .add_file(&config_path, ConfigLevel::Global, false)
            .expect("add config");
        assert_eq!(
            helper_entries(&config, "https://github.com/acme/repo.git"),
            vec!["scoped".to_owned(), "global".to_owned()]
        );

        let scoped_clear_path = dir.path().join("config-scoped-clear");
        std::fs::write(
            &scoped_clear_path,
            "[credential]\n\thelper = global\n[credential \"https://github.com\"]\n\thelper =\n\thelper = scoped-only\n",
        )
        .expect("write config");
        let mut scoped_config = Config::new().expect("config");
        scoped_config
            .add_file(&scoped_clear_path, ConfigLevel::Global, false)
            .expect("add config");
        assert_eq!(
            helper_entries(&scoped_config, "https://github.com/acme/repo.git"),
            vec!["scoped-only".to_owned()]
        );
    }

    #[test]
    fn a_helper_that_exits_without_reading_stdin_succeeds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = script(
            dir.path(),
            "#!/bin/sh\nprintf 'username=u\\npassword=p\\n'\nexit 0\n",
        );
        let helper = format!("!{}", path.display());
        // Larger than a typical OS pipe buffer so write_all hits BrokenPipe when the helper exits.
        let large_request = format!(
            "protocol=https\nhost=example.com\npath={}\n\n",
            "a".repeat(256 * 1024)
        );
        assert_eq!(
            run_helper(&BTreeMap::new(), dir.path(), &helper, &large_request),
            Some(("u".to_owned(), "p".to_owned()))
        );
    }
}
