use super::*;
use regex::Regex;
use std::{process::Command, sync::LazyLock};
use url::Url;

static UPLOAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/(?:user-attachments/assets/[\w-]+|([^/]+/[^/]+)/assets/[0-9]+/[\w-]+)$").unwrap()
});
static REPO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$").unwrap());
static IMG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<img\b[^>]*\ssrc\s*=\s*["']([^"']+)["']"#).unwrap());

fn https(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

fn credential_host(url: &Url) -> bool {
    https(url)
        && matches!(
            url.host_str(),
            Some(
                "github.com"
                    | "www.github.com"
                    | "raw.githubusercontent.com"
                    | "media.githubusercontent.com"
            )
        )
}

fn media_url(raw: &str) -> Option<Url> {
    if raw.len() > 2048 {
        return None;
    }
    let mut url = Url::parse(raw).ok()?;
    if !credential_host(&url) {
        return None;
    }
    url.set_fragment(None);
    match url.host_str()? {
        "github.com" | "www.github.com" => {
            url.set_host(Some("github.com")).ok()?;
            url.set_query(None);
            if !UPLOAD.is_match(url.path()) {
                let parts: Vec<_> = url.path().trim_start_matches('/').splitn(4, '/').collect();
                let [owner, repo, "blob" | "raw", tail] = parts.as_slice() else {
                    return None;
                };
                if owner.is_empty() || repo.is_empty() || tail.is_empty() || tail.ends_with('/') {
                    return None;
                }
                url = Url::parse(&format!(
                    "https://raw.githubusercontent.com/{owner}/{repo}/{tail}"
                ))
                .ok()?;
            }
        }
        _ => {}
    }
    Some(url)
}

pub(super) fn issue(a: &auth::Authority, sid: &str, r: &Value) -> AssetResult {
    let err = || json!({"_tag":"AssetGitHubMediaUrlValidationError"});
    let url = media_url(r["url"].as_str().ok_or_else(err)?).ok_or_else(err)?;
    let cwd = r["cwd"]
        .as_str()
        .filter(|s| local_path(s))
        .ok_or_else(err)?;
    let label = percent_decode_str(
        url.path_segments()
            .and_then(|mut p| p.next_back())
            .unwrap_or(""),
    )
    .decode_utf8_lossy()
    .chars()
    .filter(|c| !c.is_control() && !matches!(c, '/' | '\\'))
    .collect::<String>();
    let label = if matches!(label.as_str(), "" | "." | "..") {
        "github-media"
    } else {
        &label
    };
    let grant = json!({"github":url.as_str(),"cwd":cwd,"repository":r["repository"].as_str().filter(|r|r.len() <= 512)});
    let result = sign(a, sid, READ_SCOPE, grant, label);
    if result["relativeUrl"]
        .as_str()
        .is_none_or(|url| url.len() > 4096)
    {
        return Err(err());
    }
    Ok(result)
}

fn type_of(response: &ureq::Response) -> String {
    response
        .header("content-type")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn is_media(mime: &str) -> bool {
    mime.split_once('/').is_some_and(|(kind, subtype)| {
        matches!(kind, "image" | "audio" | "video")
            && !subtype.is_empty()
            && subtype
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_!#$&^.+-".contains(&b))
    })
}

fn follow(
    mut url: Url,
    token: Option<&str>,
    mut get: impl FnMut(&Url, Option<&str>) -> Option<ureq::Response>,
) -> Option<ureq::Response> {
    for hop in 0..=3 {
        let response = get(&url, token.filter(|_| credential_host(&url)))?;
        if !(300..400).contains(&response.status()) {
            return Some(response);
        }
        if hop == 3 {
            return None;
        }
        url = url.join(response.header("location")?).ok()?;
        if !https(&url) {
            return None;
        }
    }
    None
}

fn result(response: std::result::Result<ureq::Response, ureq::Error>) -> Option<ureq::Response> {
    match response {
        Ok(r) | Err(ureq::Error::Status(_, r)) => Some(r),
        Err(_) => None,
    }
}

fn repository(grant: &Value, url: &Url) -> Option<String> {
    if url.host_str() != Some("github.com") {
        return None;
    }
    let caps = UPLOAD.captures(url.path())?;
    let repo = if let Some(legacy) = caps.get(1) {
        legacy.as_str().to_owned()
    } else if let Some(explicit) = grant["repository"].as_str() {
        explicit.to_owned()
    } else {
        let cwd = Path::new(grant["cwd"].as_str()?);
        if !cwd.is_absolute() || !local_path(cwd.to_str()?) {
            return None;
        }
        let remote = Command::new("git")
            .args(["-C"])
            .arg(cwd)
            .args(["config", "--local", "--get", "remote.origin.url"])
            .output()
            .ok()?;
        let (host, repo) =
            source_control::normalize_repo(std::str::from_utf8(&remote.stdout).ok()?)?;
        if host.as_deref() != Some("github.com") {
            return None;
        }
        repo
    };
    REPO.is_match(&repo).then_some(repo)
}

fn signed_upload(agent: &ureq::Agent, token: &str, url: &Url, repo: &str) -> Option<Url> {
    let body = json!({"text":format!("![]({url})"),"mode":"gfm","context":repo});
    let response = agent
        .post("https://api.github.com/markdown")
        .set("user-agent", "t3-code")
        .set("authorization", &format!("Bearer {token}"))
        .set("accept", "text/html")
        .set("content-type", "application/json")
        .send_string(&body.to_string())
        .ok()?;
    if response.status() != 200 {
        return None;
    }
    let mut html = String::new();
    response
        .into_reader()
        .take(1024 * 1024 + 1)
        .read_to_string(&mut html)
        .ok()?;
    if html.len() > 1024 * 1024 {
        return None;
    }
    IMG.captures_iter(&html).find_map(|c| {
        let signed = Url::parse(&c[1].replace("&amp;", "&")).ok()?;
        (https(&signed)
            && signed.host_str() == Some("private-user-images.githubusercontent.com")
            && signed
                .query_pairs()
                .any(|(k, v)| k == "jwt" && !v.is_empty()))
        .then_some(signed)
    })
}

fn error(status: u16) -> Response {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header("x-content-type-options", "nosniff")
        .body(Body::empty())
        .unwrap()
}

pub(super) fn fetch(
    a: &auth::Authority,
    c: &Value,
    name: &str,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    if c["label"] != name
        || !c["sid"]
            .as_str()
            .is_some_and(|sid| a.has_scope(sid, READ_SCOPE))
    {
        return error(404);
    }
    let grant = &c["grant"];
    let Some(url) = grant["github"].as_str().and_then(media_url) else {
        return error(404);
    };
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .build();
    let started = auth::millis();
    let token = pull_requests::github_token(a.dir(), "github.com").ok();
    let get = |url: &Url, bearer: Option<&str>| {
        let mut req = agent
            .get(url.as_str())
            .set("user-agent", "t3-code")
            .set("accept-encoding", "identity");
        if let Some(b) = bearer {
            req = req.set("authorization", &format!("Bearer {b}"));
        }
        for key in ["range", "if-range"] {
            if let Some(v) = headers.get(key).and_then(|v| v.to_str().ok()) {
                req = req.set(key, v);
            }
        }
        result(req.call())
    };
    let Some(mut upstream) = follow(url.clone(), token.as_deref(), get) else {
        return error(502);
    };
    if url.host_str() == Some("raw.githubusercontent.com") && type_of(&upstream) == "text/plain" {
        let mut lfs = url.clone();
        lfs.set_host(Some("media.githubusercontent.com")).unwrap();
        lfs.set_path(&format!("/media{}", url.path()));
        if let Some(response) = follow(lfs, token.as_deref(), get)
            && matches!(response.status(), 200 | 206)
            && is_media(&type_of(&response))
        {
            upstream = response;
        }
    }
    if type_of(&upstream) == "text/html"
        && let Some(token) = token.as_deref()
        && let Some(repo) = repository(grant, &url)
        && let Some(signed) = signed_upload(&agent, token, &url, &repo)
        && let Some(response) = follow(signed, None, get)
        && matches!(response.status(), 200 | 206)
        && is_media(&type_of(&response))
    {
        upstream = response;
    }
    let now = auth::millis();
    let immutable = (url.host_str() == Some("github.com") && UPLOAD.is_match(url.path()))
        || (url.host_str() == Some("raw.githubusercontent.com")
            && url
                .path_segments()
                .and_then(|mut p| p.nth(2))
                .is_some_and(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())));
    let ttl = (c["exp"].as_i64().unwrap_or(now) - now).max(0) / 1000;
    let lifetime = cache_lifetime(&upstream, immutable, ttl, (now - started + 999) / 1000);
    let mut response = deliver(upstream, method, name);
    if lifetime > 0 && response.status().is_success() {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            format!("private, max-age={lifetime}").parse().unwrap(),
        );
    }
    response
}

fn cache_lifetime(response: &ureq::Response, immutable: bool, ttl: i64, elapsed: i64) -> i64 {
    let control = response
        .header("cache-control")
        .unwrap_or("")
        .to_ascii_lowercase();
    let directives = control.split(',').map(str::trim);
    if directives
        .clone()
        .any(|s| matches!(s, "no-store" | "no-cache"))
    {
        return 0;
    }
    if immutable {
        return ttl;
    }
    let age = response
        .header("age")
        .unwrap_or("0")
        .parse::<i64>()
        .ok()
        .filter(|n| *n >= 0);
    let limit = directives
        .filter_map(|s| s.strip_prefix("max-age=")?.parse::<i64>().ok())
        .next();
    match (limit, age) {
        (Some(limit), Some(age)) => limit
            .saturating_sub(age)
            .saturating_sub(elapsed)
            .clamp(0, ttl),
        _ => 0,
    }
}

fn deliver(response: ureq::Response, method: &Method, name: &str) -> Response {
    let status = response.status();
    if status >= 400 {
        return error(if status >= 500 { 502 } else { status });
    }
    let mut kind = type_of(&response);
    if !is_media(&kind) {
        let Some(inferred) = mime(Path::new(name)).filter(|m| is_media(m)) else {
            return error(415);
        };
        kind = inferred.to_string();
    }
    let mut builder = Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::CONTENT_TYPE, &kind)
        .header("x-content-type-options", "nosniff")
        .header(
            "content-security-policy",
            "default-src 'none'; style-src 'unsafe-inline'; sandbox",
        );
    for key in [
        "content-length",
        "content-range",
        "accept-ranges",
        "etag",
        "last-modified",
    ] {
        if let Some(v) = response.header(key) {
            builder = builder.header(key, v);
        }
    }
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let stream =
            futures_util::stream::try_unfold(response.into_reader(), |mut reader| async move {
                tokio::task::spawn_blocking(move || -> io::Result<_> {
                    let mut chunk = vec![0; 64 * 1024];
                    let count = reader.read(&mut chunk)?;
                    chunk.truncate(count);
                    Ok((count > 0).then_some((axum::body::Bytes::from(chunk), reader)))
                })
                .await
                .map_err(io::Error::other)?
            });
        Body::from_stream(stream)
    };
    builder.body(body).unwrap_or_else(|_| error(502))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn media_urls_and_redirects_limit_bearers_and_forward_only_media() {
        let raw =
            media_url("https://www.github.com/acme/project/blob/main/art/a.png?raw=1").unwrap();
        assert_eq!(
            raw.as_str(),
            "https://raw.githubusercontent.com/acme/project/main/art/a.png"
        );
        for invalid in [
            "https://github.com/acme/project/issues/1",
            "http://raw.githubusercontent.com/acme/a/x.png",
            "https://evil.example/a.png",
            "https://github.com:444/user-attachments/assets/test",
            "https://user@github.com/user-attachments/assets/test",
        ] {
            assert!(media_url(invalid).is_none());
        }
        let mut seen = Vec::new();
        let response=follow(raw.clone(),Some("fixture-token"),|url,token|{
            seen.push((url.host_str().unwrap().to_owned(),token.map(str::to_owned)));
            match seen.len() {
                1=>Some("HTTP/1.1 302 Found\r\nLocation: https://private-user-images.githubusercontent.com/item?jwt=fixture\r\n\r\n".parse().unwrap()),
                _=>Some("HTTP/1.1 206 Partial Content\r\nContent-Type: image/svg+xml\r\nContent-Range: bytes 0-2/8\r\nContent-Length: 3\r\nSet-Cookie: fake=value\r\n\r\nsvg".parse().unwrap())
            }
        }).unwrap();
        assert_eq!(seen[0].1.as_deref(), Some("fixture-token"));
        assert!(seen[1].1.is_none());
        let response = deliver(response, &Method::GET, "item.svg");
        assert_eq!(response.status(), 206);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 0-2/8");
        assert!(response.headers().get(header::SET_COOKIE).is_none());
        assert!(
            response.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("sandbox")
        );
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 8).await.unwrap(),
            "svg"
        );
        let html = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n"
            .parse()
            .unwrap();
        assert_eq!(deliver(html, &Method::GET, "upload").status(), 415);
        assert!(
            follow(raw, None, |_, _| Some(
                "HTTP/1.1 302 Found\r\nLocation: http://github.com/\r\n\r\n"
                    .parse()
                    .unwrap()
            ))
            .is_none()
        );
    }
}
