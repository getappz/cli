use crate::{policy_cli, serve, serve::auth::McpPrincipal};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, SystemTime},
};
use tempfile::NamedTempFile;
use url::Url;
pub(crate) mod oauth;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const REDIRECT: &str = "http://127.0.0.1/t3code-peer-link";
const OFF: &str = r#"Linked environments is off on this machine. Turn it on in Settings → Labs, or without a desktop, set "linkedEnvironmentsEnabled": true in userdata/settings.json in the T3 home (~/.t3 by default). Both linked machines need it on."#;
const OFF_THERE: &str = r#"Linked environments is off on that machine. Turn it on in its Settings → Labs, or without a desktop, set "linkedEnvironmentsEnabled": true in userdata/settings.json in its T3 home (~/.t3 by default). Both linked machines need it on."#;
pub(crate) fn allowed_tool(p: &McpPrincipal, tool: &str, args: &Value) -> bool {
    if !p.peer_link {
        return true;
    }
    p.scopes.iter().any(|s| s == "orchestration:read")
        && (matches!(
            tool,
            "t3_project_list"
                | "t3_thread_list"
                | "t3_thread_read"
                | "t3_thread_wait"
                | "list_scheduled_tasks"
                | "t3_attachment_prepare_upload"
                | "t3_attachment_discard"
        ) || (p.scopes.iter().any(|s| s == "orchestration:operate")
            && matches!(tool, "t3_thread_launch" | "t3_thread_send"))
            || (p.schedule_write
            && matches!(tool, "schedule_task" | "delete_scheduled_task" | "run_scheduled_task_now")))
        && args.get("environmentId").is_none()
        && args.get("environment").is_none()
}
pub(super) fn enabled(dir: &Path) -> bool {
    let Ok(policy) = policy_cli::installed_policy() else {
        return false;
    };
    let setting=policy.as_ref().and_then(|(_,p)|p.pointer("/settings/linkedEnvironmentsEnabled"));
    let managed=setting.and_then(|v|v["value"].as_bool());
    if setting.is_some_and(|v|v["locked"]==true){return managed.unwrap_or(false)}
    fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|s| crate::theme_cli::parse_settings(&s))
        .and_then(|v|v["linkedEnvironmentsEnabled"].as_bool()).or(managed).unwrap_or(false)
}
/// Why linking is off, when it is a managed policy that keeps it so.
fn policy_denial(dir: &Path) -> Result<Option<String>> {
    let Some((_, policy)) = policy_cli::installed_policy()? else {
        return Ok(None);
    };
    let locked = policy
        .pointer("/settings/linkedEnvironmentsEnabled/locked")
        .is_some_and(|v| v == true);
    Ok((locked && !enabled(dir)).then(|| {
        let organization = policy["organization"].as_str().unwrap_or_default();
        format!("{organization}'s policy does not allow linked environments.")
    }))
}
fn random(n: usize) -> Result<String> {
    let mut bytes = vec![0; n];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(B64.encode(bytes))
}
fn current_ms() -> i64 {
    DateTime::<Utc>::from(SystemTime::now()).timestamp_millis()
}
fn iso(ms: i64) -> Result<String> {
    Ok(DateTime::from_timestamp_millis(ms)
        .ok_or("Invalid peer expiry.")?
        .to_rfc3339_opts(SecondsFormat::Millis, true))
}
fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("Missing peer {k}.").into())
}
fn origin(s: &str) -> Result<String> {
    let u = Url::parse(s).map_err(|_| "That address is not an http or https address.")?;
    let h = u
        .host_str()
        .ok_or("Missing peer host.")?
        .trim_matches(['[', ']']);
    let local = h == "localhost"
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let tail = h.ends_with(".ts.net")
        || h.parse::<std::net::Ipv6Addr>()
            .is_ok_and(|v| v.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0]);
    if u.scheme() != "https" && !(u.scheme() == "http" && (local || tail)) {
        return Err("Peer credentials require HTTPS, loopback or a Tailscale address.".into());
    }
    Ok(u.origin().ascii_serialization())
}
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(6))
        .build()
}
fn response(response: std::result::Result<ureq::Response, ureq::Error>) -> Result<Value> {
    let r = response.map_err(|e| match e {
        ureq::Error::Status(code, _) => format!("The peer refused the request (HTTP {code})."),
        _ => "The peer stopped answering.".to_owned(),
    })?;
    if !(200..300).contains(&r.status()) {
        return Err("Peer redirects are refused.".into());
    }
    Ok(serde_json::from_reader(r.into_reader().take(1024 * 1024))?)
}
fn probe(addr: &str) -> Result<Value> {
    let addr = origin(addr)?;
    let v = response(
        agent()
            .get(&format!("{addr}/.well-known/t3/environment"))
            .call(),
    )?;
    field(&v, "environmentId")?;
    field(&v, "label")?;
    Ok(v)
}
fn post(addr: &str, endpoint: &str, value: &Value) -> Result<Value> {
    response(
        agent()
            .post(&format!("{addr}{endpoint}"))
            .set("Content-Type", "application/json")
            .send_bytes(&serde_json::to_vec(value)?),
    )
}

/// Only stored, unexpired links can receive a schedule request. Confirm the peer's
/// identity before the credential leaves this server.
pub(crate) fn remote_schedule(
    dir: &Path, id: &str, tool: &str, args: &Value, mode: &str, plan: bool,
) -> std::result::Result<Value, String> {
    let list = || -> Result<Value> {
        if !enabled(dir) {
            return Err(OFF.into());
        }
        let db = Connection::open_with_flags(
            dir.join("statev2.sqlite"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let (secret, urls, access): (String, String, String) = db.query_row(
            "SELECT secret_name,urls_json,access FROM peer_environment_links
             WHERE environment_id=?1 AND fenced=1 AND expires_at>?2",
            params![id, iso(current_ms())?], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?.ok_or("No active link to that environment.")?;
        if tool != "list_scheduled_tasks" && access != "full-access" {
            return Err("Changing scheduled tasks in a linked environment requires a full-access link.".into());
        }
        let urls: Vec<String> = serde_json::from_str(&urls)?;
        let primary = urls.first().ok_or("The link has no address.").and_then(|url| {
            origin(url).map_err(|_| "The link has no valid address.")
        })?;
        let target = urls.iter().filter_map(|url| origin(url).ok())
            .filter(|url| !primary.starts_with("https://") || url.starts_with("https://"))
            .find(|url| probe(url).is_ok_and(|v| {
                v["environmentId"] == id && v["capabilities"]["linkFence"] == true
                    && v["capabilities"]["mcpModeLimitHeader"] == true
            }))
            .ok_or("The linked environment could not be reached.")?;
        let token = fs::read_to_string(secret_file(dir, &secret)?)?;
        let transport = agent();
        let version = "2025-06-18";
        let mode = if mode == "read-only" { "approval-required" } else { mode };
        let limit = format!("{mode}/{}", if plan { "plan" } else { "default" });
        let send = |message: Value, session: Option<&str>| {
            let mut request = transport.post(&format!("{target}/mcp"))
                .set("Authorization", &format!("Bearer {}", token.trim()))
                .set("Content-Type", "application/json")
                .set("Accept", "application/json, text/event-stream")
                .set("t3-mode-limit", &limit);
            if let Some(session) = session {
                request = request.set("mcp-session-id", session).set("mcp-protocol-version", version);
            }
            request.send_bytes(message.to_string().as_bytes()).map_err(|error| match error {
                ureq::Error::Status(status, _) => format!("The peer refused the MCP request (HTTP {status})."),
                _ => "The peer stopped answering.".into(),
            })
        };
        let initialized = send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":version,"capabilities":{},"clientInfo":{"name":"T3 Code","version":env!("CARGO_PKG_VERSION")}
        }}), None)?;
        if initialized.status() != 200 {
            return Err("The peer did not initialize MCP.".into());
        }
        let session = initialized.header("mcp-session-id").map(str::to_owned);
        let notified = send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}), session.as_deref())?;
        if notified.status() != 202 {
            return Err("The peer did not accept the MCP session.".into());
        }
        let response = send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":tool,"arguments":args
        }}), session.as_deref())?;
        if response.status() != 200 {
            return Err("The peer did not answer the schedule request.".into());
        }
        let event_stream = response.content_type() == "text/event-stream";
        let mut bytes = String::new();
        response.into_reader().take(1024 * 1024).read_to_string(&mut bytes)?;
        let reply: Value = if event_stream {
            bytes.lines().filter_map(|line| line.strip_prefix("data: "))
                .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                .find(|message| message["id"] == 2).ok_or("The peer returned no tool result.")?
        } else {
            serde_json::from_str(&bytes)?
        };
        let result = &reply["result"];
        if reply["id"] != 2 {
            return Err("The peer returned an invalid schedule reply.".into());
        }
        if result["isError"] == true {
            return Err(result["content"][0]["text"].as_str()
                .unwrap_or("The linked environment refused the schedule request.").to_owned().into());
        }
        let data = &result["structuredContent"];
        let valid = match tool {
            "list_scheduled_tasks" => data["tasks"].is_array(),
            "run_scheduled_task_now" => data["taskId"] == args["taskId"] && data["taskId"].is_string(),
            _ => data["scheduledTaskId"].is_string(),
        };
        if !valid {
            return Err("The peer returned an invalid schedule result.".into());
        }
        Ok(data.clone())
    };
    list().map_err(|error| error.to_string())
}

pub(crate) fn access(s: &str) -> Option<Vec<&'static str>> {
    let mut scopes = vec!["orchestration:read"];
    match s {
        "read-only" => {}
        "approval-required" | "auto-accept-edits" | "auto" => scopes.push("orchestration:operate"),
        "full-access" => scopes.extend([
            "orchestration:operate",
            "settings:write",
            "source-control:write",
        ]),
        _ => return None,
    }
    Some(scopes)
}
/// Not a control character, nor an invisible one that hides or reorders text.
fn printable(c: char) -> bool {
    !c.is_control()
        && !matches!(
            c,
            '\u{61c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}'
                | '\u{feff}'
        )
}
fn register(addr: &str, name: &str) -> Result<Value> {
    let request = json!({"client_name":format!("Appz Studio · {name}"),"redirect_uris":[REDIRECT],"software_id":"t3code-peer-link"});
    let reply = agent()
        .post(&format!("{addr}/oauth/mcp/register"))
        .set("Content-Type", "application/json")
        .send_bytes(&serde_json::to_vec(&request)?);
    match reply {
        // Only the peer's own refusal says why.
        Err(ureq::Error::Status(code, refusal)) => {
            let why = serde_json::from_reader::<_, Value>(refusal.into_reader().take(4096))
                .ok()
                .and_then(|v| v["error_description"].as_str().map(str::to_owned));
            Err(match why {
                // The peer's text goes to a terminal.
                Some(why) => format!(
                    "The peer refused to register this environment: {}",
                    why.chars().filter(|c| printable(*c)).collect::<String>()
                ),
                None => format!("The peer refused the request (HTTP {code})."),
            }
            .into())
        }
        reply => response(reply),
    }
}
fn login(addr: &str, name: &str, approval: &str, level: &str) -> Result<(String, i64)> {
    let reg = register(addr, name)?;
    let cid = field(&reg, "client_id")?;
    let verifier = random(32)?;
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
    let state = random(16)?;
    let resource = format!("{addr}/mcp");
    let decision = post(
        addr,
        "/oauth/mcp/decision",
        &json!({"authorization":{"response_type":"code","client_id":cid,"redirect_uri":REDIRECT,"code_challenge":challenge,"code_challenge_method":"S256","state":state,"resource":resource},"decision":{"_tag":"pairing-code","access":level,"code":approval}}),
    )?;
    let redirect = Url::parse(field(&decision, "redirectTo")?)?;
    let mut target = redirect.clone();
    target.set_query(None);
    if target.as_str() != REDIRECT {
        return Err("The peer's callback address did not match.".into());
    }
    let query = |k: &str| {
        let mut values = redirect
            .query_pairs()
            .filter(|(key, _)| key == k)
            .map(|(_, v)| v.into_owned());
        let first = values.next()?;
        values.next().is_none().then_some(first)
    };
    if query("state").as_deref() != Some(&state) {
        return Err("The peer's sign-in state did not match.".into());
    }
    let code = query("code").ok_or("The peer did not approve the pairing code.")?;
    let token = response(
        agent()
            .post(&format!("{addr}/oauth/mcp/token"))
            .send_form(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT),
                ("client_id", cid),
                ("code_verifier", &verifier),
                ("resource", &resource),
            ]),
    )?;
    if token["token_type"] != "Bearer" {
        return Err("Unsupported peer token.".into());
    }
    Ok((
        field(&token, "access_token")?.to_string(),
        token["expires_in"]
            .as_i64()
            .filter(|v| *v > 0)
            .and_then(|n| n.checked_mul(1000))
            .and_then(|ttl| current_ms().checked_add(ttl))
            .ok_or("Invalid peer token expiry.")?,
    ))
}
fn secret_file(dir: &Path, name: &str) -> Result<PathBuf> {
    if name
        .strip_prefix("peer-link-")
        .is_none_or(|s| s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("Invalid peer credential filename.".into());
    }
    Ok(dir.join("secrets").join(format!("{name}.bin")))
}

pub(crate) struct ProjectPeer {
    origin: String,
    token: String,
}

pub(crate) fn project_environments(db: &Connection) -> rusqlite::Result<Vec<Value>> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut stmt = db.prepare(
        "SELECT environment_id,label,access FROM peer_environment_links
         WHERE fenced=1 AND expires_at>?1 ORDER BY label,environment_id",
    )?;
    let rows = stmt.query_map([now], |row| {
        Ok((row.get::<_, String>(0)?,row.get::<_, String>(1)?,row.get::<_, String>(2)?))
    })?;
    let mut environments = Vec::new();
    for row in rows {
        let (id, label, level) = row?;
        if access(&level).is_some_and(|scopes| scopes.contains(&"orchestration:operate")) {
            environments.push(json!({"environmentId":id,"label":label}));
        }
    }
    Ok(environments)
}

impl ProjectPeer {
    pub(crate) fn resolve(dir: &Path, id: &str) -> std::result::Result<Self, axum::http::StatusCode> {
        use axum::http::StatusCode as Status;
        if !enabled(dir) {
            return Err(Status::FORBIDDEN);
        }
        let db = Connection::open_with_flags(dir.join("statev2.sqlite"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        let now = iso(current_ms()).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        let (secret, urls, level): (String, String, String) = db.query_row(
            "SELECT secret_name,urls_json,access FROM peer_environment_links
             WHERE environment_id=?1 AND fenced=1 AND expires_at>?2",
            params![id, now], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional().map_err(|_| Status::INTERNAL_SERVER_ERROR)?.ok_or(Status::NOT_FOUND)?;
        if !access(&level).is_some_and(|scopes| scopes.contains(&"orchestration:operate")) {
            return Err(Status::FORBIDDEN);
        }
        let token = secret_file(dir, &secret)
            .and_then(|path| Ok(fs::read_to_string(path)?))
            .map_err(|_| Status::FORBIDDEN)?;
        let urls: Vec<String> = serde_json::from_str(&urls).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        let primary = urls.first().and_then(|url| origin(url).ok()).ok_or(Status::BAD_GATEWAY)?;
        let origin = urls.iter().filter_map(|url| origin(url).ok())
            .filter(|url| !primary.starts_with("https://") || url.starts_with("https://"))
            .find(|url| probe(url).is_ok_and(|v| {
                v["environmentId"] == id && v["capabilities"]["linkedProjectDispatch"] == true
            }))
            .ok_or(Status::BAD_GATEWAY)?;
        Ok(Self { origin, token })
    }

    pub(crate) fn project_request(&self, body: &impl serde::Serialize) -> std::result::Result<Value, axum::http::StatusCode> {
        use axum::http::StatusCode as Status;
        let path = crate::project_coordination::linked::PATH;
        let body = serde_json::to_vec(body).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        let reply = agent().post(&format!("{}{path}", self.origin))
            .timeout(Duration::from_secs(45))
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("Content-Type", "application/json")
            .send_bytes(&body);
        match reply {
            Ok(reply) if reply.status() == 200 => {
                serde_json::from_reader(reply.into_reader().take(64 * 1024)).map_err(|_| Status::BAD_GATEWAY)
            }
            Err(ureq::Error::Status(401 | 403, _)) => Err(Status::FORBIDDEN),
            Err(ureq::Error::Status(code @ (400 | 404 | 409 | 422 | 503), _)) => {
                Err(Status::from_u16(code).unwrap_or(Status::BAD_GATEWAY))
            }
            _ => Err(Status::BAD_GATEWAY),
        }
    }
}
fn label() -> String {
    ["T3CODE_ENVIRONMENT_LABEL", "COMPUTERNAME", "HOSTNAME"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Appz Studio".into())
}
fn link(
    db: &mut Connection,
    dir: &Path,
    addresses: &[String],
    approval: &str,
    level: &str,
    keep: bool,
) -> Result<(String, String, bool, String)> {
    if !enabled(dir) {
        return Err(OFF.into());
    }
    let mut urls = Vec::new();
    for raw in addresses {
        let a = origin(raw)?;
        if !urls.contains(&a) {
            urls.push(a)
        }
    }
    let primary = urls.first().ok_or("Missing peer address.")?;
    let peer = probe(primary)?;
    let id = field(&peer, "environmentId")?;
    let name = field(&peer, "label")?;
    if id == crate::environment_id::load(&dir.join("environment-id"))? {
        return Err("That address is this environment.".into());
    }
    let now = iso(current_ms())?;
    let current:Option<(String,String)>=db.query_row("SELECT urls_json,label FROM peer_environment_links WHERE environment_id=? AND fenced=1 AND expires_at>?",params![id,now],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    if let Some((raw, old)) = current {
        if keep {
            return Ok((id.into(), old, true, String::new()));
        }
        let urls: Vec<String> = serde_json::from_str(&raw)?;
        if !urls.contains(primary) {
            return Err(
                "Environment already linked at another address. Forget that link first.".into(),
            );
        }
    }
    if peer["capabilities"]["linkFence"] != true
        || peer["capabilities"]["mcpModeLimitHeader"] != true
    {
        return Err(format!(
            "{name} cannot keep a linked agent's limits. Update it, then link again."
        )
        .into());
    }
    // A code issued here, even a used or expired one, must not reach the peer.
    let pasted = approval.trim().replace([' ', '-'], "").to_ascii_uppercase();
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM auth_pairing_links WHERE credential=?1)",
        [pasted],
        |r| r.get(0),
    )? {
        return Err(format!(
            "That pairing code was created on this environment, not on the {name} at {primary}. Create the link there and paste its code here."
        )
        .into());
    }
    let (token, exp) = login(primary, &label(), approval, level)?;
    let exp = iso(exp)?;
    let secret = format!("peer-link-{}", uuid::Uuid::new_v4().simple());
    let path = secret_file(dir, &secret)?;
    fs::create_dir_all(path.parent().unwrap())?;
    let mut f = NamedTempFile::new_in(path.parent().unwrap())?;
    f.write_all(token.as_bytes())?;
    f.as_file().sync_all()?;
    f.persist_noclobber(&path)?;
    let save = || -> Result<Option<String>> {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let old = tx
            .query_row(
                "SELECT secret_name FROM peer_environment_links WHERE environment_id=?",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        tx.execute("INSERT INTO peer_environment_links(environment_id,secret_name,label,urls_json,access,linked_at,expires_at,last_reached_at,last_error,fenced) VALUES(?1,?2,?3,?4,?5,?6,?7,?6,NULL,1) ON CONFLICT(environment_id) DO UPDATE SET secret_name=excluded.secret_name,label=excluded.label,urls_json=excluded.urls_json,access=excluded.access,linked_at=excluded.linked_at,expires_at=excluded.expires_at,last_reached_at=excluded.last_reached_at,last_error=NULL,fenced=1",params![id,secret,name,serde_json::to_string(&urls)?,level,now,exp])?;
        tx.commit()?;
        Ok(old)
    };
    let mut save = save;
    match save() {
        Ok(Some(old)) => {
            if let Ok(old) = secret_file(dir, &old) {
                let _ = fs::remove_file(old);
            }
        }
        Ok(None) => (),
        Err(e) => {
            let _ = fs::remove_file(path);
            return Err(e);
        }
    }
    Ok((id.into(), name.into(), false, exp))
}
fn list(db: &Connection, dir: &Path, json_mode: bool) -> Result<String> {
    let denial = policy_denial(dir)?;
    let mut output = Vec::new();
    let mut lines = Vec::new();
    let mut stmt=db.prepare("SELECT environment_id,label,urls_json,access,linked_at,CASE fenced WHEN 1 THEN expires_at ELSE linked_at END,last_reached_at,last_error,secret_name FROM peer_environment_links ORDER BY label,environment_id")?;
    let now = iso(current_ms())?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let id: String = r.get(0)?;
        let mut name: String = r.get(1)?;
        let urls: Vec<String> = serde_json::from_str(&r.get::<_, String>(2)?)?;
        let level: String = r.get(3)?;
        let exp: String = r.get(5)?;
        let mut err: Option<String> = r.get(7)?;
        let secret: String = r.get(8)?;
        let mut status = "expired";
        if let Some(denial) = &denial {
            // Policy forbids even the reachability check.
            if exp > now {
                status = "unreachable";
            }
            err = Some(denial.clone());
        } else if exp > now && secret_file(dir, &secret).is_ok_and(|p| p.is_file()) {
            // Without its token a link can make no call, so it counts as expired.
            status = "unreachable";
            for url in &urls {
                if let Ok(peer) = probe(url) {
                    if peer["environmentId"] == id {
                        status = "reachable";
                        let new = field(&peer, "label")?;
                        if new != name {
                            db.execute(
                                "UPDATE peer_environment_links SET label=? WHERE environment_id=?",
                                params![new, id],
                            )?;
                            name = new.into()
                        }
                        break;
                    }
                }
            }
        }
        lines.push(format!(
            "{name} ({id})\n  {status}, access {level}, expires {exp}\n  {}{}",
            urls.join(", "),
            err.as_deref()
                .map(|s| format!("\n  last error: {s}"))
                .unwrap_or_default()
        ));
        output.push(json!({"environmentId":id,"label":name,"urls":urls,"access":level,"linkedAt":r.get::<_,String>(4)?,"expiresAt":exp,"lastReachedAt":r.get::<_,Option<String>>(6)?,"lastError":err,"status":status}));
    }
    Ok(if json_mode {
        serde_json::to_string(&output)?
    } else if lines.is_empty() {
        "No linked environments.".into()
    } else {
        lines.join("\n\n")
    })
}
fn unlink(db: &mut Connection, dir: &Path, id: &str) -> Result<String> {
    let row:Option<(String,String)>=db.query_row("DELETE FROM peer_environment_links WHERE environment_id=? RETURNING secret_name,urls_json",[id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((name, raw)) = row else {
        return Ok(format!("No linked environment {id}."));
    };
    let path = secret_file(dir, &name)?;
    let token = fs::read_to_string(&path).ok();
    if path.try_exists()? {
        fs::remove_file(path)?
    }
    if let Some(token) = token {
        for url in serde_json::from_str::<Vec<String>>(&raw)? {
            let Ok(a) = origin(&url) else { continue };
            if !probe(&a).is_ok_and(|v| v["environmentId"] == id) {
                continue;
            }
            let response = agent()
                .post(&format!("{a}/oauth/mcp/revoke"))
                .send_form(&[("token", token.as_str())]);
            if response.is_ok_and(|r| r.status() == 200) {
                return Ok(format!("Forgot {id} and ended its session there."));
            }
        }
    }
    Ok(format!(
        "Forgot {id}. It did not answer, so revoke it in that environment's Sharing & access to end its session there."
    ))
}
pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "environment" {
        return None;
    }
    let run = || -> Result<String> {
        let raw: Vec<_> = args[1..]
            .iter()
            .map(|s| s.to_str().ok_or("Invalid argument encoding."))
            .collect::<std::result::Result<_, _>>()?;
        let Some((cmd, rest)) = raw.split_first() else {
            return Err("Expected environment command.".into());
        };
        let mut args = rest.iter().copied();
        let (mut base, mut dev, mut from, mut approval, mut positional) =
            (None, false, None, None, None);
        let mut alt = Vec::new();
        let mut level = "approval-required";
        let mut json_mode = false;
        while let Some(arg) = args.next() {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(a, b)| (a, Some(b)));
            let mut val = || inline.or_else(|| args.next()).ok_or("Missing flag value.");
            match flag {
                "--base-dir" => base = Some(val()?),
                "--dev-url" => {
                    Url::parse(val()?)?;
                    dev = true
                }
                "--json" if *cmd == "list" => json_mode = true,
                "--from" if *cmd == "link" => from = Some(val()?),
                "--url" if *cmd == "link" => alt.push(val()?.to_owned()),
                "--pairing-code" if *cmd == "link" => approval = Some(val()?),
                "--access" if *cmd == "link" => {
                    level = val()?;
                    access(level).ok_or("Unknown link access.")?;
                }
                _ if !arg.starts_with('-') && positional.is_none() => positional = Some(arg),
                _ => return Err("Invalid environment command argument.".into()),
            }
        }
        let mut dir = policy_cli::state_directory(base);
        if dev {
            dir.set_file_name("dev");
        }
        let _owner = serve::ownership(&dir);
        if _owner.is_ok() {
            serve::bootstrap(&dir)?;
        }
        let mut db = Connection::open_with_flags(
            dir.join("statev2.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        match *cmd {
            "list" if positional.is_none() => list(&db, &dir, json_mode),
            "unlink" => unlink(
                &mut db,
                &dir,
                positional.ok_or("Expected an environment id.")?,
            ),
            "link" if from.is_some() => {
                if positional.is_some() || approval.is_some() || !alt.is_empty() {
                    return Err(
                        "--from takes its addresses and pairing codes from the file.".into(),
                    );
                }
                let source = from.unwrap();
                let mut text = String::new();
                if source == "-" {
                    std::io::stdin().read_to_string(&mut text)?;
                } else {
                    text = fs::read_to_string(policy_cli::expand(source))?;
                }
                let mut counts = (0, 0);
                for (i, line) in text.lines().enumerate() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    counts.1 += 1;
                    let fields: Vec<_> = line.split_whitespace().collect();
                    let [addr, code] = fields.as_slice() else {
                        println!("line {}: failed: expected `<url> <pairing-code>`", i + 1);
                        continue;
                    };
                    let display = origin(addr).unwrap_or_else(|_| format!("line {}", i + 1));
                    match link(&mut db, &dir, &[addr.to_string()], code, level, true) {
                        Ok((id, name, kept, _)) => {
                            counts.0 += 1;
                            if kept {
                                println!(
                                    "{display}: already linked as {name} ({id}), left as it is"
                                )
                            } else {
                                println!("{display}: linked {name} ({id}) with {level} access")
                            }
                        }
                        Err(e) => println!("{display}: failed: {e}"),
                    }
                }
                if counts.1 == 0 {
                    return Err("Nothing to link: expected lines of `<url> <pairing-code>`.".into());
                }
                println!("\n{} of {} linked.", counts.0, counts.1);
                if counts.0 < counts.1 {
                    return Err(format!(
                        "{} of {} environments were not linked.",
                        counts.1 - counts.0,
                        counts.1
                    )
                    .into());
                }
                Ok(String::new())
            }
            "link" => {
                let (a, c) = positional
                    .zip(approval)
                    .ok_or("Give an address and --pairing-code, or --from <file>.")?;
                alt.insert(0, a.into());
                let (id, name, _, exp) = link(&mut db, &dir, &alt, c, level, false)?;
                Ok(format!(
                    "Linked {name} ({id}) with {level} access, until {exp}."
                ))
            }
            _ => Err("Unknown environment command.".into()),
        }
    };
    Some(match run() {
        Ok(s) => {
            if !s.is_empty() {
                println!("{s}\n")
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn plain_http_peers_need_loopback_or_a_tailscale_only_address() {
        for url in [
            "http://localhost:3773",
            "http://127.0.0.1:3773",
            "http://[::1]:3773",
            "http://box.tail.ts.net:3773",
            "http://[fd7a:115c:a1e0::1]:3773",
            "https://100.64.0.6:3773",
        ] {
            assert!(super::origin(url).is_ok(), "{url} was refused");
        }
        // Carrier-grade NAT and WARP share 100.64.0.0/10, and a resolver may send
        // *.localhost off the machine.
        for url in [
            "http://100.64.0.6:3773",
            "http://100.127.255.254:3773",
            "http://box.localhost:3773",
            "http://192.168.1.20:3773",
        ] {
            assert!(super::origin(url).is_err(), "{url} was accepted");
        }
    }

    #[test]
    fn a_peer_s_refusal_cannot_reorder_or_hide_terminal_text() {
        use std::io::{Read, Write};
        let peer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", peer.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            let (mut stream, _) = peer.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            // The request body is a JSON object, so its closing brace ends it.
            while !request.ends_with(b"}") {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&chunk[..read]);
            }
            let body = serde_json::json!({
                "error_description": "Off \u{202e}gnp\u{200b}.exe \u{2066}x\u{2069}\u{feff}\u{61c}\u{1b}\u{7} in Settings → Labs"
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let refusal = super::register(&url, "test").unwrap_err().to_string();
        served.join().unwrap();
        assert_eq!(
            refusal,
            "The peer refused to register this environment: Off gnp.exe x in Settings → Labs"
        );
    }
}
