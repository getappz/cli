//! Asks the forge CLIs about a host `recognizeRemote` cannot name, as Node's
//! `refineUnknownRemoteProvider` does: GitHub Enterprise through `gh`, a self-hosted
//! GitLab through `glab`, then Forgejo and Gitea through `fj` and `gt`.

use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const TTL: Duration = Duration::from_secs(60 * 60);
const CAPACITY: usize = 512;

type Answers = HashMap<String, (Value, Instant)>;

static ANSWERS: LazyLock<Mutex<Answers>> = LazyLock::new(Default::default);

/// Sign-ins may have changed: the next read asks again.
pub(super) fn forget() {
    if let Ok(mut answers) = ANSWERS.lock() {
        answers.clear();
    }
}

fn held(remote: &str) -> Option<Value> {
    let answers = ANSWERS.lock().ok()?;
    let (answer, asked) = answers.get(remote)?;
    (asked.elapsed() < TTL).then(|| answer.clone())
}

/// What `provider_info` last answered for a remote, without asking any CLI.
pub(super) fn known(remote: &str) -> Option<Value> {
    held(remote).or_else(|| crate::forge_urls::provider_info(remote))
}

/// `forge_urls::provider_info`, with an unknown host asked about.
pub(super) fn provider_info(cwd: &Path, remote: &str) -> Option<Value> {
    let provider = crate::forge_urls::provider_info(remote)?;
    if provider["kind"] != "unknown" {
        return Some(provider);
    }
    if let Some(answer) = held(remote) {
        return Some(answer);
    }
    let (answer, settled) = refine(cwd, remote, &provider);
    let answer = answer.unwrap_or(provider);
    // A CLI that could not answer might have claimed this host, so ask it again.
    if settled && let Ok(mut answers) = ANSWERS.lock() {
        if answers.len() >= CAPACITY {
            answers.clear();
        }
        answers.insert(remote.to_owned(), (answer.clone(), Instant::now()));
    }
    Some(answer)
}

/// The provider a sign-in names, and whether every CLI asked gave an answer.
fn refine(cwd: &Path, remote: &str, provider: &Value) -> (Option<Value>, bool) {
    let (Some(host), Some(base_url)) = (provider["name"].as_str(), provider["baseUrl"].as_str())
    else {
        return (None, true);
    };
    let mut settled = true;
    match super::pull_requests::github_token(cwd, host) {
        Ok(_) => {
            let github = json!({"kind":"github","name":"GitHub Self-Hosted","baseUrl":base_url});
            return (Some(github), true);
        }
        Err(error) => {
            // Signed out and no `gh` are answers; a timeout or a failed start is not.
            let reason = error["reason"].as_str();
            settled &= matches!(reason, Some("cli-missing" | "cli-unauthenticated"));
        }
    }
    match super::desktop_providers::gitlab_auth_status(host) {
        Ok(output) => match gitlab_signed_in(&output, host) {
            Some(true) => {
                let gitlab =
                    json!({"kind":"gitlab","name":"GitLab Self-Hosted","baseUrl":base_url});
                return (Some(gitlab), settled);
            }
            Some(false) => {}
            None => settled = false,
        },
        Err(error) => settled &= error.kind() == std::io::ErrorKind::NotFound,
    }
    match super::issues::forgejo::server_of(cwd, remote.trim()) {
        Ok(Some(base_url)) => {
            let forgejo = json!({"kind":"forgejo","name":"Forgejo / Gitea","baseUrl":base_url});
            return (Some(forgejo), settled);
        }
        Ok(None) => {}
        Err(_) => settled = false,
    }
    (None, settled)
}

/// Reads `glab auth status`: `None` when it says neither way.
fn gitlab_signed_in(output: &str, host: &str) -> Option<bool> {
    static HOST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?|\[[a-f0-9:.]+\])(?::\d+)?$").unwrap()
    });
    static ACCOUNT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)Logged in to .+? as\s+[^\s(]+").unwrap());
    static SIGNED_OUT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\bnot (?:been )?authenticated with glab\b|",
            r"\bno gitlab instances? ha(?:s|ve) been authenticated\b"
        ))
        .unwrap()
    });
    let mut section = false;
    for line in output.lines() {
        if !line.starts_with(char::is_whitespace) && HOST.is_match(line.trim_end()) {
            section = line.trim_end().eq_ignore_ascii_case(host);
        } else if section && ACCOUNT.is_match(line) {
            return Some(true);
        }
    }
    SIGNED_OUT.is_match(output).then_some(false)
}

#[cfg(test)]
mod tests {
    use super::gitlab_signed_in;

    #[test]
    fn reads_the_sign_in_for_the_asked_host_only() {
        let output = "git.example\n  x git.example: API call failed: 401\ngitlab.com\n  \
                      ✓ Logged in to gitlab.com as someone (keyring)\n";
        assert_eq!(gitlab_signed_in(output, "gitlab.com"), Some(true));
        assert_eq!(gitlab_signed_in(output, "git.example"), None);
        let signed_out = "git.other has not been authenticated with glab. Run `glab auth login`.";
        assert_eq!(gitlab_signed_in(signed_out, "git.other"), Some(false));
    }
}
