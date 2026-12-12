use serde_json::{Value, json};
use std::path::Path;

fn repo_error(provider: &str, operation: &str, detail: &str) -> Value {
    json!({
        "_tag": "SourceControlRepositoryError",
        "provider": provider,
        "operation": operation,
        "detail": detail,
    })
}

fn sign_in_error(provider: &str, host: &str, reason: &str, detail: &str) -> Value {
    json!({
        "_tag": "SourceControlSignInError",
        "provider": provider,
        "host": host,
        "reason": reason,
        "detail": detail,
    })
}

pub(super) fn normalize_repo(raw: &str) -> Option<(Option<String>, String)> {
    let trimmed = raw.trim().trim_end_matches(".git").trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("git@") {
        let (host, repo) = rest.split_once(':')?;
        let mut parts = repo.trim_start_matches('/').split('/');
        let owner = parts.next()?;
        let name = parts.next()?;
        return Some((Some(host.to_ascii_lowercase()), format!("{owner}/{name}")));
    }
    if let Ok(url) = url::Url::parse(trimmed) {
        let host = url.host_str().map(|h| h.to_ascii_lowercase());
        let mut parts = url.path().trim_start_matches('/').split('/');
        let owner = parts.next()?;
        let name = parts.next()?;
        if !owner.is_empty() && !name.is_empty() {
            return Some((host, format!("{owner}/{name}")));
        }
    }
    let mut parts = trimmed.split('/');
    let owner = parts.next()?.trim();
    let name = parts.next()?.trim();
    if !owner.is_empty() && !name.is_empty() && parts.next().is_none() {
        return Some((None, format!("{owner}/{name}")));
    }
    None
}

fn lookup_github_repo(dir: &Path, host: &str, repo: &str) -> Result<Value, Value> {
    if let Ok(token) = super::pull_requests::github_token(dir, host) {
        if let Ok(res) =
            super::pull_requests::github_rest("GET", host, &token, &format!("/repos/{repo}"), None)
        {
            if let Some(full) = res["full_name"].as_str() {
                return Ok(json!({
                    "provider": "github",
                    "nameWithOwner": full,
                    "url": res["clone_url"].as_str().unwrap_or(&format!("https://{host}/{full}.git")),
                    "sshUrl": res["ssh_url"].as_str().unwrap_or(&format!("git@{host}:{full}.git")),
                }));
            }
        }
    }
    let url = if host == "github.com" {
        format!("https://api.github.com/repos/{repo}")
    } else {
        format!("https://{host}/api/v3/repos/{repo}")
    };
    let resp = ureq::get(&url)
        .set("User-Agent", "t3-code")
        .set("Accept", "application/vnd.github+json")
        .call();
    match resp {
        Ok(r) => {
            let text = r
                .into_string()
                .map_err(|e| repo_error("github", "lookupRepository", &e.to_string()))?;
            let res: Value = serde_json::from_str(&text)
                .map_err(|e| repo_error("github", "lookupRepository", &e.to_string()))?;
            let full = res["full_name"].as_str().unwrap_or(repo);
            Ok(json!({
                "provider": "github",
                "nameWithOwner": full,
                "url": res["clone_url"].as_str().unwrap_or(&format!("https://{host}/{full}.git")),
                "sshUrl": res["ssh_url"].as_str().unwrap_or(&format!("git@{host}:{full}.git")),
            }))
        }
        Err(e) => Err(repo_error("github", "lookupRepository", &e.to_string())),
    }
}

/// The clone URLs of a GitHub repository named as `owner/name` or by URL.
pub(super) fn lookup(dir: &Path, repository: &str) -> Option<Value> {
    let (host, name) = normalize_repo(repository)?;
    lookup_github_repo(dir, host.as_deref().unwrap_or("github.com"), &name).ok()
}

pub(crate) fn handle(dir: &Path, tag: &str, payload: &Value) -> Result<Value, Value> {
    match tag {
        "sourceControl.lookupRepository" => {
            let provider = payload["provider"].as_str().unwrap_or("github");
            let raw = payload["repository"].as_str().unwrap_or("");
            let (parsed_host, repo) = normalize_repo(raw)
                .ok_or_else(|| repo_error(provider, "lookupRepository", "Invalid repository"))?;
            let host = parsed_host.unwrap_or_else(|| "github.com".into());
            lookup_github_repo(dir, &host, &repo)
        }
        "sourceControl.cloneRepository" => clone_repository(dir, payload),
        "sourceControl.publishRepository" => publish_repository(dir, payload),
        // The forge app sign-in is not offered, so it never reaches a repository.
        "sourceControl.appAccess" => Ok(json!({ "status": "signed-out" })),
        "sourceControl.starred" => {
            let host = payload["host"].as_str().unwrap_or("github.com");
            let repo = payload["repository"].as_str().unwrap_or("");
            let Ok(token) = super::pull_requests::github_token(dir, host) else {
                return Ok(json!(false));
            };
            let ok = super::pull_requests::github_rest(
                "GET",
                host,
                &token,
                &format!("/user/starred/{repo}"),
                None,
            )
            .is_ok();
            Ok(json!(ok))
        }
        "sourceControl.star" => {
            let host = payload["host"].as_str().unwrap_or("github.com");
            let repo = payload["repository"].as_str().unwrap_or("");
            let Ok(token) = super::pull_requests::github_token(dir, host) else {
                return Ok(json!(false));
            };
            let ok = super::pull_requests::github_rest(
                "PUT",
                host,
                &token,
                &format!("/user/starred/{repo}"),
                Some(json!({})),
            )
            .is_ok();
            Ok(json!(ok))
        }
        "sourceControl.signInStart" | "sourceControl.signInWait" | "sourceControl.signInCancel" => {
            sign_in(tag, payload)
        }
        _ => Err(repo_error(
            "github",
            tag,
            "Unsupported source control operation",
        )),
    }
}

/// Node signs in to GitHub through its own app, which a server offers only when it is given
/// the app's client ID. Rust has no such setting, so no sign-in is ever in progress.
fn sign_in(tag: &str, payload: &Value) -> Result<Value, Value> {
    let provider = payload["provider"].as_str().unwrap_or_default().trim();
    let host = payload["host"].as_str().unwrap_or_default().trim();
    if provider != "github" {
        return Err(sign_in_error(
            provider,
            host,
            "unsupported",
            &format!("This server cannot sign in to {provider}. Use a token or the host's CLI."),
        ));
    }
    let host = host.to_ascii_lowercase();
    match tag {
        "sourceControl.signInStart" => Err(sign_in_error(
            provider,
            &host,
            "unsupported",
            "This server is not set up to sign in with T3 Code for GitHub.",
        )),
        "sourceControl.signInWait" => Err(sign_in_error(
            provider,
            &host,
            "not-started",
            "No sign-in is in progress. Start again.",
        )),
        _ => Ok(Value::Null),
    }
}

fn clone_repository(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let provider = payload["provider"].as_str().unwrap_or("github");
    let dest = payload["destinationPath"].as_str().unwrap_or("").trim();
    if dest.is_empty() {
        return Err(repo_error(
            provider,
            "cloneRepository",
            "Missing destinationPath",
        ));
    }
    let protocol = payload["protocol"].as_str().unwrap_or("auto");
    let (remote_url, info) = if let Some(raw_url) = payload["remoteUrl"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        (raw_url.to_owned(), Value::Null)
    } else {
        let raw_repo = payload["repository"].as_str().unwrap_or("");
        let (parsed_host, repo) = normalize_repo(raw_repo).ok_or_else(|| {
            repo_error(
                provider,
                "cloneRepository",
                "Missing repository or remoteUrl",
            )
        })?;
        let host = parsed_host.unwrap_or_else(|| "github.com".into());
        let info = lookup_github_repo(dir, &host, &repo)?;
        let clone_url = if protocol == "ssh" {
            info["sshUrl"].as_str().unwrap_or("").to_owned()
        } else {
            info["url"].as_str().unwrap_or("").to_owned()
        };
        (clone_url, info)
    };
    let dest_path = Path::new(dest);
    if let Some(parent) = dest_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let (code, _, stderr) = super::git_vcs::git_cmd(
        dest_path
            .parent()
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| Path::new(".")),
        &["clone", "--", &remote_url, dest],
    )
    .map_err(|e| repo_error(provider, "cloneRepository", &e))?;
    if code != 0 {
        return Err(repo_error(provider, "cloneRepository", stderr.trim()));
    }
    Ok(json!({
        "cwd": dest,
        "remoteUrl": remote_url,
        "repository": info,
    }))
}

fn publish_repository(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let cwd_str = payload["cwd"].as_str().unwrap_or("").trim();
    let provider = payload["provider"].as_str().unwrap_or("github");
    let raw_repo = payload["repository"].as_str().unwrap_or("").trim();
    let visibility = payload["visibility"].as_str().unwrap_or("private");
    let remote_name = payload["remoteName"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("origin");
    let protocol = payload["protocol"].as_str().unwrap_or("auto");
    let (parsed_host, repo) = normalize_repo(raw_repo)
        .ok_or_else(|| repo_error(provider, "publishRepository", "Invalid repository name"))?;
    let host = parsed_host.unwrap_or_else(|| "github.com".into());
    let token = super::pull_requests::github_token(dir, &host).map_err(|e| {
        repo_error(
            provider,
            "publishRepository",
            e["requirement"]
                .as_str()
                .unwrap_or("Missing GitHub credential"),
        )
    })?;
    let (owner, name) = repo.split_once('/').unwrap_or(("", &repo));
    let viewer = super::pull_requests::github_rest("GET", &host, &token, "/user", None)
        .ok()
        .and_then(|u| u["login"].as_str().map(str::to_owned))
        .unwrap_or_default();
    let api_path = if !owner.is_empty() && !owner.eq_ignore_ascii_case(&viewer) {
        format!("/orgs/{owner}/repos")
    } else {
        "/user/repos".to_owned()
    };
    let created = super::pull_requests::github_rest(
        "POST",
        &host,
        &token,
        &api_path,
        Some(json!({ "name": name, "private": visibility == "private" })),
    )
    .map_err(|e| {
        repo_error(
            provider,
            "publishRepository",
            e["detail"]
                .as_str()
                .unwrap_or("Failed to create repository"),
        )
    })?;

    let full = created["full_name"].as_str().unwrap_or(&repo);
    let https_url = created["clone_url"]
        .as_str()
        .unwrap_or(&format!("https://{host}/{full}.git"))
        .to_owned();
    let ssh_url = created["ssh_url"]
        .as_str()
        .unwrap_or(&format!("git@{host}:{full}.git"))
        .to_owned();
    let remote_url = if protocol == "ssh" {
        ssh_url.clone()
    } else {
        https_url.clone()
    };
    let cwd = Path::new(cwd_str);
    let _ = super::git_vcs::git_cmd(cwd, &["remote", "add", remote_name, &remote_url]);
    let branch = super::git_vcs::git_cmd(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|(c, _, _)| *c == 0)
        .map(|(_, o, _)| o.trim().to_owned())
        .filter(|s| !s.is_empty() && s != "HEAD")
        .unwrap_or_else(|| "main".into());
    let pushed = super::git_vcs::git_cmd(cwd, &["push", "-u", remote_name, &branch])
        .is_ok_and(|(c, _, _)| c == 0);
    Ok(json!({
        "repository": {
            "provider": "github",
            "nameWithOwner": full,
            "url": https_url,
            "sshUrl": ssh_url,
        },
        "remoteName": remote_name,
        "remoteUrl": remote_url,
        "branch": branch,
        "status": if pushed { "pushed" } else { "remote_added" },
    }))
}
