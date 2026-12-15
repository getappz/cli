use super::effective_saved_settings;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    io::{self, Read},
    path::Path,
    process::{Command, Stdio},
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

mod accounts;
mod shell;

struct Probe {
    kind: &'static str,
    label: &'static str,
    exe: &'static str,
    version: &'static [&'static str],
    auth: &'static [&'static str],
    hint: &'static str,
}
const fn probe(
    kind: &'static str,
    label: &'static str,
    exe: &'static str,
    version: &'static [&'static str],
    auth: &'static [&'static str],
    hint: &'static str,
) -> Probe {
    Probe {
        kind,
        label,
        exe,
        version,
        auth,
        hint,
    }
}
const VCS: &[Probe] = &[
    probe(
        "git",
        "Git",
        "git",
        &["--version"],
        &[],
        "Install Git from https://git-scm.com/downloads or with your package manager.",
    ),
    probe(
        "jj",
        "Jujutsu",
        "jj",
        &["--version"],
        &[],
        "Install Jujutsu with `brew install jj` or from https://github.com/jj-vcs/jj.",
    ),
];
const FORGEJO: &str = "Install `fj` 0.6 or later from https://codeberg.org/forgejo-contrib/forgejo-cli and run `fj --host <server-url> auth add-token`, or install `gt` 2.0 or later from https://gitea.com/gitea/cli and run `gt auth login --host <server-url>` for each Forgejo or Gitea server.";
const FJ: Probe = probe(
    "forgejo",
    "Forgejo / Gitea",
    "fj",
    &["version"],
    &["auth", "list"],
    FORGEJO,
);
const PROVIDERS: &[Probe] = &[
    probe(
        "github",
        "GitHub",
        "gh",
        &["--version"],
        &["auth", "status", "--json", "hosts"],
        "Install the GitHub command-line tool (`gh`) via https://cli.github.com/ or your package manager (for example `brew install gh`).",
    ),
    probe(
        "cursor-origin",
        "Cursor Origin",
        "origin",
        &["--version"],
        &["auth", "status", "--json"],
        "Install the Origin CLI with `curl -fsSL https://downloads.cursor.com/origin/install.sh | sh`, then run `origin auth login`.",
    ),
    probe(
        "gitlab",
        "GitLab",
        "glab",
        &["--version"],
        &["auth", "status"],
        "Install the GitLab command-line tool (`glab`) from https://gitlab.com/gitlab-org/cli or your package manager (for example `brew install glab`).",
    ),
    probe(
        "gitcafe",
        "GitCafe",
        "cafe",
        &["--version"],
        &[
            "--host",
            "https://git.cafe/api",
            "--no-input",
            "--no-update-check",
            "auth",
            "status",
            "--json",
        ],
        "Install the GitCafe CLI with `bun install -g @gitcafe/cli`, then run `cafe auth login --host https://git.cafe/api`, save a token in Settings, or set CAFE_TOKEN on the server.",
    ),
    probe(
        "tanstack-source",
        "TanStack Source",
        "src",
        &[],
        &["auth", "status"],
        "Install the TanStack Source CLI with `curl -fsSL https://source.tanstack.com/install | sh`, then run `src auth login --web --hostname source.tanstack.com`, save a token in Settings, or set SRC_TOKEN on the server.",
    ),
    probe(
        "forgejo",
        "Forgejo / Gitea",
        "gt",
        &["version"],
        &[
            "auth",
            "status",
            "--verify",
            "--json",
            "host,user,active,verified,error",
        ],
        FORGEJO,
    ),
    probe(
        "bitbucket",
        "Bitbucket",
        "",
        &[],
        &[],
        "Add a Bitbucket token in Settings → Source control & issues.",
    ),
    probe(
        "azure-devops",
        "Azure DevOps",
        "az",
        &["--version"],
        &["account", "show", "--query", "user.name", "-o", "tsv"],
        "Install the Azure command-line tools (`az`), then enable Azure DevOps support with `az extension add --name azure-devops`.",
    ),
];

fn option(s: Option<&str>) -> Value {
    match s.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => json!({"_tag":"Some","value":s}),
        None => json!({"_tag":"None"}),
    }
}
fn auth(status: &str, account: Option<&str>, host: Option<&str>, detail: Option<&str>) -> Value {
    json!({"status":status,"account":option(account),"host":option(host),"detail":option(detail)})
}
pub(in crate::serve) struct Output {
    pub(in crate::serve) ok: bool,
    pub(in crate::serve) code: Option<i32>,
    pub(in crate::serve) out: String,
    pub(in crate::serve) err: String,
}
fn drain(pipe: impl Read + Send + 'static, bytes: u64) -> mpsc::Receiver<String> {
    let (send, recv) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut pipe = pipe;
        let _ = (&mut pipe).take(bytes).read_to_end(&mut buf);
        let _ = io::copy(&mut pipe, &mut io::sink());
        let _ = send.send(String::from_utf8_lossy(&buf).into_owned());
    });
    recv
}
fn run(spec: &Probe, args: &[&str], settings: &Value) -> io::Result<Output> {
    // Only PATH entries are eligible. Windows also searches the current directory for bare names.
    let exts = if cfg!(windows) {
        env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .map(str::to_owned)
            .collect()
    } else {
        vec![String::new()]
    };
    let shell = shell::environment();
    let exe = env::split_paths(&shell.path)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| {
            exts.iter()
                .map(|ext| dir.join(format!("{}{ext}", spec.exe)))
                .find(|p| executable(p))
        })
        .ok_or(io::ErrorKind::NotFound)?;
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env("PATH", &shell.path)
        .envs(shell.variables)
        .env("NO_COLOR", "1");
    if spec.exe == "glab" {
        let default = gitlab_host(env::var("GITLAB_HOST").ok().as_deref());
        if !gitlab_token_in_scope(args, default.as_deref()) {
            for key in GITLAB_TOKENS {
                cmd.env(key, "");
            }
        }
    }
    if spec.exe == "cafe"
        && let Some(token) = settings["token"].as_str().filter(|s| !s.is_empty())
    {
        cmd.env("CAFE_TOKEN", token);
    }
    if spec.exe == "src" {
        cmd.env("SRC_NO_TELEMETRY", "1");
    }
    let limit = Duration::from_secs(if spec.exe == "az" { 120 } else { 5 });
    capture(&mut cmd, limit, 8000)
}

/// PATH as the login shell has it, for tools a server started from a desktop would not find.
pub(in crate::serve) fn host_path() -> std::ffi::OsString {
    shell::environment().path
}

/// What `glab auth status` says about one host, both output streams together.
pub(in crate::serve) fn gitlab_auth_status(host: &str) -> io::Result<String> {
    let glab = PROVIDERS
        .iter()
        .find(|spec| spec.exe == "glab")
        .ok_or(io::ErrorKind::NotFound)?;
    let args = ["auth", "status", "--hostname", host];
    run(glab, &args, &Value::Null).map(|output| format!("{}\n{}", output.out, output.err))
}

fn executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    metadata.is_file()
}

const GITLAB_TOKENS: [&str; 3] = ["GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN"];

fn gitlab_host(value: Option<&str>) -> Option<String> {
    let name = value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gitlab.com");
    let authority = name
        .split_once("://")
        .map_or(name, |(_, v)| v)
        .split('/')
        .next()?;
    if authority.is_empty()
        || authority.starts_with('-')
        || !authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        return None;
    }
    Some(authority.to_ascii_lowercase())
}

fn gitlab_token_in_scope(args: &[&str], default: Option<&str>) -> bool {
    args.windows(2)
        .any(|pair| pair[0] == "--hostname" && Some(pair[1]) == default)
}

/// Runs a command to its end or its limit, then kills whatever it left running.
pub(in crate::serve) fn capture(
    cmd: &mut Command,
    limit: Duration,
    bytes: u64,
) -> io::Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut tree = crate::provider_run::Tree::new(cmd)?;
    let out = drain(tree.child_mut().stdout.take().unwrap(), bytes);
    let err = drain(tree.child_mut().stderr.take().unwrap(), bytes);
    let start = Instant::now();
    loop {
        match tree.try_wait() {
            Ok(Some(status)) => {
                return Ok(Output {
                    ok: status.success(),
                    code: status.code(),
                    out: out
                        .recv_timeout(Duration::from_millis(250))
                        .unwrap_or_default(),
                    err: err
                        .recv_timeout(Duration::from_millis(250))
                        .unwrap_or_default(),
                });
            }
            Ok(None) if start.elapsed() < limit => thread::sleep(Duration::from_millis(10)),
            result => {
                return Err(result.err().unwrap_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("timed out after {}ms", limit.as_millis()),
                    )
                }));
            }
        }
    }
}
fn first(s: &str) -> Option<&str> {
    s.lines().map(str::trim).find(|s| !s.is_empty())
}

fn discover(spec: &Probe, host: &Value) -> Value {
    let mut item = json!({"kind":spec.kind,"label":spec.label,"status":"missing","version":option(None),"installHint":spec.hint,"detail":option(None)});
    if spec.kind == "bitbucket" {
        item["status"] = "available".into();
        item["auth"] = accounts::bitbucket(host);
        return item;
    }
    item["executable"] = spec.exe.into();
    let vcs = spec.auth.is_empty();
    if vcs {
        item["implemented"] = (spec.kind == "git").into();
    }
    let auth_only = spec.version.is_empty();
    // Azure's two probes can each take minutes. Only gt's identity must be established first.
    let (version, auth_probe) = thread::scope(|scope| {
        let parallel = (!vcs && !auth_only && spec.exe != "gt")
            .then(|| scope.spawn(|| run(spec, spec.auth, host)));
        let version = run(spec, if auth_only { spec.auth } else { spec.version }, host);
        (version, parallel.map(|task| task.join().unwrap()))
    });
    let mut auth_value = auth("unknown", None, None, Some(spec.hint));
    match version {
        Ok(output) if output.ok || auth_only => {
            item["status"] = "available".into();
            if !auth_only {
                item["version"] = option(first(&output.out).or_else(|| first(&output.err)));
            }
            if !vcs {
                auth_value = if auth_only {
                    accounts::parse(spec, &output, host)
                } else {
                    auth_probe
                        .unwrap_or_else(|| run(spec, spec.auth, host))
                        .map(|o| accounts::parse(spec, &o, host))
                        .unwrap_or_else(|e| auth("unknown", None, None, Some(&e.to_string())))
                };
                if spec.exe == "glab" && auth_value["status"] == "unauthenticated" {
                    let default = gitlab_host(env::var("GITLAB_HOST").ok().as_deref());
                    let mut retries = vec![vec!["auth", "status", "--all"]];
                    if GITLAB_TOKENS
                        .iter()
                        .any(|k| env::var(k).is_ok_and(|s| !s.trim().is_empty()))
                        && let Some(host) = default.as_deref()
                    {
                        retries.push(vec!["auth", "status", "--hostname", host]);
                    }
                    for args in retries {
                        if let Ok(o) = run(spec, &args, host) {
                            let retry = accounts::parse(spec, &o, host);
                            if retry["status"] == "authenticated" {
                                auth_value = retry;
                                break;
                            }
                        }
                    }
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        failure => {
            let rejected = failure.is_ok();
            let outcome = match failure {
                Ok(o) => format!("exited with status {}", o.code.unwrap_or(-1)),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => e.to_string(),
                Err(_) => "failed".to_owned(),
            };
            let detail = format!("`{} {}` {outcome}", spec.exe, spec.version.join(" "));
            item["detail"] = option(Some(&detail));
            if spec.exe != "gt" || !rejected {
                item["installHint"] = format!(
                    "{detail}. Check the `{}` that the server's PATH resolves.",
                    spec.exe
                )
                .into();
            }
            auth_value = auth("unknown", None, None, item["installHint"].as_str());
        }
    }
    if !vcs {
        item["auth"] = auth_value;
    }
    item
}
fn feature(name: &str) -> Option<String> {
    let list = env::var("T3CODE_FEATURE_FLAGS").ok().or_else(|| {
        shell::environment()
            .variables
            .get("T3CODE_FEATURE_FLAGS")
            .cloned()
    })?;
    flag_in(&list, name)
}
const TRUE: [&str; 5] = ["true", "yes", "on", "1", "y"];
const FALSE: [&str; 5] = ["false", "no", "off", "0", "n"];
/// Node's `FeatureFlags`: the last entry of a name wins, and one unreadable boolean turns every
/// flag off.
fn flag_in(list: &str, name: &str) -> Option<String> {
    let flags: std::collections::HashMap<&str, &str> = list
        .split(',')
        .map(|entry| {
            let (k, v) = entry.split_once('=').unwrap_or((entry, "true"));
            (k.trim(), v.trim())
        })
        .collect();
    let readable = ["secret_providers", "tanstack_source"].iter().all(|flag| {
        flags
            .get(flag)
            .is_none_or(|v| TRUE.contains(v) || FALSE.contains(v))
    });
    readable.then(|| flags.get(name).map(|v| (*v).to_owned()))?
}
/// The saved `sourceControlHosts` settings with their secrets read back.
pub(in crate::serve) fn bitbucket_authorization(settings: &Value) -> Option<String> {
    accounts::bitbucket_credential(settings).map(|(header, _)| header)
}

pub(in crate::serve) fn host_settings(dir: &Path) -> Value {
    let mut hosts = effective_saved_settings(dir)["sourceControlHosts"].take();
    read_host_secrets(dir, &mut hosts);
    hosts
}

fn read_host_secrets(dir: &Path, hosts: &mut Value) {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as ENCODE};
    for (kind, field, domain) in [
        ("github", "tokens", Some("github.com")),
        ("github", "signIns", Some("github.com")),
        ("tanstack-source", "tokens", Some("source.tanstack.com")),
        ("gitcafe", "token", None),
        ("bitbucket", "accessToken", None),
        ("bitbucket", "apiToken", None),
    ] {
        let Some(value) = hosts.get_mut(kind).and_then(|host| host.get_mut(field)) else {
            continue;
        };
        let (value, suffix) = match domain {
            Some(name) => {
                let Some(slot) = value.get_mut(name) else {
                    continue;
                };
                (slot, format!("-{}", ENCODE.encode(name)))
            }
            None => (value, String::new()),
        };
        if value.as_str() == Some("••••••") {
            let file = format!(
                "source-control-{}-{}{suffix}.bin",
                ENCODE.encode(kind),
                ENCODE.encode(field)
            );
            *value = std::fs::read_to_string(dir.join("secrets").join(file))
                .unwrap_or_default()
                .into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gitlab_environment_token_only_reaches_the_explicit_default_host() {
        let host = gitlab_host(Some(" https://GitLab.Example:8443/group "));
        assert_eq!(host.as_deref(), Some("gitlab.example:8443"));
        for args in [
            &["auth", "status"][..],
            &["auth", "status", "--all"],
            &["auth", "status", "--hostname", "gitlab.com"],
        ] {
            assert!(!gitlab_token_in_scope(args, host.as_deref()));
        }
        assert!(gitlab_token_in_scope(
            &["auth", "status", "--hostname", "gitlab.example:8443"],
            host.as_deref()
        ));
        assert_eq!(gitlab_host(Some("--unexpected")), None);
    }

    #[test]
    fn stalled_probe_reaches_deadline() {
        #[cfg(windows)]
        let mut cmd = {
            let mut cmd = Command::new("ping.exe");
            cmd.args(["-n", "10", "127.0.0.1"]);
            cmd
        };
        #[cfg(unix)]
        let mut cmd = {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "sleep 10"]);
            cmd
        };
        let start = Instant::now();
        assert!(
            matches!(capture(&mut cmd,Duration::from_millis(150),8000),Err(e) if e.kind()==io::ErrorKind::TimedOut)
        );
        assert!(start.elapsed() < Duration::from_secs(4));
    }
    #[test]
    fn feature_flags_read_as_node_reads_them() {
        for on in [
            "tanstack_source",
            " tanstack_source = yes ",
            "tanstack_source=0,tanstack_source=1",
        ] {
            let value = flag_in(on, "tanstack_source").unwrap();
            assert!(TRUE.contains(&value.as_str()), "{on}");
        }
        assert_eq!(flag_in("a=b=c", "a").as_deref(), Some("b=c"));
        assert_eq!(flag_in("", "tanstack_source"), None);
        for broken in [
            "tanstack_source,secret_providers=maybe",
            "github_app_client_id=x,tanstack_source=TRUE",
        ] {
            assert_eq!(flag_in(broken, "tanstack_source"), None, "{broken}");
            assert_eq!(flag_in(broken, "github_app_client_id"), None, "{broken}");
        }
    }

    #[test]
    fn discovery_hydrates_only_configured_redacted_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = dir.path().join("secrets");
        std::fs::create_dir(&secrets).unwrap();
        std::fs::write(
            secrets.join("source-control-Z2l0aHVi-dG9rZW5z-Z2l0aHViLmNvbQ.bin"),
            "fixture",
        )
        .unwrap();
        let mut hosts = json!({"github":{"tokens":{"github.com":"••••••"}},"gitcafe":{"token":"literal"},"bitbucket":{"apiToken":"••••••"}});
        read_host_secrets(dir.path(), &mut hosts);
        assert_eq!(hosts["github"]["tokens"]["github.com"], "fixture");
        assert_eq!(hosts["gitcafe"]["token"], "literal");
        assert_eq!(hosts["bitbucket"]["apiToken"], "");
    }
}

#[derive(Default)]
pub(in crate::serve) struct SourceControlDiscovery(Mutex<Option<DiscoverySnapshot>>);

struct DiscoverySnapshot {
    checked_at: Instant,
    settings_digest: [u8; 32],
    value: Value,
}

impl SourceControlDiscovery {
    pub(in crate::serve) fn read(&self, dir: &Path) -> Value {
        let mut snapshot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut settings = effective_saved_settings(dir);
        if let Some(hosts) = settings.get_mut("sourceControlHosts") {
            read_host_secrets(dir, hosts);
        }
        let hosts = &settings["sourceControlHosts"];
        let settings_digest: [u8; 32] = Sha256::digest(hosts.to_string()).into();
        // CLI installs and sign-ins outside T3 have no settings event to invalidate discovery.
        if let Some(previous) = &*snapshot
            && previous.settings_digest == settings_digest
            && previous.checked_at.elapsed() < Duration::from_secs(10)
        {
            return previous.value.clone();
        }
        let value = discover_source_control(hosts);
        if snapshot
            .as_ref()
            .is_some_and(|previous| previous.value != value)
        {
            crate::serve::forge_probe::forget();
        }
        *snapshot = Some(DiscoverySnapshot {
            checked_at: Instant::now(),
            settings_digest,
            value: value.clone(),
        });
        value
    }
}

/// Node offers TanStack Source only while its feature flag is on.
pub(in crate::serve) fn tanstack_source_enabled() -> bool {
    feature("tanstack_source").is_some_and(|v| TRUE.contains(&v.as_str()))
}

fn discover_source_control(hosts: &Value) -> Value {
    let (systems, providers) = thread::scope(|scope| {
        let systems: Vec<_> = VCS
            .iter()
            .map(|p| scope.spawn(move || discover(p, &Value::Null)))
            .collect();
        let providers: Vec<_> = PROVIDERS
            .iter()
            .filter(|p| p.exe != "src" || tanstack_source_enabled())
            .map(|p| {
                scope.spawn(move || {
                    let host = &hosts[p.kind];
                    let mut item = discover(p, host);
                    if p.exe == "gt" {
                        let fj = discover(&FJ, host);
                        if fj["status"] == "available"
                            && (item["status"] != "available"
                                || fj["auth"]["status"] == "authenticated")
                        {
                            item = fj;
                        }
                    }
                    if p.exe == "gh" || p.exe == "src" {
                        accounts::api_account(p, host, &mut item);
                    }
                    if p.exe == "gh"
                        && feature("github_app_client_id").is_some_and(|s| !s.is_empty())
                    {
                        item["appSignIn"] = true.into();
                    }
                    item
                })
            })
            .collect();
        (
            systems
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>(),
            providers
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>(),
        )
    });
    json!({"versionControlSystems":systems,"sourceControlProviders":providers})
}
