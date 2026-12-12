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
pub(crate) mod rpc;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Why linking or calling a peer failed, with Node's `PeerLinkError` reason.
#[derive(Debug)]
pub(crate) struct LinkFailure {
    reason: &'static str,
    message: String,
    answered_as: Option<String>,
}
impl std::fmt::Display for LinkFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for LinkFailure {}
fn fail(reason: &'static str, message: impl Into<String>) -> Box<dyn std::error::Error> {
    Box::new(LinkFailure {
        reason,
        message: message.into(),
        answered_as: None,
    })
}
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
            && matches!(
                tool,
                "t3_thread_launch" | "t3_thread_send" | "t3_thread_interrupt"
            ))
            || (p.schedule_write
                && matches!(
                    tool,
                    "schedule_task" | "delete_scheduled_task" | "run_scheduled_task_now"
                )))
        && args.get("environmentId").is_none()
        && args.get("environment").is_none()
}
pub(crate) fn enabled(dir: &Path) -> bool {
    let Ok(policy) = policy_cli::installed_policy() else {
        return false;
    };
    let setting = policy
        .as_ref()
        .and_then(|(_, p)| p.pointer("/settings/linkedEnvironmentsEnabled"));
    let managed = setting.and_then(|v| v["value"].as_bool());
    if setting.is_some_and(|v| v["locked"] == true) {
        return managed.unwrap_or(false);
    }
    fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|s| crate::theme_cli::parse_settings(&s))
        .and_then(|v| v["linkedEnvironmentsEnabled"].as_bool())
        .or(managed)
        .unwrap_or(false)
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
fn loopback(h: &str) -> bool {
    let h = h.trim_matches(['[', ']']);
    h == "localhost"
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}
fn origin(s: &str) -> Result<String> {
    // Never the address as given: it may hold a username, password or query.
    let not_http = || {
        fail(
            "unreachable",
            "That address is not an http or https address.",
        )
    };
    let u = Url::parse(s).map_err(|_| not_http())?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(not_http());
    }
    let h = u.host_str().ok_or_else(not_http)?.trim_matches(['[', ']']);
    let local = loopback(h);
    let tail = h.ends_with(".ts.net")
        || h.parse::<std::net::Ipv6Addr>()
            .is_ok_and(|v| v.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0]);
    let origin = u.origin().ascii_serialization();
    if u.scheme() == "http" && !(local || tail) {
        return Err(fail(
            "unreachable",
            format!(
                "{origin} is plain http, which would send the link's credentials unencrypted. Use its https address, or its Tailscale address."
            ),
        ));
    }
    Ok(origin)
}
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(6))
        .build()
}
/// How long a peer gets to answer: a loopback one should answer at once.
fn probe_timeout(origin: &str) -> Duration {
    let local = Url::parse(origin)
        .ok()
        .and_then(|u| u.host_str().map(loopback))
        .unwrap_or(false);
    Duration::from_secs(if local { 3 } else { 10 })
}
/// The connection error's system code, as Node names it.
fn transport_code(error: &ureq::Transport) -> Option<&'static str> {
    use std::io::ErrorKind as Kind;
    if error.kind() == ureq::ErrorKind::Dns {
        return Some("ENOTFOUND");
    }
    let mut source = std::error::Error::source(error);
    while let Some(e) = source {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            return match io.kind() {
                Kind::ConnectionRefused => Some("ECONNREFUSED"),
                Kind::ConnectionReset => Some("ECONNRESET"),
                _ => None,
            };
        }
        source = e.source();
    }
    None
}
/// The environment answering at `addr`, or why nothing there answers as T3 Code. A brief
/// network drop gets one more try a second later; `within` bounds both.
fn probe_within(addr: &str, within: Duration) -> Result<Value> {
    let addr = origin(addr)?;
    let deadline = std::time::Instant::now() + within;
    let timed_out = || {
        fail(
            "unreachable",
            format!("{addr} did not answer within {} seconds.", within.as_secs()),
        )
    };
    let mut retried = false;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(timed_out());
        }
        let reply = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout(left)
            .build()
            .get(&format!("{addr}/.well-known/t3/environment"))
            .call();
        let transport = match reply {
            Err(ureq::Error::Transport(t)) => t,
            reply => {
                let not_t3 = || {
                    fail(
                        "not_a_t3_environment",
                        format!(
                            "{addr} answered, but not as a T3 Code environment this version understands."
                        ),
                    )
                };
                let Ok(reply) = reply else {
                    return Err(not_t3());
                };
                if reply.status() != 200 {
                    return Err(not_t3());
                }
                let v: Value = serde_json::from_reader(reply.into_reader().take(1024 * 1024))
                    .map_err(|_| not_t3())?;
                if field(&v, "environmentId").is_err() || field(&v, "label").is_err() {
                    return Err(not_t3());
                }
                return Ok(v);
            }
        };
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if transport.kind() == ureq::ErrorKind::Io && left.is_zero() {
            return Err(timed_out());
        }
        if retried || left <= Duration::from_secs(1) {
            let code = transport_code(&transport);
            return Err(if code.is_none() && left.is_zero() {
                timed_out()
            } else {
                fail(
                    "unreachable",
                    match code {
                        Some(code) => format!("{addr} did not answer ({code})."),
                        None => format!("{addr} did not answer."),
                    },
                )
            });
        }
        retried = true;
        std::thread::sleep(Duration::from_secs(1));
    }
}
fn probe(addr: &str) -> Result<Value> {
    let within = origin(addr).map(|o| probe_timeout(&o))?;
    probe_within(addr, within)
}

/// A refusal from a linked environment call, as the agent that asked hears it.
pub(crate) type PeerRefusal = (&'static str, String);

const NOTHING_SENT: &str = "The call did not run there. Retry once in a moment; if it fails again, tell the user instead of retrying.";
const OUTCOME_UNKNOWN: &str = "The call may still have run there. Retry a read once. Do not repeat a send or launch unless reading there shows it did not arrive; if you cannot tell, tell the user the outcome is unknown.";

/// Runs one MCP tool in the linked environment `id` and returns its MCP `result`. Only a
/// stored, unexpired, fenced link is used, and its credential goes only to an address that
/// still answers as that environment. `allowed` sees the link's access and label first.
pub(crate) fn peer_tool(
    dir: &Path,
    id: &str,
    tool: &str,
    args: &Value,
    limit: &str,
    sender: Option<&str>,
    allowed: impl FnOnce(&str, &str) -> std::result::Result<(), PeerRefusal>,
) -> std::result::Result<Value, PeerRefusal> {
    let storage = |error: &dyn std::fmt::Display| ("orchestration_error", error.to_string());
    if !enabled(dir) {
        return Err(("capability_denied", OFF.into()));
    }
    let db = Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| storage(&e))?;
    let row: Option<(String, String, String, String, String, bool)> = db
        .query_row(
            "SELECT label,secret_name,urls_json,access,expires_at,fenced=1 FROM peer_environment_links
             WHERE environment_id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
        )
        .optional()
        .map_err(|e| storage(&e))?;
    let Some((label, secret, urls, access, expires_at, fenced)) = row else {
        return Err((
            "invalid_request",
            format!(
                "This environment is not linked to {id}. t3_environment_links lists the linked ones."
            ),
        ));
    };
    if expires_at <= iso(current_ms()).map_err(|e| storage(&e))? {
        return Err((
            "capability_denied",
            format!(
                "The link to {label} expired. Link it again with a new pairing code from {label}."
            ),
        ));
    }
    if !fenced {
        return Err((
            "capability_denied",
            format!(
                "The link to {label} was made before linked work was held to its access. Link it again."
            ),
        ));
    }
    allowed(&access, &label)?;
    let urls: Vec<String> = serde_json::from_str(&urls).map_err(|e| storage(&e))?;
    let unreachable = || {
        (
            "orchestration_error",
            format!(
                "{label} did not answer at {}. It may be offline or asleep, or its address may have changed, and the call did not run there. Retrying right away rarely helps: go on with other work and try again later, or tell the user it is unreachable.",
                urls.join(", ")
            ),
        )
    };
    let primary = urls
        .first()
        .and_then(|url| origin(url).ok())
        .ok_or_else(unreachable)?;
    let target = urls
        .iter()
        .filter_map(|url| origin(url).ok())
        .filter(|url| !primary.starts_with("https://") || url.starts_with("https://"))
        .find(|url| {
            probe(url).is_ok_and(|v| {
                v["environmentId"] == id
                    && v["capabilities"]["linkFence"] == true
                    && v["capabilities"]["mcpModeLimitHeader"] == true
            })
        })
        .ok_or_else(unreachable)?;
    let token = secret_file(dir, &secret)
        .and_then(|path| Ok(fs::read_to_string(path)?))
        .map_err(|_| {
            (
                "invalid_request",
                format!("The link to {label} lost its credential. Link it again."),
            )
        })?;
    let transport = agent();
    let version = "2025-06-18";
    let not_started = || {
        (
            "orchestration_error",
            format!(
                "The linked environment answered a reachability check, then did not start a session. It may be waking up or restarting. {NOTHING_SENT}"
            ),
        )
    };
    let lost = || {
        (
            "orchestration_error",
            format!(
                "The connection to the linked environment dropped before its reply arrived. {OUTCOME_UNKNOWN}"
            ),
        )
    };
    let send = |message: Value, session: Option<&str>, sent: bool| {
        let mut request = transport
            .post(&format!("{target}/mcp"))
            .set("Authorization", &format!("Bearer {}", token.trim()))
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream")
            .set("t3-mode-limit", limit);
        if let Some(session) = session {
            request = request
                .set("mcp-session-id", session)
                .set("mcp-protocol-version", version);
        }
        if sent && let Some(sender) = sender {
            request = request.set("t3-sender-thread", sender);
        }
        match request.send_bytes(message.to_string().as_bytes()) {
            Ok(response) => Ok(response),
            Err(ureq::Error::Status(401, _)) => Err((
                "capability_denied",
                format!(
                    "{label} no longer accepts this link. Link it again with a new pairing code from {label}."
                ),
            )),
            Err(ureq::Error::Status(status, _)) if status >= 500 => Err((
                "orchestration_error",
                format!(
                    "The linked environment's address answered HTTP {status} instead of T3 Code. That is usually a tunnel or proxy in front of it reporting that T3 Code there is down, restarting, or took too long. {}",
                    if sent { OUTCOME_UNKNOWN } else { NOTHING_SENT }
                ),
            )),
            Err(ureq::Error::Status(status, _)) => Err((
                "orchestration_error",
                format!("The linked environment answered HTTP {status}."),
            )),
            Err(_) if sent => Err(lost()),
            Err(_) => Err(not_started()),
        }
    };
    let initialized = send(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":version,"capabilities":{},"clientInfo":{"name":"T3 Code","version":env!("CARGO_PKG_VERSION")}
        }}),
        None,
        false,
    )?;
    if initialized.status() != 200 {
        return Err(not_started());
    }
    let session = initialized.header("mcp-session-id").map(str::to_owned);
    if send(
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        session.as_deref(),
        false,
    )?
    .status()
        != 202
    {
        return Err(not_started());
    }
    let response = send(
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}}),
        session.as_deref(),
        true,
    )?;
    if response.status() != 200 {
        return Err((
            "orchestration_error",
            format!(
                "The linked environment answered HTTP {}.",
                response.status()
            ),
        ));
    }
    let shape = || {
        (
            "orchestration_error",
            "The linked environment answered in an unexpected shape.".to_owned(),
        )
    };
    let event_stream = response.content_type() == "text/event-stream";
    let mut bytes = String::new();
    response
        .into_reader()
        .take(16 * 1024 * 1024)
        .read_to_string(&mut bytes)
        .map_err(|_| lost())?;
    let reply: Value = if event_stream {
        bytes
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .find(|message| message["id"] == 2)
            .ok_or_else(shape)?
    } else {
        serde_json::from_str(&bytes).map_err(|_| shape())?
    };
    if let Some(message) = reply["error"]["message"].as_str() {
        return Err(("invalid_request", message.to_owned()));
    }
    if !reply["result"].is_object() {
        return Err((
            "orchestration_error",
            "The linked environment returned no result.".into(),
        ));
    }
    Ok(reply["result"].clone())
}

/// A schedule request to the linked environment `id`.
pub(crate) fn remote_schedule(
    dir: &Path,
    id: &str,
    tool: &str,
    args: &Value,
    mode: &str,
    plan: bool,
) -> std::result::Result<Value, String> {
    let mode = if mode == "read-only" {
        "approval-required"
    } else {
        mode
    };
    let limit = format!("{mode}/{}", if plan { "plan" } else { "default" });
    let result = peer_tool(dir, id, tool, args, &limit, None, |access, _| {
        if tool != "list_scheduled_tasks" && access != "full-access" {
            return Err((
                "capability_denied",
                "Changing scheduled tasks in a linked environment requires a full-access link."
                    .into(),
            ));
        }
        Ok(())
    })
    .map_err(|(_, message)| message)?;
    if result["isError"] == true {
        return Err(result["content"][0]["text"]
            .as_str()
            .unwrap_or("The linked environment refused the schedule request.")
            .to_owned());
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
/// One sign-in call's answer. Only the peer's own refusals are rejections: a dropped
/// connection, or an answer this version cannot read, says so instead.
fn signin_call(
    addr: &str,
    reply: std::result::Result<ureq::Response, ureq::Error>,
    refusal: impl FnOnce(&Value) -> Option<String>,
) -> Result<Value> {
    let incompatible = || {
        fail(
            "incompatible",
            format!(
                "{addr} answered in a shape this version does not understand. Update both environments."
            ),
        )
    };
    let (ok, reply) = match reply {
        Ok(reply) if reply.status() < 300 => (true, reply),
        Ok(reply) => (false, reply),
        Err(ureq::Error::Status(_, reply)) => (false, reply),
        Err(ureq::Error::Transport(_)) => {
            return Err(fail(
                "unreachable",
                format!("{addr} stopped answering while linking."),
            ));
        }
    };
    let stopped = || {
        fail(
            "unreachable",
            format!("{addr} stopped answering while linking."),
        )
    };
    let status = reply.status();
    let body = serde_json::from_reader::<_, Value>(reply.into_reader().take(1024 * 1024));
    if ok {
        return body.map_err(|_| incompatible());
    }
    // Node's client reads only the declared refusal; any other error answer is a failed
    // request, not a shape it misread.
    let why = body
        .ok()
        .filter(|_| status == 400)
        .and_then(|body| refusal(&body));
    // The peer's text can reach a terminal.
    let clean = |s: String| s.chars().filter(|c| printable(*c)).collect::<String>();
    Err(why.map_or_else(stopped, |why| fail("pairing_rejected", clean(why))))
}
fn oauth_error(body: &Value, errors: &[&str]) -> Option<String> {
    errors
        .contains(&body["error"].as_str()?)
        .then(|| body["error_description"].as_str().map(str::to_owned))?
}
fn register(addr: &str, name: &str) -> Result<Value> {
    let request = json!({"client_name":format!("Appz Studio · {name}"),"redirect_uris":[REDIRECT],"software_id":"t3code-peer-link"});
    let reply = agent()
        .post(&format!("{addr}/oauth/mcp/register"))
        .set("Content-Type", "application/json")
        .send_bytes(&serde_json::to_vec(&request)?);
    signin_call(addr, reply, |body| {
        oauth_error(body, &["invalid_client_metadata", "invalid_redirect_uri"])
            .map(|why| format!("The peer refused to register this environment: {why}"))
    })
}
fn login(addr: &str, name: &str, approval: &str, level: &str) -> Result<(String, i64)> {
    let incompatible = || {
        fail(
            "incompatible",
            format!(
                "{addr} answered in a shape this version does not understand. Update both environments."
            ),
        )
    };
    let reg = register(addr, name)?;
    let cid = field(&reg, "client_id").map_err(|_| incompatible())?;
    let verifier = random(32)?;
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
    let state = random(16)?;
    let resource = format!("{addr}/mcp");
    let decision = signin_call(
        addr,
        agent()
            .post(&format!("{addr}/oauth/mcp/decision"))
            .set("Content-Type", "application/json")
            .send_bytes(&serde_json::to_vec(&json!({"authorization":{"response_type":"code","client_id":cid,"redirect_uri":REDIRECT,"code_challenge":challenge,"code_challenge_method":"S256","state":state,"resource":resource},"decision":{"_tag":"pairing-code","access":level,"code":approval}}))?),
        |body| {
            (body["_tag"] == "AuthMcpApprovalError")
                .then(|| body["message"].as_str().map(str::to_owned))?
        },
    )?;
    let redirect = field(&decision, "redirectTo").map_err(|_| incompatible())?;
    let redirect = Url::parse(redirect).map_err(|_| fail("incompatible", format!(
        "{addr} answered the sign-in with an address this version cannot read. Update both environments."
    )))?;
    let mut target = redirect.clone();
    target.set_query(None);
    if target.as_str() != REDIRECT {
        return Err(fail(
            "incompatible",
            "The peer's callback address did not match.",
        ));
    }
    let query = |k: &str| {
        let mut values = redirect
            .query_pairs()
            .filter(|(key, _)| key == k)
            .map(|(_, v)| v.into_owned());
        let first = values.next()?;
        values.next().is_none().then_some(first)
    };
    let code = query("code").filter(|_| query("state").as_deref() == Some(&state));
    let Some(code) = code else {
        return Err(fail(
            "pairing_rejected",
            query("error_description").unwrap_or_else(|| {
                "The peer did not approve the link. Check the pairing code and try again.".into()
            }),
        ));
    };
    let token = signin_call(
        addr,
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
        |body| {
            oauth_error(
                body,
                &[
                    "invalid_request",
                    "invalid_client",
                    "invalid_grant",
                    "unsupported_grant_type",
                ],
            )
            .map(|why| format!("The peer refused the sign-in: {why}"))
        },
    )?;
    if token["token_type"] != "Bearer" {
        return Err(fail("incompatible", "Unsupported peer token."));
    }
    Ok((
        field(&token, "access_token")
            .map_err(|_| incompatible())?
            .to_string(),
        token["expires_in"]
            .as_i64()
            .filter(|v| *v > 0)
            .and_then(|n| n.checked_mul(1000))
            .and_then(|ttl| current_ms().checked_add(ttl))
            .ok_or_else(incompatible)?,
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
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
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
    pub(crate) fn resolve(
        dir: &Path,
        id: &str,
    ) -> std::result::Result<Self, axum::http::StatusCode> {
        use axum::http::StatusCode as Status;
        if !enabled(dir) {
            return Err(Status::FORBIDDEN);
        }
        let db = Connection::open_with_flags(
            dir.join("statev2.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        let now = iso(current_ms()).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        let (secret, urls, level): (String, String, String) = db
            .query_row(
                "SELECT secret_name,urls_json,access FROM peer_environment_links
             WHERE environment_id=?1 AND fenced=1 AND expires_at>?2",
                params![id, now],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|_| Status::INTERNAL_SERVER_ERROR)?
            .ok_or(Status::NOT_FOUND)?;
        if !access(&level).is_some_and(|scopes| scopes.contains(&"orchestration:operate")) {
            return Err(Status::FORBIDDEN);
        }
        let token = secret_file(dir, &secret)
            .and_then(|path| Ok(fs::read_to_string(path)?))
            .map_err(|_| Status::FORBIDDEN)?;
        let urls: Vec<String> =
            serde_json::from_str(&urls).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        let primary = urls
            .first()
            .and_then(|url| origin(url).ok())
            .ok_or(Status::BAD_GATEWAY)?;
        let origin = urls
            .iter()
            .filter_map(|url| origin(url).ok())
            .filter(|url| !primary.starts_with("https://") || url.starts_with("https://"))
            .find(|url| {
                probe(url).is_ok_and(|v| {
                    v["environmentId"] == id && v["capabilities"]["linkedProjectDispatch"] == true
                })
            })
            .ok_or(Status::BAD_GATEWAY)?;
        Ok(Self { origin, token })
    }

    pub(crate) fn project_request(
        &self,
        body: &impl serde::Serialize,
    ) -> std::result::Result<Value, axum::http::StatusCode> {
        use axum::http::StatusCode as Status;
        let path = crate::project_coordination::linked::PATH;
        let body = serde_json::to_vec(body).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        let reply = agent()
            .post(&format!("{}{path}", self.origin))
            .timeout(Duration::from_secs(45))
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("Content-Type", "application/json")
            .send_bytes(&body);
        match reply {
            Ok(reply) if reply.status() == 200 => {
                serde_json::from_reader(reply.into_reader().take(64 * 1024))
                    .map_err(|_| Status::BAD_GATEWAY)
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
    crate::host_label::label(&std::env::current_dir().unwrap_or_default())
}
/// A stored link as Node's `PeerLink` reads it: a token from before link fencing counts
/// as expired at once, so only a new pairing code brings it back.
const LINK_COLUMNS: &str = "environment_id,label,urls_json,access,linked_at,CASE fenced WHEN 1 THEN expires_at ELSE linked_at END,last_reached_at,last_error";
fn link_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let urls: String = r.get(2)?;
    Ok(json!({
        "environmentId": r.get::<_, String>(0)?,
        "label": r.get::<_, String>(1)?,
        "urls": serde_json::from_str::<Value>(&urls).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
        })?,
        "access": r.get::<_, String>(3)?,
        "linkedAt": r.get::<_, String>(4)?,
        "expiresAt": r.get::<_, String>(5)?,
        "lastReachedAt": r.get::<_, Option<String>>(6)?,
        "lastError": r.get::<_, Option<String>>(7)?,
    }))
}
/// Node's `PeerLinkRequests.usableLink`: an expired link needs a new pairing code.
pub(crate) fn live_link(db: &Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let sql = format!("SELECT {LINK_COLUMNS} FROM peer_environment_links WHERE environment_id=?");
    Ok(db
        .query_row(&sql, [id], link_row)
        .optional()?
        .filter(|l| l["expiresAt"].as_str() > Some(now.as_str())))
}
fn stored_link(db: &Connection, id: &str) -> Result<Option<Value>> {
    let sql = format!("SELECT {LINK_COLUMNS} FROM peer_environment_links WHERE environment_id=?");
    Ok(db.query_row(&sql, [id], link_row).optional()?)
}
/// The addresses that answer as `id`, in the order given, with what the first one
/// answered. Loopback is this machine, where anything may answer as the one picked.
fn answering_as(urls: &[String], id: &str, name: &str) -> Result<(Value, Vec<String>)> {
    let mut matching: Vec<(String, Value)> = Vec::new();
    let mut failures = Vec::new();
    let mut answered_as = None;
    for url in urls {
        let checked = origin(url).and_then(|origin| {
            if Url::parse(&origin)?.host_str().is_some_and(loopback) {
                return Err(fail(
                    "unreachable",
                    format!("{origin} is this machine, not {name}."),
                ));
            }
            let peer = probe(&origin)?;
            if peer["environmentId"] != id {
                let label = peer["label"].as_str().unwrap_or_default().to_owned();
                answered_as.get_or_insert(label.clone());
                return Err(fail(
                    "unreachable",
                    format!("{origin} answered as another environment, {label}."),
                ));
            }
            Ok((origin, peer))
        });
        match checked {
            Ok(found) => matching.push(found),
            Err(e) => failures.push(e.to_string()),
        }
    }
    let Some((_, peer)) = matching.first() else {
        return Err(Box::new(LinkFailure {
            reason: "unreachable",
            message: format!(
                "This environment could not reach {name}: {}",
                failures.join(" ")
            ),
            answered_as,
        }));
    };
    let peer = peer.clone();
    let mut origins: Vec<String> = Vec::new();
    for (origin, _) in matching {
        if !origins.contains(&origin) {
            origins.push(origin)
        }
    }
    Ok((peer, origins))
}
/// Links to the peer at `addresses`, or with `keep`, leaves an unexpired link as it is.
/// `expected` is the environment the user picked, with what they call it.
fn link(
    db: &mut Connection,
    dir: &Path,
    addresses: &[String],
    approval: &str,
    level: &str,
    keep: bool,
    expected: Option<(&str, &str)>,
) -> Result<(Value, bool)> {
    if !enabled(dir) {
        return Err(fail("disabled", OFF));
    }
    // The user picked a machine: link through the addresses that answer as it, so
    // one that now answers as another never receives the pairing code.
    let (peer, urls) = match expected {
        Some((id, name)) => answering_as(addresses, id, name)?,
        None => {
            // Kept as given, as Node does: only addresses checked against a picked
            // environment are deduplicated.
            let urls = addresses
                .iter()
                .map(|raw| origin(raw))
                .collect::<Result<Vec<_>>>()?;
            let primary = urls.first().ok_or("Missing peer address.")?;
            (probe(primary)?, urls)
        }
    };
    let primary = &urls[0];
    let id = field(&peer, "environmentId")?;
    let name = field(&peer, "label")?;
    let now = iso(current_ms())?;
    let current = stored_link(db, id)?.filter(|l| l["expiresAt"].as_str() > Some(now.as_str()));
    if let Some(current) = current {
        if keep {
            return Ok((current, true));
        }
        // Anything can answer as a linked machine, so an address alone renews its link
        // only where the link already reaches it, and never moves it.
        let at = current["urls"]
            .as_array()
            .is_some_and(|u| u.iter().any(|u| u == primary));
        if expected.is_none() && !at {
            let label = current["label"].as_str().unwrap_or_default();
            return Err(fail(
                "pairing_rejected",
                format!(
                    "{primary} answers as {label}, which is already linked at another address. If {label} moved, forget that link first."
                ),
            ));
        }
    }
    if id == crate::environment_id::load(&dir.join("environment-id"))? {
        return Err(fail("self", "That address is this environment."));
    }
    if peer["capabilities"]["linkFence"] != true
        || peer["capabilities"]["mcpModeLimitHeader"] != true
    {
        return Err(fail(
            "incompatible",
            format!(
                "{name} runs a T3 Code version that cannot keep a linked agent's limits. Update it, then link again."
            ),
        ));
    }
    // A code issued here, even a used or expired one, must not reach the peer.
    let pasted = approval.trim().replace([' ', '-'], "").to_ascii_uppercase();
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM auth_pairing_links WHERE credential=?1)",
        [pasted],
        |r| r.get(0),
    )? {
        return Err(fail(
            "pairing_rejected",
            format!(
                "That pairing code was created on this environment, not on the {name} at {primary}. Create the link there and paste its code here."
            ),
        ));
    }
    let (token, exp) = login(primary, &label(), approval, level)?;
    let exp = iso(exp)?;
    let now = iso(current_ms())?;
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
    let link = json!({"environmentId":id,"label":name,"urls":urls,"access":level,"linkedAt":now,"expiresAt":exp,"lastReachedAt":now,"lastError":null});
    Ok((link, false))
}
/// How long a listing waits on a link's addresses; a real call still gives a waking
/// peer `probe_timeout`.
const LIST_PROBE: Duration = Duration::from_secs(3);
/// Every link with whether it can be used now. All links and their addresses are
/// checked at once, each within `LIST_PROBE`.
fn links(db: &Connection, dir: &Path) -> Result<Vec<Value>> {
    let denial = policy_denial(dir)?;
    let sql = format!(
        "SELECT {LINK_COLUMNS},secret_name FROM peer_environment_links ORDER BY label,environment_id"
    );
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt
        .query_map([], |r| Ok((link_row(r)?, r.get::<_, String>(8)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let now = iso(current_ms())?;
    let mut output: Vec<Value> = std::thread::scope(|scope| {
        let checks: Vec<_> = rows
            .into_iter()
            .map(|(mut link, secret)| {
                let live = link["expiresAt"].as_str() > Some(now.as_str());
                let denial = denial.clone();
                scope.spawn(move || {
                    let mut status = "expired";
                    if let Some(denial) = denial {
                        // Policy forbids even the reachability check.
                        if live {
                            status = "unreachable";
                        }
                        link["lastError"] = denial.into();
                    } else if live && secret_file(dir, &secret).is_ok_and(|p| p.is_file()) {
                        // Without its token a link can make no call, so it counts as expired.
                        status = "unreachable";
                        let id = link["environmentId"].clone();
                        let urls: Vec<String> =
                            serde_json::from_value(link["urls"].clone()).unwrap_or_default();
                        let answered = std::thread::scope(|scope| {
                            let probes: Vec<_> = urls
                                .iter()
                                .map(|url| scope.spawn(move || probe_within(url, LIST_PROBE).ok()))
                                .collect();
                            probes
                                .into_iter()
                                .filter_map(|p| p.join().ok().flatten())
                                .find(|peer| peer["environmentId"] == id)
                        });
                        if let Some(peer) = answered {
                            status = "reachable";
                            link["label"] = peer["label"].clone();
                        }
                    }
                    link["status"] = status.into();
                    link
                })
            })
            .collect();
        checks
            .into_iter()
            .map(|c| c.join().expect("link check"))
            .collect()
    });
    // A peer's label follows its machine name, so the link takes the one it answers with.
    for link in &mut output {
        if link["status"] == "reachable" {
            db.execute(
                "UPDATE peer_environment_links SET label=?1 WHERE environment_id=?2 AND label<>?1",
                params![link["label"].as_str(), link["environmentId"].as_str()],
            )?;
        }
    }
    Ok(output)
}
fn list(db: &Connection, dir: &Path, json_mode: bool) -> Result<String> {
    let output = links(db, dir)?;
    if json_mode {
        return Ok(serde_json::to_string(&output)?);
    }
    let lines: Vec<String> = output
        .iter()
        .map(|l| {
            let text = |k: &str| l[k].as_str().unwrap_or_default().to_owned();
            let urls: Vec<String> = serde_json::from_value(l["urls"].clone()).unwrap_or_default();
            format!(
                "{} ({})\n  {}, access {}, expires {}\n  {}{}",
                text("label"),
                text("environmentId"),
                text("status"),
                text("access"),
                text("expiresAt"),
                urls.join(", "),
                l["lastError"]
                    .as_str()
                    .map(|s| format!("\n  last error: {s}"))
                    .unwrap_or_default()
            )
        })
        .collect();
    Ok(if lines.is_empty() {
        "No linked environments.".into()
    } else {
        lines.join("\n\n")
    })
}
/// Forgets the link to `id`: whether one was stored, and whether the peer ended its
/// session. A peer that is gone lets its session expire instead.
fn forget(db: &mut Connection, dir: &Path, id: &str) -> Result<(bool, bool)> {
    let row:Option<(String,String)>=db.query_row("DELETE FROM peer_environment_links WHERE environment_id=? RETURNING secret_name,urls_json",[id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((name, raw)) = row else {
        return Ok((false, false));
    };
    let path = secret_file(dir, &name)?;
    let token = fs::read_to_string(&path).ok();
    if path.try_exists()? {
        fs::remove_file(path)?
    }
    if let Some(token) = token {
        for url in serde_json::from_str::<Vec<String>>(&raw)? {
            let Ok(a) = origin(&url) else { continue };
            // An address can change hands after linking; only the linked peer may see the token.
            if !probe(&a).is_ok_and(|v| v["environmentId"] == id) {
                continue;
            }
            let response = ureq::AgentBuilder::new()
                .redirects(0)
                .timeout(probe_timeout(&a))
                .build()
                .post(&format!("{a}/oauth/mcp/revoke"))
                .send_form(&[("token", token.as_str())]);
            if response.is_ok_and(|r| r.status() == 200) {
                return Ok((true, true));
            }
        }
    }
    Ok((true, false))
}
fn unlink(db: &mut Connection, dir: &Path, id: &str) -> Result<String> {
    Ok(match forget(db, dir, id)? {
        (false, _) => format!("No linked environment {id}."),
        (true, true) => format!("Forgot {id} and ended its session there."),
        (true, false) => format!(
            "Forgot {id}. It did not answer, so revoke it in that environment's Sharing & access to end its session there."
        ),
    })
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
                    match link(&mut db, &dir, &[addr.to_string()], code, level, true, None) {
                        Ok((l, kept)) => {
                            let (id, name) =
                                (&l["environmentId"], l["label"].as_str().unwrap_or_default());
                            let id = id.as_str().unwrap_or_default();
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
                let (l, _) = link(&mut db, &dir, &alt, c, level, false, None)?;
                let text = |k: &str| l[k].as_str().unwrap_or_default().to_owned();
                Ok(format!(
                    "Linked {} ({}) with {level} access, until {}.",
                    text("label"),
                    text("environmentId"),
                    text("expiresAt")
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
                "error": "invalid_client_metadata",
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
