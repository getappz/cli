//! `ForgejoCli.api` as an issue read needs it: pick the `fj` or `gt` login for the server, then
//! send the request over HTTP with fj's token or through `gt api`. An issue call always names its
//! host, so Node's SSH alias and unnamed-server routes are not reachable from here.
use super::super::gitlab::{spawn_read_with_cancel, spawn_with_cancel};
use super::super::linear::Failure;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use url::Url;

const TIMEOUT: Duration = Duration::from_secs(30);
const BODY_LIMIT: u64 = 8 * 1024 * 1024;
const NO_LOGIN: &str = "No matching Forgejo login. Use `fj auth login`, `fj auth add-token`, or `gt auth login` for this server. For a server under a URL subpath, use `gt auth login`. When several servers match, specify the repository's full server URL.";

fn failure(reason: &'static str, detail: impl Into<String>) -> Failure {
    Failure {
        reason,
        detail: detail.into(),
        retry_at: None,
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Login {
    name: String,
    url: String,
    default: bool,
    /// The SSH alias that reaches this server.
    ssh_host: Option<String>,
}

#[derive(Debug)]
struct Remote {
    host: String,
    path: String,
    /// The host without its port, for an SSH remote only.
    ssh_hostname: Option<String>,
}

/// An HTTP(S) URL as `host[:port]` and repository path.
fn parse_remote(value: &str) -> Option<Remote> {
    let url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let path = url.path().trim_matches('/');
    Some(Remote {
        host: authority(&url)?,
        path: path.strip_suffix(".git").unwrap_or(path).to_owned(),
        ssh_hostname: None,
    })
}

/// A git remote as Node's `parseForgejoRemote` reads it: HTTP(S), `ssh://` or the scp form.
fn parse_git_remote(value: &str) -> Option<Remote> {
    static SCP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:[^@/]+@)?([^:/]+):([^/].*)$").expect("a valid remote"));
    let repository = |path: &str| path.strip_suffix(".git").unwrap_or(path).to_owned();
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return parse_remote(value);
    }
    if lower.starts_with("ssh://") {
        let url = Url::parse(value).ok()?;
        return Some(Remote {
            host: authority(&url)?,
            path: repository(url.path().trim_matches('/')),
            ssh_hostname: Some(url.host_str()?.to_ascii_lowercase()),
        });
    }
    let scp = SCP.captures(value)?;
    let host = scp[1].to_ascii_lowercase();
    Some(Remote {
        path: repository(&scp[2]),
        ssh_hostname: Some(host.clone()),
        host,
    })
}

fn authority(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    Some(
        url.port()
            .map_or_else(|| host.clone(), |port| format!("{host}:{port}")),
    )
}

/// The login whose server holds the remote; the instance mounted deepest owns it.
fn match_login(logins: &[Login], remote: &Remote, host_only: bool) -> Option<Login> {
    let depth = |login: &Login| parse_remote(&login.url).map_or(0, |url| url.path.len());
    let mut matches: Vec<&Login> = logins
        .iter()
        .filter(|login| {
            parse_remote(&login.url).is_some_and(|url| {
                if let Some(hostname) = &remote.ssh_hostname {
                    let alias = login.ssh_host.as_deref().map(str::to_ascii_lowercase);
                    return alias.is_some_and(|a| a == remote.host || a == *hostname)
                        || Url::parse(&login.url)
                            .is_ok_and(|login| login.host_str() == Some(hostname.as_str()));
                }
                url.host == remote.host
                    && ((host_only && remote.path.is_empty())
                        || url.path.is_empty()
                        || remote.path == url.path
                        || remote.path.starts_with(&format!("{}/", url.path)))
            })
        })
        .collect();
    if remote.ssh_hostname.is_none() && !remote.path.is_empty() {
        let deepest = matches.iter().map(|login| depth(login)).max().unwrap_or(0);
        matches.retain(|login| depth(login) == deepest);
    }
    let first = *matches.first()?;
    if matches
        .iter()
        .all(|login| login.url == first.url && login.name == first.name)
    {
        return Some(first.clone());
    }
    matches
        .iter()
        .all(|login| login.url == first.url)
        .then(|| matches.iter().find(|login| login.default).cloned().cloned())
        .flatten()
}

/// The server's HTTP remote, or only its origin when several repositories there are remotes.
fn remote_of(listing: &str, host: &str) -> Option<String> {
    static FETCH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\S+\s+(https?://\S+)\s+\(fetch\)(?:\s+\[[^\]]+\])?$").expect("a valid line")
    });
    let mut urls: Vec<&str> = listing
        .lines()
        .filter_map(|line| Some(FETCH.captures(line.trim())?.get(1)?.as_str()))
        .filter(|url| parse_remote(url).is_some_and(|remote| remote.host == host))
        .collect();
    urls.sort_unstable();
    urls.dedup();
    if let [only] = urls[..] {
        return Some(only.to_owned());
    }
    let mut origins: Vec<String> = urls
        .iter()
        .filter_map(|url| Some(Url::parse(url).ok()?.origin().ascii_serialization()))
        .collect();
    origins.dedup();
    match &origins[..] {
        [only] => Some(only.clone()),
        _ => None,
    }
}

fn key_paths(home: &Path) -> Vec<PathBuf> {
    let env = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let organizations = ["forgejo-cli", "Cyborus"];
    if cfg!(target_os = "macos") {
        let support = home.join("Library/Application Support");
        organizations
            .iter()
            .map(|org| support.join(format!("{org}.forgejo-cli")).join("keys.json"))
            .collect()
    } else if cfg!(windows) {
        let roaming = env("APPDATA")
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| home.join("AppData").join("Roaming"));
        organizations
            .iter()
            .map(|org| {
                let dir = roaming.join(org).join("forgejo-cli");
                dir.join("data").join("keys.json")
            })
            .collect()
    } else {
        let data = env("XDG_DATA_HOME")
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"));
        vec![data.join("forgejo-cli").join("keys.json")]
    }
}

/// fj's key file, when there is one.
fn read_storage() -> Result<Option<String>, Failure> {
    let unreadable = || {
        failure(
            "unauthenticated",
            "Could not read fj authentication storage.",
        )
    };
    let home = std::env::home_dir().ok_or_else(unreadable)?;
    for path in key_paths(&home) {
        if !path.try_exists().map_err(|_| unreadable())? {
            continue;
        }
        return std::fs::read_to_string(path)
            .map(Some)
            .map_err(|_| unreadable());
    }
    Ok(None)
}

/// fj's stored tokens, by the `host[:port]` it stores them under.
fn read_keys() -> Result<HashMap<String, String>, Failure> {
    read_storage()?.map_or_else(|| Ok(HashMap::new()), |raw| parse_keys(&raw))
}

fn invalid_storage() -> Failure {
    failure(
        "unauthenticated",
        "fj authentication storage is invalid. Authenticate again with fj.",
    )
}

fn parse_keys(raw: &str) -> Result<HashMap<String, String>, Failure> {
    let stored: Value = serde_json::from_str(raw).map_err(|_| invalid_storage())?;
    stored["hosts"]
        .as_object()
        .ok_or_else(invalid_storage)?
        .iter()
        .map(|(host, key)| {
            let token = key["token"].as_str().ok_or_else(invalid_storage)?;
            Ok((host.clone(), token.to_owned()))
        })
        .collect()
}

/// The SSH aliases fj stores, each naming the host it stands for.
fn parse_aliases(raw: &str) -> Result<Vec<(String, String)>, Failure> {
    let stored: Value = serde_json::from_str(raw).map_err(|_| invalid_storage())?;
    if stored.get("aliases").is_none() {
        return Ok(Vec::new());
    }
    stored["aliases"]
        .as_object()
        .ok_or_else(invalid_storage)?
        .iter()
        .map(|(alias, host)| {
            let host = host.as_str().ok_or_else(invalid_storage)?;
            Ok((alias.clone(), host.to_owned()))
        })
        .collect()
}

/// Each login once for every alias of its host, or as it is without one.
fn aliased(logins: Vec<Login>, aliases: &[(String, String)]) -> Vec<Login> {
    logins
        .into_iter()
        .flat_map(|login| {
            let mut named: Vec<Login> = aliases
                .iter()
                .filter(|(_, host)| *host == login.name)
                .map(|(alias, _)| Login {
                    ssh_host: Some(alias.clone()),
                    ..login.clone()
                })
                .collect();
            if named.is_empty() {
                named.push(login);
            }
            named
        })
        .collect()
}

/// fj omits the scheme in storage; only a matching HTTP remote opts into HTTP. It also drops URL
/// mounts when renewing a token, so a mounted server is left to gt.
fn fj_logins(keys: &HashMap<String, String>, remote_url: Option<&str>) -> Vec<Login> {
    let remote = remote_url.and_then(parse_remote);
    keys.keys()
        .filter(|host| {
            parse_remote(&format!("https://{host}")).is_some_and(|url| url.path.is_empty())
        })
        .map(|host| {
            let http = remote.as_ref().is_some_and(|r| {
                r.host.eq_ignore_ascii_case(host)
                    && remote_url.is_some_and(|url| url.starts_with("http://"))
            });
            Login {
                name: host.clone(),
                url: format!("{}://{host}", if http { "http" } else { "https" }),
                default: false,
                ssh_host: None,
            }
        })
        .collect()
}

fn run(program: &str, cwd: &Path, args: &[&str], input: Option<&str>) -> Result<Ran, Failure> {
    run_with_cancel(program, cwd, args, input, &|| false)
}

fn run_with_cancel(
    program: &str,
    cwd: &Path,
    args: &[&str],
    input: Option<&str>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Ran, Failure> {
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    read_output(
        spawn_with_cancel(command, input, TIMEOUT, cancelled),
        cancelled,
    )
}

fn read_output(output: Result<Output, bool>, cancelled: &dyn Fn() -> bool) -> Result<Ran, Failure> {
    let output = output.map_err(|missing| {
        if cancelled() {
            failure("failed", "git command canceled")
        } else if missing {
            failure(
                "missing-tool",
                "Install Forgejo CLI (`fj` 0.6 or later) or Gitea CLI (`gt` 2.0 or later) and retry.",
            )
        } else {
            failure("failed", "Forgejo CLI command failed.")
        }
    })?;
    Ok(Ran {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn gt_logins(cwd: &Path) -> Result<Vec<Login>, Failure> {
    gt_logins_with_cancel(cwd, &|| false)
}

fn gt_logins_with_cancel(cwd: &Path, cancelled: &dyn Fn() -> bool) -> Result<Vec<Login>, Failure> {
    let mut command = Command::new("gt");
    command
        .args(["auth", "status", "--json", "host,user,active"])
        .current_dir(cwd);
    let status = read_output(
        spawn_read_with_cancel(command, TIMEOUT, cancelled),
        cancelled,
    )?;
    if status.code != Some(0) {
        // With --json gt exits 0 even signed out. One that also rejects `version` is another
        // program of that name, such as Graphite's CLI.
        let mut command = Command::new("gt");
        command.arg("version").current_dir(cwd);
        let version = read_output(
            spawn_read_with_cancel(command, TIMEOUT, cancelled),
            cancelled,
        )?;
        return Err(if version.code == Some(0) {
            failure(
                "failed",
                "`gt auth status` failed. Run it on the T3 Code server to see what gt reports.",
            )
        } else {
            failure(
                "missing-tool",
                "The `gt` on this server's PATH is not the Gitea CLI. Install Forgejo CLI (`fj` 0.6 or later) or Gitea CLI (`gt` 2.0 or later) and retry.",
            )
        });
    }
    Ok(parse_gt_logins(&status.stdout))
}

fn parse_gt_logins(raw: &str) -> Vec<Login> {
    let accounts: Vec<Value> = serde_json::from_str(raw).unwrap_or_default();
    accounts
        .iter()
        .filter_map(|account| {
            Some(Login {
                name: account["user"].as_str()?.to_owned(),
                url: account["host"].as_str()?.to_owned(),
                default: account["active"] == true,
                ssh_host: None,
            })
        })
        .collect()
}

/// Stale credentials from an uninstalled fj must not disable an available gt login.
fn fj_absent(cwd: &Path) -> bool {
    matches!(run("fj", cwd, &["version"], None), Err(gone) if gone.reason == "missing-tool")
}

fn fj_version_with_cancel(cwd: &Path, cancelled: &dyn Fn() -> bool) -> Result<Ran, Failure> {
    let mut command = Command::new("fj");
    command.arg("version").current_dir(cwd);
    read_output(
        spawn_read_with_cancel(command, TIMEOUT, cancelled),
        cancelled,
    )
}

fn hostname(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    Some(url.host_str()?.to_ascii_lowercase())
}

type SignIns = fn(&Path, &str, &Remote) -> Result<Vec<Login>, Failure>;

fn fj_sign_ins(cwd: &Path, remote_url: &str, _: &Remote) -> Result<Vec<Login>, Failure> {
    let stored = read_storage().and_then(|raw| {
        let Some(raw) = raw else {
            return Ok(Vec::new());
        };
        let logins = fj_logins(&parse_keys(&raw)?, Some(remote_url));
        Ok(aliased(logins, &parse_aliases(&raw)?))
    });
    match stored {
        Err(_) if fj_absent(cwd) => Ok(Vec::new()),
        stored => stored,
    }
}

fn gt_sign_ins(cwd: &Path, _: &str, remote: &Remote) -> Result<Vec<Login>, Failure> {
    let mut logins = gt_logins(cwd)?;
    let Some(wanted) = &remote.ssh_hostname else {
        return Ok(logins);
    };
    // Only an instance's `ssh_host` setting maps an SSH alias to it. One named after the
    // remote matches without it; every other instance is asked.
    let mut aliases: HashMap<String, Option<String>> = HashMap::new();
    for login in &mut logins {
        if hostname(&login.url).as_ref() == Some(wanted) {
            continue;
        }
        if !aliases.contains_key(&login.url) {
            let args = ["config", "get", "ssh_host", "--host", &login.url];
            let ran = run("gt", cwd, &args, None)?;
            let alias = (ran.code == Some(0))
                .then(|| ran.stdout.trim().to_owned())
                .filter(|alias| !alias.is_empty());
            aliases.insert(login.url.clone(), alias);
        }
        login.ssh_host = aliases[&login.url].clone();
    }
    Ok(logins)
}

/// The server of the `fj` or `gt` login that serves a remote, as Node's `refineUnknownRemote`
/// finds it. An error means a CLI that might have claimed the remote could not answer.
pub(crate) fn server_of(cwd: &Path, remote_url: &str) -> Result<Option<String>, Failure> {
    let Some(remote) = parse_git_remote(remote_url) else {
        return Ok(None);
    };
    let mut unanswered = None;
    for sign_ins in [fj_sign_ins as SignIns, gt_sign_ins] {
        match sign_ins(cwd, remote_url, &remote) {
            Ok(logins) => {
                if let Some(login) = match_login(&logins, &remote, false) {
                    return Ok(Some(login.url));
                }
            }
            Err(error) if error.reason == "missing-tool" => {}
            Err(error) => {
                unanswered.get_or_insert(error);
            }
        }
    }
    unanswered.map_or(Ok(None), Err)
}

/// `fj whoami` renews an expired OAuth token, so it runs before the stored one is used; the
/// check is remembered briefly, one at a time.
fn authenticate(login: &Login, cancelled: &dyn Fn() -> bool) -> Result<String, Failure> {
    static CHECKED: LazyLock<Mutex<HashMap<String, (String, Instant)>>> =
        LazyLock::new(Mutex::default);
    let mut checked = loop {
        if cancelled() {
            return Err(failure("failed", "git command canceled"));
        }
        match CHECKED.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10))
            }
        }
    };
    let token = read_keys()?.remove(&login.name);
    if let (Some(token), Some((seen, at))) = (&token, checked.get(&login.url))
        && seen == token
        && at.elapsed() < Duration::from_secs(30)
    {
        return Ok(token.clone());
    }
    // fj reads the cwd repository even with --host and fails on an unborn branch.
    let home = std::env::home_dir().unwrap_or_else(std::env::temp_dir);
    let mut command = Command::new("fj");
    command
        .args(["--host", &login.url, "whoami"])
        .current_dir(home);
    let ran = read_output(
        spawn_read_with_cancel(command, TIMEOUT, cancelled),
        cancelled,
    )?;
    if ran.code != Some(0) {
        return Err(failure("failed", "Forgejo CLI command failed."));
    }
    let token = read_keys()?.remove(&login.name).ok_or_else(|| {
        failure(
            "unauthenticated",
            "fj has no credentials for this server. Authenticate again with fj.",
        )
    })?;
    checked.insert(login.url.clone(), (token.clone(), Instant::now()));
    Ok(token)
}

/// The server a request goes to, and how it is signed.
struct Server {
    base: String,
    /// fj's token; `None` sends through `gt` as this user.
    token: Option<String>,
    user: String,
    repository: String,
}

fn resolve(
    cwd: &Path,
    host: &str,
    scope: &str,
    host_only: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Server, Failure> {
    let mut command = Command::new("git");
    command.args(["remote", "-v"]).current_dir(cwd);
    let listing = read_output(
        spawn_read_with_cancel(command, TIMEOUT, cancelled),
        cancelled,
    )?;
    let remote_url = remote_of(&listing.stdout, host);
    let mut remote = remote_url
        .as_deref()
        .and_then(parse_remote)
        .unwrap_or_else(|| Remote {
            host: host.to_owned(),
            path: String::new(),
            ssh_hostname: None,
        });
    remote.host = host.to_owned();
    let host_only = host_only || remote.path.is_empty();
    let keys = read_keys();
    let fj = match keys {
        Ok(keys) => fj_logins(&keys, remote_url.as_deref()),
        Err(unreadable) => {
            let version = fj_version_with_cancel(cwd, cancelled);
            if cancelled() {
                return Err(failure("failed", "git command canceled"));
            }
            if !version.is_err_and(|error| error.reason == "missing-tool") {
                return Err(unreadable);
            }
            Vec::new()
        }
    };
    let mut login = match_login(&fj, &remote, host_only);
    if login.is_none()
        && fj
            .iter()
            .any(|one| match_login(std::slice::from_ref(one), &remote, host_only).is_some())
    {
        match fj_version_with_cancel(cwd, cancelled) {
            Ok(_) => {
                return Err(failure(
                    "unauthenticated",
                    "Multiple fj logins match this repository. Specify its full server URL.",
                ));
            }
            Err(error) if error.reason != "missing-tool" => return Err(error),
            Err(_) => {}
        }
    }
    let mut token = None;
    if let Some(found) = &login {
        match authenticate(found, cancelled) {
            Ok(found) => token = Some(found),
            Err(error) if error.reason == "missing-tool" => login = None,
            Err(error) => return Err(error),
        }
    }
    if login.is_none() {
        login = match_login(&gt_logins_with_cancel(cwd, cancelled)?, &remote, host_only);
    }
    let login = login.ok_or_else(|| failure("unauthenticated", NO_LOGIN))?;
    let base = login.url.trim_end_matches('/').to_owned();
    let repository = if host_only && scope.is_empty() {
        String::new()
    } else {
        repository_below(&base, scope)?
    };
    Ok(Server {
        base,
        token,
        user: login.name,
        repository,
    })
}

/// A repository identity keeps the server's mount path; API routes do not.
fn repository_below(base: &str, scope: &str) -> Result<String, Failure> {
    let mount = parse_remote(base).map_or_else(String::new, |url| url.path);
    let below = (!mount.is_empty() && scope.split('/').count() > 2)
        .then(|| scope.strip_prefix(&format!("{mount}/")))
        .flatten()
        .unwrap_or(scope);
    let parts: Vec<&str> = below.split('/').collect();
    let named = |part: &&str| {
        !part.is_empty() && !matches!(*part, "." | "..") && !part.contains(char::is_whitespace)
    };
    if parts.len() != 2 || !parts.iter().all(named) {
        return Err(failure(
            "failed",
            "Specify a Forgejo repository as owner/repository or its full server URL.",
        ));
    }
    Ok(below.to_owned())
}

fn repos(repository: &str) -> String {
    let parts: Vec<String> = repository
        .split('/')
        .map(super::super::gitlab::encode)
        .collect();
    format!("repos/{}", parts.join("/"))
}

/// The path with the scope's repository replaced by the one the server's API knows.
fn rerouted(path: &str, scope: &str, repository: &str) -> String {
    if scope.is_empty() || scope == repository {
        return path.to_owned();
    }
    match path.strip_prefix(&repos(scope)) {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '?']) => {
            format!("{}{rest}", repos(repository))
        }
        _ => path.to_owned(),
    }
}

/// An answer as the tracker reads it: the body, and the headers that page a listing.
fn answer(body: String, link: Option<&str>, total: Option<&str>) -> Value {
    json!({"body":body,"link":link,"total":total.and_then(|t| t.trim().parse::<u64>().ok())})
}

fn refusal(status: u16, detail: String) -> Failure {
    failure(
        match status {
            401 => "unauthenticated",
            403 => "forbidden",
            404 => "not-found",
            429 => "rate-limited",
            _ => "failed",
        },
        detail,
    )
}

/// `path` against `from`, only while it stays below the API base, so the token never leaves it.
fn api_url(base: &Url, path: &str, from: &Url) -> Option<Url> {
    let url = from.join(path).ok()?;
    (url.origin() == base.origin()
        && url.path().starts_with(base.path())
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn request_fj(
    base: &str,
    token: &str,
    path: &str,
    method: &str,
    body: Option<&str>,
) -> Result<Value, Failure> {
    let invalid = || failure("failed", "Invalid Forgejo API path.");
    let api = Url::parse(&format!("{base}/api/v1/")).map_err(|_| invalid())?;
    let mut url = api_url(&api, path, &api).ok_or_else(invalid)?;
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(TIMEOUT)
        .build();
    let send = |url: &Url| {
        let request = agent
            .request_url(method, url)
            .set("Authorization", &format!("token {token}"));
        match body {
            Some(body) => request
                .set("Content-Type", "application/json")
                .send_string(body),
            None => request.call(),
        }
        .or_else(|error| match error {
            ureq::Error::Status(_, response) => Ok(response),
            ureq::Error::Transport(_) => Err(failure("failed", "Forgejo API request failed.")),
        })
    };
    let mut response = send(&url)?;
    // Forgejo redirects a renamed repository's API paths before running the handler, so the
    // same method and body are sent again.
    for _ in 0..5 {
        let next = matches!(response.status(), 301 | 302 | 307 | 308)
            .then(|| api_url(&api, response.header("location")?, &url))
            .flatten();
        let Some(next) = next else {
            break;
        };
        url = next;
        response = send(&url)?;
    }
    let status = response.status();
    let link = response.header("link").map(str::to_owned);
    let total = response.header("x-total-count").map(str::to_owned);
    let mut bytes = Vec::new();
    let read = response
        .into_reader()
        .take(BODY_LIMIT + 1)
        .read_to_end(&mut bytes);
    let text = String::from_utf8(bytes)
        .ok()
        .filter(|text| read.is_ok() && text.len() as u64 <= BODY_LIMIT)
        .ok_or_else(|| {
            failure(
                "failed",
                "Forgejo returned an oversized or invalid response.",
            )
        })?;
    fj_answer(status, text, link, total)
}

fn fj_answer(
    status: u16,
    text: String,
    link: Option<String>,
    total: Option<String>,
) -> Result<Value, Failure> {
    if !(200..300).contains(&status) {
        let detail = match (status, text.is_empty()) {
            (404, _) => "Forgejo repository or pull request was not found.".to_owned(),
            (_, false) => format!("Forgejo API request failed (HTTP {status}): {text}"),
            _ => format!(
                "Forgejo API request failed (HTTP {status}). Check this server's fj credentials and permissions."
            ),
        };
        return Err(refusal(status, detail));
    }
    Ok(answer(text, link.as_deref(), total.as_deref()))
}

fn read_fj(
    base: &str,
    token: &str,
    path: &str,
    body: Option<&str>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, Failure> {
    let invalid = || failure("failed", "Invalid Forgejo API path.");
    let api = Url::parse(&format!("{base}/api/v1/")).map_err(|_| invalid())?;
    let mut url = api_url(&api, path, &api).ok_or_else(invalid)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| failure("failed", "Forgejo API request failed."))?;
    let result = runtime.block_on(async {
        let read = async {
            let client = reqwest::Client::builder()
                .tls_backend_preconfigured(
                    rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
                        rustls::crypto::ring::default_provider(),
                    ))
                    .with_safe_default_protocol_versions()
                    .map_err(|_| invalid())?
                    .with_root_certificates(rustls::RootCertStore::from_iter(
                        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
                    ))
                    .with_no_client_auth(),
                )
                .timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| failure("failed", "Forgejo API request failed."))?;
            for hop in 0..=5 {
                let mut request = client
                    .get(url.clone())
                    .header("Authorization", format!("token {token}"));
                if let Some(body) = body {
                    request = request
                        .header("Content-Type", "application/json")
                        .body(body.to_owned());
                }
                let mut response = request
                    .send()
                    .await
                    .map_err(|_| failure("failed", "Forgejo API request failed."))?;
                let status = response.status().as_u16();
                if hop < 5 && matches!(status, 301 | 302 | 307 | 308) {
                    if let Some(next) = response
                        .headers()
                        .get("location")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| api_url(&api, v, &url))
                    {
                        url = next;
                        continue;
                    }
                }
                let header = |name: &str| {
                    response
                        .headers()
                        .get(name)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned)
                };
                let link = header("link");
                let total = header("x-total-count");
                let oversized = || {
                    failure(
                        "failed",
                        "Forgejo returned an oversized or invalid response.",
                    )
                };
                if response.content_length().is_some_and(|n| n > BODY_LIMIT) {
                    return Err(oversized());
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(|_| oversized())? {
                    if chunk.len() > BODY_LIMIT as usize - bytes.len() {
                        return Err(oversized());
                    }
                    bytes.extend_from_slice(&chunk);
                }
                return fj_answer(
                    status,
                    String::from_utf8(bytes).map_err(|_| oversized())?,
                    link,
                    total,
                );
            }
            unreachable!()
        };
        tokio::pin!(read);
        loop {
            if cancelled() {
                return Err(failure("failed", "git command canceled"));
            }
            tokio::select! {
                result = &mut read => return result,
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    });
    // shortcut: OS DNS work can outlive cancellation; use async DNS if resolver teardown must be awaited.
    runtime.shutdown_timeout(Duration::from_millis(100));
    result
}

/// What `gt api --include` printed: the response head on stderr, the body on stdout.
fn gt_answer(ran: &Ran) -> Result<Value, Failure> {
    let header = |name: &str| {
        ran.stderr.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    };
    let status: u16 = ran
        .stderr
        .lines()
        .find_map(|line| {
            line.strip_prefix("HTTP/")?
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()
        })
        .unwrap_or(0);
    if (200..300).contains(&status) && ran.code == Some(0) {
        return Ok(answer(
            ran.stdout.clone(),
            header("link"),
            header("x-total-count"),
        ));
    }
    // Exit code 4 without a response: gt holds no usable credential for this server.
    let signed_out = status == 0 && ran.code == Some(4);
    let body = ran.stdout.trim();
    let detail = match status {
        _ if signed_out || matches!(status, 401 | 403) => {
            "Forgejo denied access. Check this server's `gt auth status` credentials and permissions.".to_owned()
        }
        404 => "Forgejo repository or pull request was not found.".to_owned(),
        429 => "Forgejo API rate limit exceeded.".to_owned(),
        0 => "Forgejo API request failed without an HTTP status.".to_owned(),
        ..300 => format!("Forgejo CLI failed after the server answered (HTTP {status})."),
        _ if body.is_empty() => format!("Forgejo API request failed (HTTP {status})."),
        _ => format!("Forgejo API request failed (HTTP {status}): {body}"),
    };
    Err(refusal(if signed_out { 401 } else { status }, detail))
}

/// One request against the scope's server, as `{method, body}` describes it.
pub(super) fn send(
    cwd: &Path,
    host: &str,
    scope: &str,
    path: &str,
    options: &Value,
) -> Result<Value, Failure> {
    send_with_cancel(cwd, host, scope, path, options, &|| false)
}

pub(super) fn send_with_cancel(
    cwd: &Path,
    host: &str,
    scope: &str,
    path: &str,
    options: &Value,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, Failure> {
    let method = options["method"].as_str().unwrap_or("GET");
    let body = (!options["body"].is_null()).then(|| options["body"].to_string());
    let never = || false;
    let cancelled = if method == "GET" { cancelled } else { &never };
    let server = resolve(
        cwd,
        host,
        scope,
        path == "user" && method == "GET",
        cancelled,
    )?;
    let path = rerouted(path, scope, &server.repository);
    if let Some(token) = &server.token {
        return if method == "GET" {
            read_fj(&server.base, token, &path, body.as_deref(), cancelled)
        } else {
            request_fj(&server.base, token, &path, method, body.as_deref())
        };
    }
    let url = format!("{}/api/v1/{path}", server.base);
    let mut args = vec!["api", "--include", "--host", &server.base];
    if !server.user.is_empty() {
        args.extend(["--user", &server.user]);
    }
    args.extend(["--method", method]);
    if body.is_some() {
        args.extend(["--input", "-"]);
    }
    args.push(&url);
    let ran = if method == "GET" && body.is_none() {
        let mut command = Command::new("gt");
        command.args(&args).current_dir(cwd);
        read_output(
            spawn_read_with_cancel(command, TIMEOUT, cancelled),
            cancelled,
        )
    } else {
        run_with_cancel("gt", cwd, &args, body.as_deref(), cancelled)
    }?;
    gt_answer(&ran)
}

#[cfg(test)]
mod tests;
