//! What the supported forges' URLs and remotes name, as the `packages/source-control-*`
//! definitions read them. Thread links are keyed by these spellings, so they must match Node's.
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::{Value, json};
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Forge {
    GitHub,
    CursorOrigin,
    GitLab,
    GitCafe,
    TanStack,
    Forgejo,
    Bitbucket,
    Azure,
}

const CURSOR_ORIGIN_HOST: &str = "origin.cursor.com";
const TANSTACK_HOST: &str = "source.tanstack.com";

/// A pull request as a URL names it. `authority` keeps the port for forges whose identity has it.
#[derive(Debug, PartialEq)]
pub(crate) struct Link {
    pub host: String,
    pub repository: String,
    pub number: u64,
    pub authority: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub host: String,
    pub repository: String,
    pub number: u64,
}

/// What a project's remote says about it.
pub(crate) struct Remote {
    pub url: String,
    pub host: String,
    pub forge: Option<Forge>,
    /// The repository's canonical path below the host.
    pub path: String,
}

/// A repository path in one lower-case spelling, escaped as `encodeURIComponent` does.
pub(crate) fn canonical_repository_path(repository: &str) -> String {
    const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');
    repository
        .split('/')
        .map(|segment| {
            let bytes = segment.as_bytes();
            if bytes.iter().enumerate().any(|(i, &byte)| {
                byte == b'%'
                    && !bytes
                        .get(i + 1..i + 3)
                        .is_some_and(|escape| escape.iter().all(u8::is_ascii_hexdigit))
            }) {
                return segment.to_lowercase();
            }
            match percent_decode_str(segment).decode_utf8() {
                Ok(path) => utf8_percent_encode(&path.to_lowercase(), ESCAPED)
                    .to_string()
                    .to_ascii_lowercase(),
                Err(_) => segment.to_lowercase(),
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The one key of a `host/path` that a forge spells several ways.
fn canonical_key(key: &str) -> String {
    let Some((host, path)) = key.split_once('/') else {
        return key.to_owned();
    };
    let path = canonical_repository_path(path);
    let segments: Vec<&str> = path.split('/').collect();
    if host == "altssh.gitlab.com" {
        return format!("gitlab.com/{path}");
    }
    if host == TANSTACK_HOST {
        let bare = path
            .strip_prefix('@')
            .or_else(|| path.strip_prefix("%40"))
            .unwrap_or(&path);
        return format!("{TANSTACK_HOST}/{bare}");
    }
    if matches!(host, "ssh.bitbucket.org" | "altssh.bitbucket.org") && segments.len() == 2 {
        return format!("bitbucket.org/{path}");
    }
    if let Some(azure) = azure_key(host, &segments) {
        return azure;
    }
    format!("{host}/{path}")
}

/// Every spelling of an Azure DevOps Services repository, on `dev.azure.com`.
fn azure_key(host: &str, path: &[&str]) -> Option<String> {
    let key = match (host, path) {
        ("ssh.dev.azure.com" | "vs-ssh.visualstudio.com", ["v3", org, project, repository]) => {
            format!("{org}/{project}/_git/{repository}")
        }
        ("dev.azure.com", _) => path.join("/"),
        _ => {
            let org = host
                .strip_suffix(".visualstudio.com")
                .filter(|org| !org.contains('.'))?;
            let rest = path.strip_prefix(&["defaultcollection"]).unwrap_or(path);
            match rest {
                ["_git", repository] => format!("{org}/_git/{repository}"),
                [project, "_git", repository] => format!("{org}/{project}/_git/{repository}"),
                _ => return None,
            }
        }
    };
    // Shorthand URLs omit a project named like its repository.
    let parts: Vec<&str> = key.split('/').collect();
    Some(match parts.as_slice() {
        [org, "_git", repository] | [org, "defaultcollection", "_git", repository] => {
            format!("dev.azure.com/{org}/{repository}/_git/{repository}")
        }
        _ => format!("dev.azure.com/{key}"),
    })
}

fn http_url(value: &str) -> Option<Url> {
    Url::parse(value)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

fn authority(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

/// `repository`, `number` from `<repository>/<marker...>/<number>[/...]`, taking the first marker.
fn route<'a>(
    segments: &[&'a str],
    marker: &[&str],
    repository: impl Fn(&[&str]) -> bool,
) -> Option<(Vec<&'a str>, u64)> {
    (1..segments.len()).find_map(|at| {
        let after = at + marker.len();
        if segments.get(at..after)? != marker {
            return None;
        }
        let number = segments.get(after)?;
        let head = &segments[..at];
        if !number.bytes().all(|byte| byte.is_ascii_digit())
            || head.iter().any(|segment| segment.is_empty())
            || !repository(head)
        {
            return None;
        }
        let number = number
            .parse::<u64>()
            .ok()
            .filter(|n| (1..(1 << 53)).contains(n))?;
        Some((head.to_vec(), number))
    })
}

fn is_bitbucket(host: &str) -> bool {
    host == "bitbucket.org"
        || host.ends_with(".bitbucket.org")
        || host.split('.').any(|label| label == "bitbucket")
}

fn parse_as(forge: Forge, url: &Url) -> Option<Link> {
    let host = url.host_str()?.to_ascii_lowercase();
    let segments: Vec<&str> = url.path().strip_prefix('/')?.split('/').collect();
    let two = |head: &[&str]| head.len() == 2;
    let (repository, number) = match forge {
        Forge::GitCafe if matches!(host.as_str(), "git.cafe" | "staging.git.cafe") => {
            route(&segments, &["pull"], two).or_else(|| route(&segments, &["pulls"], two))?
        }
        Forge::TanStack if host == TANSTACK_HOST => {
            let mut segments = segments.clone();
            if let Some(first) = segments.first_mut() {
                *first = first
                    .strip_prefix('@')
                    .or_else(|| first.strip_prefix("%40"))
                    .unwrap_or(first);
            }
            let found = route(&segments, &["pull"], |head| {
                two(head) && !head[0].contains(['@', '%'])
            })?;
            return Some(Link {
                host,
                repository: canonical_repository_path(&found.0.join("/")),
                number: found.1,
                authority: None,
            });
        }
        Forge::CursorOrigin if matches!(host.as_str(), "cursor.com" | "www.cursor.com") => {
            let rest = segments.strip_prefix(&["codebase"])?;
            let (repository, number) = route(rest, &["pull"], two)?;
            return Some(Link {
                host: CURSOR_ORIGIN_HOST.into(),
                repository: repository.join("/").to_lowercase(),
                number,
                authority: None,
            });
        }
        Forge::Azure => route(&segments, &["pullrequest"], |head| {
            head.len() >= 2 && head[head.len() - 2] == "_git"
        })?,
        Forge::GitLab => route(&segments, &["-", "merge_requests"], |head| head.len() >= 2)?,
        Forge::GitHub => route(&segments, &["pull"], two)?,
        Forge::Forgejo => route(&segments, &["pulls"], |head| head.len() >= 2)?,
        Forge::Bitbucket if is_bitbucket(&host) => route(&segments, &["pull-requests"], two)?,
        _ => return None,
    };
    let with_port = match forge {
        Forge::Forgejo => true,
        Forge::Azure => url.port().is_some(),
        _ => false,
    };
    Some(Link {
        repository: canonical_repository_path(&repository.join("/")),
        authority: with_port.then(|| authority(url)),
        host,
        number,
    })
}

pub(crate) fn parse_change_request_url(value: &str) -> Option<Link> {
    parse_change_request_url_with_forge(value).map(|(_, link)| link)
}

/// The forge whose route the URL has, with what it names.
pub(crate) fn parse_change_request_url_with_forge(value: &str) -> Option<(Forge, Link)> {
    let url = http_url(value)?;
    // GitHub and Forgejo accept the same routes on any hostname, so narrower forges claim first.
    [
        Forge::GitCafe,
        Forge::TanStack,
        Forge::CursorOrigin,
        Forge::Azure,
        Forge::GitLab,
        Forge::GitHub,
        Forge::Forgejo,
        Forge::Bitbucket,
    ]
    .into_iter()
    .find_map(|forge| parse_as(forge, &url).map(|link| (forge, link)))
}

/// `normalizeThreadPullRequestKey`: one spelling for links that name the same pull request.
pub(crate) fn normalize(host: &str, repository: &str, number: u64, url: Option<&str>) -> Key {
    let authority = url.and_then(parse_change_request_url).and_then(|parsed| {
        (parsed.repository == canonical_repository_path(repository.trim())
            && parsed.number == number)
            .then_some(parsed.authority)
            .flatten()
    });
    keyed(authority.as_deref().unwrap_or(host), repository, number)
}

fn keyed(host: &str, repository: &str, number: u64) -> Key {
    let key = canonical_key(&format!(
        "{}/{}",
        host.trim().to_lowercase(),
        repository.trim().to_lowercase()
    ));
    let (host, repository) = key.split_once('/').unwrap_or((&key, ""));
    Key {
        host: host.to_owned(),
        repository: repository.to_owned(),
        number,
    }
}

pub(crate) fn normalize_link(link: &Link) -> Key {
    keyed(
        link.authority.as_deref().unwrap_or(&link.host),
        &link.repository,
        link.number,
    )
}

/// GitCafe redirects its older `/pulls/<n>` route, so links keep the current one.
pub(crate) fn canonicalize_url(value: &str) -> String {
    let cafe = http_url(value).and_then(|url| parse_as(Forge::GitCafe, &url));
    match cafe {
        Some(link) => format!(
            "https://{}/{}/pull/{}",
            link.host, link.repository, link.number
        ),
        None => value.to_owned(),
    }
}

fn recognize(hostname: &str) -> Option<Forge> {
    let label = |name: &str| hostname.split('.').any(|part| part == name);
    Some(if matches!(hostname, "git.cafe" | "staging.git.cafe") {
        Forge::GitCafe
    } else if hostname == TANSTACK_HOST {
        Forge::TanStack
    } else if hostname == CURSOR_ORIGIN_HOST {
        Forge::CursorOrigin
    } else if hostname == "codeberg.org" || label("forgejo") || label("gitea") {
        Forge::Forgejo
    } else if hostname == "github.com" || hostname.ends_with(".ghe.com") || label("github") {
        Forge::GitHub
    } else if hostname == "gitlab.com" || label("gitlab") {
        Forge::GitLab
    } else if hostname == "dev.azure.com"
        || hostname.ends_with(".dev.azure.com")
        || hostname.ends_with(".visualstudio.com")
    {
        Forge::Azure
    } else if is_bitbucket(hostname) {
        Forge::Bitbucket
    } else {
        return None;
    })
}

/// A git remote URL, either `scheme://host/path` or the scp form `[user@]host:path`.
pub(crate) fn parse_remote(remote: &str) -> Option<Remote> {
    let remote = remote.trim();
    let (hostname, path) = if remote.contains("://") {
        let url = Url::parse(remote).ok()?;
        (url.host_str()?.to_ascii_lowercase(), url.path().to_owned())
    } else {
        let (authority, path) = remote.split_once(':')?;
        // A drive letter or a path with a slash before the colon is a local remote.
        if authority.len() < 2 || authority.contains(['/', '\\']) {
            return None;
        }
        let host = authority.rsplit('@').next()?;
        (host.to_ascii_lowercase(), path.to_owned())
    };
    let path = path.trim_matches('/');
    let path = path
        .strip_suffix(".git")
        .unwrap_or(path)
        .to_ascii_lowercase();
    let key = canonical_key(&format!("{hostname}/{path}"));
    let (host, path) = key.split_once('/').unwrap_or((&key, ""));
    let forge = recognize(&hostname);
    Some(Remote {
        url: remote.to_owned(),
        host: host.to_owned(),
        forge,
        path: path.to_owned(),
    })
}

impl Remote {
    /// The host the project's pull requests are keyed by. Forgejo's HTTP port is part of it.
    pub(crate) fn change_request_host(&self) -> String {
        if self.forge == Some(Forge::Forgejo)
            && let Some(url) = http_url(&self.url)
        {
            return authority(&url);
        }
        self.host.clone()
    }
}

/// The `sourceControlProvider` a status reports for a remote, as each definition's
/// `recognizeRemote` describes it. `None` when the remote names no host.
pub(crate) fn provider_info(remote: &str) -> Option<Value> {
    let remote = remote.trim();
    let parsed = if remote.contains("://") {
        Url::parse(remote).ok()?
    } else {
        // The scp form. A drive letter or a slash before the colon is a local remote.
        let (authority, _) = remote.split_once(':')?;
        if authority.len() < 2 || authority.contains(['/', '\\']) {
            return None;
        }
        Url::parse(&format!("ssh://{authority}")).ok()?
    };
    let hostname = parsed.host_str()?.to_ascii_lowercase();
    // An HTTP port is part of the web address; an SSH one is not.
    let host = match parsed.port() {
        Some(port) if parsed.scheme() != "ssh" => format!("{hostname}:{port}"),
        _ => hostname.clone(),
    };
    let https = format!("https://{host}");
    let public = |public: &str, name: &str| {
        if hostname == public {
            name.to_owned()
        } else {
            format!("{name} Self-Hosted")
        }
    };
    let (kind, name, base_url) = match recognize(&hostname) {
        Some(Forge::GitHub) => ("github", public("github.com", "GitHub"), https),
        Some(Forge::GitLab) if hostname == "altssh.gitlab.com" => {
            ("gitlab", "GitLab".into(), "https://gitlab.com".into())
        }
        Some(Forge::GitLab) => ("gitlab", public("gitlab.com", "GitLab"), https),
        Some(Forge::Bitbucket)
            if hostname == "bitbucket.org" || hostname.ends_with(".bitbucket.org") =>
        {
            (
                "bitbucket",
                "Bitbucket".into(),
                "https://bitbucket.org".into(),
            )
        }
        Some(Forge::Bitbucket) => ("bitbucket", "Bitbucket Self-Hosted".into(), https),
        Some(Forge::Azure) => ("azure-devops", "Azure DevOps".into(), https),
        Some(Forge::Forgejo) => {
            let origin = http_url(remote).map(|url| url.origin().ascii_serialization());
            ("forgejo", "Forgejo".into(), origin.unwrap_or(https))
        }
        Some(Forge::GitCafe) => ("gitcafe", "GitCafe".into(), format!("https://{hostname}")),
        Some(Forge::TanStack) => (
            "tanstack-source",
            "TanStack Source".into(),
            format!("https://{TANSTACK_HOST}"),
        ),
        Some(Forge::CursorOrigin) => (
            "cursor-origin",
            "Cursor Origin".into(),
            "https://cursor.com/codebase".into(),
        ),
        None => ("unknown", host.clone(), https),
    };
    Some(json!({"kind":kind,"name":name,"baseUrl":base_url}))
}

/// The forge a host runs when a URL has to be built for it, given the project's own forge.
pub(crate) fn forge_for_host(host: &str, project: Option<Forge>) -> Option<Forge> {
    match host {
        "github.com" => Some(Forge::GitHub),
        CURSOR_ORIGIN_HOST => Some(Forge::CursorOrigin),
        "gitlab.com" => Some(Forge::GitLab),
        "git.cafe" => Some(Forge::GitCafe),
        TANSTACK_HOST => Some(Forge::TanStack),
        "codeberg.org" => Some(Forge::Forgejo),
        "bitbucket.org" => Some(Forge::Bitbucket),
        "staging.git.cafe" => Some(Forge::GitCafe),
        _ => project,
    }
}

/// The web origin for `host`: an HTTP remote on it names the port, an SSH remote does not.
fn web_origin(host: &str, remote: Option<&str>) -> String {
    if let Some(url) = remote.and_then(http_url) {
        let named = url
            .host_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(host));
        if named || authority(&url).eq_ignore_ascii_case(host) {
            return url.origin().ascii_serialization();
        }
    }
    format!("https://{host}")
}

/// `None` when the repository is not in the forge's shape.
pub(crate) fn change_request_url(
    forge: Forge,
    host: &str,
    repository: &str,
    number: u64,
    remote: Option<&str>,
) -> Option<String> {
    let url = match forge {
        Forge::GitHub => {
            let name = |part: &str| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            };
            if repository.split('/').count() != 2 || !repository.split('/').all(name) {
                return None;
            }
            format!("{}/{repository}/pull/{number}", web_origin(host, remote))
        }
        Forge::GitLab => {
            let host = if host == "altssh.gitlab.com" {
                "gitlab.com"
            } else {
                host
            };
            format!(
                "{}/{repository}/-/merge_requests/{number}",
                web_origin(host, remote)
            )
        }
        Forge::Forgejo => format!("{}/{repository}/pulls/{number}", web_origin(host, remote)),
        Forge::Bitbucket => format!("https://{host}/{repository}/pull-requests/{number}"),
        Forge::GitCafe => format!("https://{host}/{repository}/pulls/{number}"),
        Forge::TanStack => format!("https://{TANSTACK_HOST}/@{repository}/pull/{number}"),
        Forge::CursorOrigin => format!("https://cursor.com/codebase/{repository}/pull/{number}"),
        Forge::Azure => {
            let key = canonical_key(&format!("{host}/{repository}").to_lowercase());
            let (host, path) = key.split_once('/')?;
            format!("{}/{path}/pullrequest/{number}", web_origin(host, remote))
        }
    };
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_the_provider_of_a_remote() {
        for (remote, kind, name, base_url) in [
            (
                "git@github.com:a/b.git",
                "github",
                "GitHub",
                "https://github.com",
            ),
            (
                "ssh://git@altssh.gitlab.com:443/a/b",
                "gitlab",
                "GitLab",
                "https://gitlab.com",
            ),
            (
                "https://gitlab.acme.test:8443/a/b",
                "gitlab",
                "GitLab Self-Hosted",
                "https://gitlab.acme.test:8443",
            ),
            (
                "http://forgejo.test:3000/a/b",
                "forgejo",
                "Forgejo",
                "http://forgejo.test:3000",
            ),
            (
                "https://example.test/a/b",
                "unknown",
                "example.test",
                "https://example.test",
            ),
        ] {
            assert_eq!(
                provider_info(remote),
                Some(json!({"kind":kind,"name":name,"baseUrl":base_url})),
                "{remote}"
            );
        }
        for local in [
            "C:/repos/app.git",
            "../app.git",
            "/srv/app.git",
            "file:///srv/app.git",
        ] {
            assert_eq!(provider_info(local), None, "{local}");
        }
    }

    #[test]
    fn reads_each_forge_url() {
        for (url, host, repository, number) in [
            (
                "https://github.com/Acme/App/pull/7/files",
                "github.com",
                "acme/app",
                7,
            ),
            (
                "https://gitlab.com/g/sub/p/-/merge_requests/3",
                "gitlab.com",
                "g/sub/p",
                3,
            ),
            (
                "https://bitbucket.org/w/r/pull-requests/4",
                "bitbucket.org",
                "w/r",
                4,
            ),
            (
                "https://dev.azure.com/o/p/_git/r/pullrequest/5",
                "dev.azure.com",
                "o/p/_git/r",
                5,
            ),
            (
                "https://o.visualstudio.com/p/_git/r/pullrequest/5",
                "dev.azure.com",
                "o/p/_git/r",
                5,
            ),
            ("https://git.cafe/a/b/pulls/2", "git.cafe", "a/b", 2),
            (
                "https://cursor.com/codebase/A/B/pull/9",
                "origin.cursor.com",
                "a/b",
                9,
            ),
            (
                "https://source.tanstack.com/@TanStack/router/pull/1",
                "source.tanstack.com",
                "tanstack/router",
                1,
            ),
            (
                "http://forge.local:3000/a/b/pulls/8",
                "forge.local:3000",
                "a/b",
                8,
            ),
        ] {
            let link = parse_change_request_url(url).unwrap_or_else(|| panic!("{url}"));
            let key = normalize_link(&link);
            assert_eq!(
                (key.host.as_str(), key.repository.as_str(), key.number),
                (host, repository, number),
                "{url}"
            );
        }
        for url in [
            "https://github.com/acme/app",
            "ssh://github.com/a/b/pull/1",
            "https://github.com/a/b/pull/0",
            "nope",
        ] {
            assert!(parse_change_request_url(url).is_none(), "{url}");
        }
    }

    #[test]
    fn reads_remotes() {
        for (remote, host, forge) in [
            (
                "git@github.com:Acme/App.git",
                "github.com",
                Some(Forge::GitHub),
            ),
            (
                "https://gitlab.example.com/g/p",
                "gitlab.example.com",
                Some(Forge::GitLab),
            ),
            (
                "ssh://git@ssh.dev.azure.com/v3/o/p/r",
                "dev.azure.com",
                Some(Forge::Azure),
            ),
            ("https://example.com/a/b", "example.com", None),
        ] {
            let parsed = parse_remote(remote).unwrap_or_else(|| panic!("{remote}"));
            assert_eq!(
                (parsed.host.as_str(), parsed.forge),
                (host, forge),
                "{remote}"
            );
        }
        assert!(parse_remote("C:/repos/app").is_none());
    }
}
