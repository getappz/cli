//! Running `git clone`: progress, cancel, and the SSH and HTTPS fallbacks Node makes.

use crate::provider_run::Tree;
use regex::Regex;
use std::{
    fs,
    io::{self, Read},
    path::Path,
    process::{Command, ExitStatus, Stdio},
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

const LFS_POLL: Duration = Duration::from_secs(2);
const MAX_LINE: usize = 64 * 1024;
const FAILED: &str = "The repository could not be cloned.";

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("valid clone pattern")
}

static PERCENT: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?s):\s+(\d+)%\s+\((\d+)/(\d+)\)(.*)$"));
static SINGLE_QUOTED_QUERY: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)'([a-z][a-z0-9+.-]*://[^\s?]*)\?.*'([\s:]|$)"));
static DOUBLE_QUOTED_QUERY: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"(?i)"([a-z][a-z0-9+.-]*://[^\s?]*)\?.*"([\s:]|$)"#));
static URL_QUERY: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\b([a-z][a-z0-9+.-]*://[^\s?]*)\?\S*"));
static USERINFO: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/?#]+@"));
static AUTH_REJECTED: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)(authentication failed|could not read Username|could not read Password|permission denied \([a-z-]+(,[a-z-]+)*\)|permission denied, please try again)",
    )
});
static HOST_KEY: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)host key verification failed"));
/// Git misreads `@` in a pathless URL's query as userinfo.
static PATHLESS_QUERY: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)^([a-z][a-z0-9+.-]*://[^/?#]+)\?"));
static SCP_URL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(?:[^@/\s]+@)?(\[[^\]@/\s]+\]|[^:/\s\[\]]+):(.+)$"));
static SSH_URL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^ssh://(?:[^/\s]*@)?(\[[^\]@/\s]+\]|[^@:/\s]+)(:\d+)?/(.+)$"));
static HTTPS_URL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^https?://(?:[^/\s]*@)?(\[[^\]@/\s]+\]|[^@:/\s]+)(:\d+)?/(.+)$"));

#[derive(Debug, PartialEq)]
pub(super) struct Progress {
    pub stage: &'static str,
    pub percent: Option<u64>,
    pub detail: Option<String>,
}

pub(super) fn parse_progress(line: &str) -> Option<Progress> {
    const STAGES: [(&str, &str); 8] = [
        ("remote: Enumerating objects", "counting"),
        ("remote: Counting objects", "counting"),
        ("remote: Compressing objects", "counting"),
        ("Receiving objects", "receiving"),
        ("Resolving deltas", "resolving"),
        ("Updating files", "checkout"),
        ("Checking out files", "checkout"),
        ("Filtering content", "checkout"),
    ];
    let line = line.trim();
    let stage = STAGES
        .iter()
        .find(|(prefix, _)| line.starts_with(prefix))?
        .1;
    let bare = Progress {
        stage,
        percent: None,
        detail: None,
    };
    let Some(found) = PERCENT.captures(line) else {
        return Some(bare);
    };
    let tail = found[4].trim_end();
    let tail = tail.strip_suffix(", done.").map_or(tail, str::trim_end);
    if !tail.is_empty() && !tail.starts_with(',') {
        return Some(bare);
    }
    let detail = tail.get(1..).unwrap_or_default().trim();
    Some(Progress {
        stage,
        percent: found[1].parse::<u64>().ok().map(|percent| percent.min(100)),
        detail: (!detail.is_empty() && detail != "done.").then(|| detail.to_owned()),
    })
}

/// Git prints nothing while an LFS object downloads; this reports the unfinished bytes.
fn lfs_progress(partial: u64, percent: Option<u64>) -> Progress {
    let size = if partial >= 1 << 30 {
        format!("{:.2} GiB", partial as f64 / f64::from(1 << 30))
    } else {
        format!("{:.1} MiB", partial as f64 / f64::from(1 << 20))
    };
    Progress {
        stage: "checkout",
        percent,
        detail: Some(format!("Downloading Git LFS objects: {size} in progress")),
    }
}

fn redact_text(text: &str) -> String {
    let text = SINGLE_QUOTED_QUERY.replace_all(text, "'$1'$2");
    let text = DOUBLE_QUOTED_QUERY.replace_all(&text, "\"$1\"$2");
    let text = URL_QUERY.replace_all(&text, "$1");
    USERINFO.replace_all(&text, "$1").into_owned()
}

/// A remote as clients may see it: without a login or a token.
pub(super) fn redact_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        return url.to_owned();
    };
    if parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none_or(str::is_empty)
    {
        return url.to_owned();
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.to_string()
}

struct CloneUrl {
    ssh: bool,
    host: String,
    path: String,
    custom_port: bool,
    scp: bool,
}

fn parse_url(url: &str) -> Option<CloneUrl> {
    let url = url.trim();
    let bytes = url.as_bytes();
    if bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
        && matches!(bytes.get(2), None | Some(b'/' | b'\\'))
    {
        return None;
    }
    for (pattern, ssh) in [(&SSH_URL, true), (&HTTPS_URL, false)] {
        if let Some(found) = pattern.captures(url) {
            return Some(CloneUrl {
                ssh,
                host: found[1].to_owned(),
                path: found[3].to_owned(),
                custom_port: found.get(2).is_some(),
                scp: false,
            });
        }
    }
    let found = SCP_URL.captures(url)?;
    (!found[2].starts_with("//")).then(|| CloneUrl {
        ssh: true,
        host: found[1].to_owned(),
        path: found[2].to_owned(),
        custom_port: false,
        scp: true,
    })
}

/// The same remote over the other protocol, or `None` when it cannot be rewritten safely.
fn rewrite(url: &str, ssh: bool) -> Option<String> {
    let parsed = parse_url(url)?;
    if parsed.ssh == ssh {
        return Some(url.trim().to_owned());
    }
    if parsed.custom_port || (parsed.scp && parsed.path.starts_with('/')) {
        return None;
    }
    // SCP reads a raw query or fragment as part of the repository path.
    if !parsed.ssh && url.contains(['?', '#']) {
        return None;
    }
    let host = parsed.host.to_ascii_lowercase();
    let parts: Vec<&str> = parsed.path.split('/').collect();
    // Azure's two transports use different hosts and paths.
    if parsed.ssh && host == "ssh.dev.azure.com" {
        return match parts[..] {
            ["v3", org, project, repo] => {
                Some(format!("https://dev.azure.com/{org}/{project}/_git/{repo}"))
            }
            _ => None,
        };
    }
    if !parsed.ssh && host == "dev.azure.com" {
        return match parts[..] {
            [org, project, "_git", repo] => {
                Some(format!("git@ssh.dev.azure.com:v3/{org}/{project}/{repo}"))
            }
            _ => None,
        };
    }
    let host = match host.as_str() {
        "bitbucket.org" | "ssh.bitbucket.org" | "altssh.bitbucket.org" if ssh => {
            "ssh.bitbucket.org".to_owned()
        }
        "bitbucket.org" | "ssh.bitbucket.org" | "altssh.bitbucket.org" => {
            "bitbucket.org".to_owned()
        }
        _ => parsed.host,
    };
    if ssh {
        let path = percent_encoding::percent_decode_str(&parsed.path)
            .decode_utf8()
            .ok()?;
        return Some(format!("git@{host}:{path}"));
    }
    // SCP paths are literal; URI paths already use percent escapes.
    let path = if parsed.scp {
        parts
            .iter()
            .map(|part| url::form_urlencoded::byte_serialize(part.as_bytes()).collect::<String>())
            .map(|part| part.replace('+', "%20"))
            .collect::<Vec<_>>()
            .join("/")
    } else {
        parsed.path.replace('#', "%23").replace('?', "%3F")
    };
    Some(format!("https://{host}/{path}"))
}

#[derive(Debug, PartialEq)]
pub(super) struct Fallback {
    ssh: bool,
    url: String,
}

/// An SSH rejection can be retried over HTTPS, where a credential helper may answer, and a
/// GitHub HTTPS rejection over SSH. A requested protocol or a login in the URL rules it out.
pub(super) fn fallback(
    requested: &str,
    clone_url: &str,
    repository: Option<(&str, &str)>,
) -> Option<Fallback> {
    let parsed = parse_url(clone_url)?;
    if parsed.ssh {
        if requested == "ssh" {
            return None;
        }
        let url = match repository {
            Some((https, ssh)) if ssh == clone_url => https.to_owned(),
            _ => rewrite(clone_url, false)?,
        };
        return (url != clone_url).then_some(Fallback { ssh: false, url });
    }
    let host = parsed.host.to_ascii_lowercase();
    let github = host == "github.com"
        || host.ends_with(".ghe.com")
        || host.split('.').any(|label| label == "github");
    let plain = clone_url
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
        && redact_url(clone_url) == clone_url;
    if requested == "https" || !github || !plain {
        return None;
    }
    let url = rewrite(clone_url, true)?;
    (url != clone_url).then_some(Fallback { ssh: true, url })
}

struct Failure {
    detail: String,
    auth: bool,
    host_key: bool,
}

fn failure(detail: impl Into<String>) -> Failure {
    Failure {
        detail: detail.into(),
        auth: false,
        host_key: false,
    }
}

/// Sends each line git writes, taking a bare carriage return as the end of a redraw.
fn read_lines(mut from: impl Read, to: mpsc::Sender<String>) {
    let mut chunk = [0; 4096];
    let mut line = Vec::new();
    let send = |line: &mut Vec<u8>| {
        let sent = line.is_empty() || to.send(String::from_utf8_lossy(line).into_owned()).is_ok();
        line.clear();
        sent
    };
    loop {
        let count = match from.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        for &byte in &chunk[..count] {
            if byte == b'\r' || byte == b'\n' {
                if !send(&mut line) {
                    return;
                }
            } else if line.len() < MAX_LINE {
                line.push(byte);
            }
        }
    }
    send(&mut line);
}

fn partial_bytes(destination: &Path) -> u64 {
    fs::read_dir(destination.join(".git").join("lfs").join("incomplete"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.metadata().ok())
        .map(|metadata| metadata.len())
        .sum()
}

fn clone_once(
    url: &str,
    ssh_fallback: bool,
    destination: &Path,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(Progress),
) -> Result<(), Failure> {
    let (Some(parent), Some(name)) = (destination.parent(), destination.file_name()) else {
        return Err(failure(FAILED));
    };
    let url = PATHLESS_QUERY.replace(url, "$1/?");
    let mut command = Command::new("git");
    command
        .args(["clone", "--progress", "--", url.as_ref()])
        .arg(name)
        .current_dir(parent)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        // Piped progress at once, no credential prompt that would hang, and English lines.
        .env("GIT_PROGRESS_DELAY", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LANGUAGE", "C");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(key);
    }
    if ssh_fallback {
        command
            .env("SSH_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never");
    }
    // Dropping the tree kills git and its transport helpers.
    let mut tree = Tree::new(&mut command).map_err(|_| failure(FAILED))?;
    let Some(stderr) = tree.child_mut().stderr.take() else {
        return Err(failure(FAILED));
    };
    let (send, lines) = mpsc::channel();
    thread::spawn(move || read_lines(stderr, send));

    let mut tail: Vec<String> = Vec::new();
    let (mut auth, mut host_key) = (false, false);
    let mut filter_percent = None;
    let (mut polled, mut partial) = (Instant::now(), 0);
    let mut status: Option<ExitStatus> = None;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(failure(FAILED));
        }
        match lines.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                if let Some(progress) = parse_progress(&line) {
                    if line.trim_start().starts_with("Filtering content") {
                        filter_percent = progress.percent;
                    }
                    report(progress);
                } else {
                    let line = line.trim();
                    if !line.is_empty() && !line.starts_with("Cloning into") {
                        auth |= AUTH_REJECTED.is_match(line);
                        host_key |= HOST_KEY.is_match(line);
                        // The tail is shown to the user, and git echoes remotes in it.
                        tail.push(redact_text(line));
                        if tail.len() > 4 {
                            tail.remove(0);
                        }
                    }
                }
            }
            // A process git left behind may hold the pipe open after git is gone.
            Err(RecvTimeoutError::Timeout) if status.is_some() => break,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if polled.elapsed() >= LFS_POLL {
            polled = Instant::now();
            let current = partial_bytes(destination);
            if current > 0 && current != partial {
                report(lfs_progress(current, filter_percent));
            }
            partial = current;
        }
        if status.is_none() {
            status = tree.try_wait().map_err(|_| failure(FAILED))?;
        }
    }
    let status = loop {
        if let Some(status) = status {
            break status;
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(failure(FAILED));
        }
        thread::sleep(Duration::from_millis(20));
        status = tree.try_wait().map_err(|_| failure(FAILED))?;
    };
    if status.success() {
        return Ok(());
    }
    Err(Failure {
        detail: if tail.is_empty() {
            FAILED.into()
        } else {
            tail.join(" ")
        },
        auth,
        host_key,
    })
}

/// Clones, retrying once over the other protocol when the first one's login is refused.
/// Fails with the text to show.
pub(super) fn run(
    url: &str,
    fallback: Option<&Fallback>,
    destination: &Path,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(Progress),
) -> Result<(), String> {
    let Err(first) = clone_once(url, false, destination, cancel, report) else {
        return Ok(());
    };
    let Some(fallback) = fallback.filter(|fallback| {
        !cancel.load(Ordering::SeqCst) && (first.auth || (!fallback.ssh && first.host_key))
    }) else {
        return Err(first.detail);
    };
    let Err(second) = clone_once(&fallback.url, fallback.ssh, destination, cancel, report) else {
        return Ok(());
    };
    if !fallback.ssh {
        return Err(format!(
            "{} Cloning over HTTPS instead also failed: {}",
            first.detail, second.detail
        ));
    }
    let sentence = |text: &str| {
        if text.ends_with(['.', '!', '?']) {
            text.to_owned()
        } else {
            format!("{text}.")
        }
    };
    Err(format!(
        "{} Cloning over SSH instead also failed: {} Run `gh auth setup-git` on the server or add an SSH key to your GitHub account, then retry.",
        sentence(&first.detail),
        sentence(&second.detail)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(
        stage: &'static str,
        percent: Option<u64>,
        detail: Option<&str>,
    ) -> Option<Progress> {
        Some(Progress {
            stage,
            percent,
            detail: detail.map(str::to_owned),
        })
    }

    #[test]
    fn reads_progress_as_node_does() {
        assert_eq!(
            parse_progress("Receiving objects:  42% (42/100), 1.2 MiB | 3.4 MiB/s"),
            progress("receiving", Some(42), Some("1.2 MiB | 3.4 MiB/s"))
        );
        assert_eq!(
            parse_progress("Resolving deltas: 100% (7/7), done."),
            progress("resolving", Some(100), None)
        );
        assert_eq!(
            parse_progress("remote: Enumerating objects: 12, done."),
            progress("counting", None, None)
        );
        assert_eq!(parse_progress("fatal: repository not found"), None);
    }

    #[test]
    fn keeps_logins_out_of_what_clients_see() {
        assert_eq!(
            redact_url("https://me:secret@example.com/a/b.git"),
            "https://example.com/a/b.git"
        );
        assert_eq!(
            redact_url("git@github.com:a/b.git"),
            "git@github.com:a/b.git"
        );
        assert_eq!(
            redact_text("fatal: unable to access 'https://me:pw@host/a.git?token=x': nope"),
            "fatal: unable to access 'https://host/a.git': nope"
        );
    }

    #[test]
    fn falls_back_only_where_node_does() {
        let to_https = Fallback {
            ssh: false,
            url: "https://github.com/a/b.git".into(),
        };
        assert_eq!(
            fallback("auto", "git@github.com:a/b.git", None),
            Some(to_https)
        );
        assert_eq!(fallback("ssh", "git@github.com:a/b.git", None), None);
        assert_eq!(
            fallback("auto", "https://github.com/a/b.git", None),
            Some(Fallback {
                ssh: true,
                url: "git@github.com:a/b.git".into()
            })
        );
        for kept in [
            "https://me@github.com/a/b.git",
            "https://example.com/a/b.git",
            "C:/repos/b",
        ] {
            assert_eq!(fallback("auto", kept, None), None, "{kept}");
        }
    }
}
