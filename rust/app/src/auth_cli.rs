use crate::{
    policy_cli,
    serve::{self, auth},
};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    path::Path,
    process::ExitCode,
    time::{Duration, SystemTime},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const PAIR_REVOKE: &str = "/api/auth/pairing-links/revoke";
const SESSION_REVOKE: &str = "/api/auth/clients/revoke";
const DEVICE_APPROVE: &str = "/api/auth/connect-devices/approve";
const DEVICE_REVOKE: &str = "/api/auth/connect-devices/revoke";
pub(crate) fn access_path(s: &str) -> bool {
    matches!(
        s,
        PAIR_REVOKE | SESSION_REVOKE | DEVICE_APPROVE | DEVICE_REVOKE
    )
}
fn now() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn code(key: &str) -> String {
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let chars: Vec<_> = key
        .bytes()
        .take(8)
        .map(|b| {
            char::from(
                b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ"
                    [alphabet.iter().position(|x| *x == b).unwrap_or(0) % 32],
            )
        })
        .collect();
    format!(
        "{}-{}",
        chars.iter().take(4).collect::<String>(),
        chars.iter().skip(4).collect::<String>()
    )
}
fn normalized(s: &str) -> String {
    s.bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| b.to_ascii_uppercase() as char)
        .collect()
}
fn describe(v: &Value) -> String {
    let parts: Vec<_> = ["label", "deviceType", "os", "browser", "ipAddress"]
        .iter()
        .filter_map(|k| {
            v[k].as_str()
                .filter(|s| !s.is_empty() && (*k != "deviceType" || *s != "unknown"))
        })
        .collect();
    if parts.is_empty() {
        "unlabeled client".into()
    } else {
        parts.join(" | ")
    }
}
fn scopes(v: &Value) -> String {
    v["scopes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}
fn string<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn required<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("Expected {k}.").into())
}
fn revoke_device(tx: &Transaction<'_>, key: &str, stamp: &str) -> Result<bool> {
    let devices = tx.execute(
        "DELETE FROM auth_connect_devices WHERE proof_key_thumbprint=?",
        [key],
    )?;
    tx.execute("UPDATE auth_pairing_links SET revoked_at=?1 WHERE proof_key_thumbprint=?2 AND consumed_at IS NULL AND revoked_at IS NULL",params![stamp,key])?;
    let sessions=tx.execute("UPDATE auth_sessions SET revoked_at=?1 WHERE proof_key_thumbprint=?2 AND revoked_at IS NULL",params![stamp,key])?;
    Ok(devices + sessions > 0)
}
pub(crate) fn change(tx: &Transaction<'_>, path: &str, v: &Value) -> Result<Value> {
    let stamp = now();
    Ok(match path {
        PAIR_REVOKE => {
            json!({"revoked":tx.execute("UPDATE auth_pairing_links SET revoked_at=?1,connect_denied=requires_connect_approval WHERE id=?2 AND revoked_at IS NULL AND consumed_at IS NULL AND NOT(requires_connect_approval=1 AND proof_key_thumbprint IN (SELECT proof_key_thumbprint FROM auth_connect_devices))",params![stamp,required(v,"id")?])?>0})
        }
        DEVICE_APPROVE => {
            json!({"approved":tx.execute("INSERT INTO auth_connect_devices(proof_key_thumbprint,client_json,approved_at) SELECT proof_key_thumbprint,requested_client_json,?1 FROM auth_pairing_links WHERE id=?2 AND requires_connect_approval=1 AND proof_key_thumbprint IS NOT NULL AND consumed_at IS NULL AND revoked_at IS NULL AND expires_at>?1 ON CONFLICT(proof_key_thumbprint) DO UPDATE SET client_json=COALESCE(excluded.client_json,auth_connect_devices.client_json)",params![stamp,required(v,"pairingLinkId")?])?>0})
        }
        DEVICE_REVOKE => {
            json!({"revoked":revoke_device(tx,required(v,"proofKeyThumbprint")?,&stamp)?})
        }
        SESSION_REVOKE => {
            let sid = required(v, "sessionId")?;
            let key=tx.query_row("SELECT proof_key_thumbprint FROM auth_sessions WHERE session_id=? AND revoked_at IS NULL",[sid],|r|r.get::<_,Option<String>>(0)).optional()?.flatten();
            let revoked = if let Some(key) = key {
                revoke_device(tx, &key, &stamp)?
            } else {
                tx.execute("UPDATE auth_sessions SET revoked_at=?1 WHERE session_id=?2 AND revoked_at IS NULL",params![stamp,sid])?>0
            };
            json!({"revoked":revoked})
        }
        _ => return Err("Unknown auth management operation.".into()),
    })
}
struct Link {
    id: String,
    pair: Value,
    key: Option<String>,
    request: Option<Value>,
    subject: String,
}
fn links(db: &Connection) -> Result<Vec<Link>> {
    let mut stmt=db.prepare("SELECT id,label,scopes,created_at,expires_at,CASE WHEN requires_connect_approval=1 THEN proof_key_thumbprint END,requested_client_json,subject FROM auth_pairing_links WHERE revoked_at IS NULL AND consumed_at IS NULL AND expires_at>? AND subject<>'administrative-bootstrap' AND subject NOT LIKE 'mcp-approval:%' AND NOT(requires_connect_approval=1 AND proof_key_thumbprint IN (SELECT proof_key_thumbprint FROM auth_connect_devices)) ORDER BY created_at DESC,id DESC")?;
    let mut rows = stmt.query([now()])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let id: String = r.get(0)?;
        let label: Option<String> = r.get(1)?;
        let scopes: Value = serde_json::from_str(&r.get::<_, String>(2)?)?;
        let mut pair = json!({"id":id,"scopes":scopes,"createdAt":r.get::<_,String>(3)?,"expiresAt":r.get::<_,String>(4)?});
        if let Some(s) = label {
            pair["label"] = json!(s)
        }
        let key: Option<String> = r.get(5)?;
        let mut request = key.as_deref().map(|k| json!({"verificationCode":code(k)}));
        if let Some(req) = request.as_mut() {
            if let Some(raw) = r.get::<_, Option<String>>(6)? {
                req["client"] = serde_json::from_str(&raw)?
            }
        }
        out.push(Link {
            id,
            pair,
            key,
            request,
            subject: r.get(7)?,
        })
    }
    Ok(out)
}

pub(crate) fn pairing_links(db: &Connection) -> Result<Vec<Value>> {
    Ok(links(db)?
        .into_iter()
        .map(|link| {
            let mut pair = link.pair;
            pair["subject"] = link.subject.into();
            if let Some(request) = link.request {
                pair["connectDeviceRequest"] = request;
            }
            pair
        })
        .collect())
}
pub(crate) fn trusted(db: &Connection) -> Result<Vec<Value>> {
    let mut stmt=db.prepare("SELECT proof_key_thumbprint,client_json,approved_at FROM auth_connect_devices ORDER BY approved_at DESC,proof_key_thumbprint")?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let key: String = r.get(0)?;
        let mut v = json!({"proofKeyThumbprint":key,"verificationCode":code(&key),"approvedAt":r.get::<_,String>(2)?});
        if let Some(raw) = r.get::<_, Option<String>>(1)? {
            v["client"] = serde_json::from_str(&raw)?
        }
        out.push(v)
    }
    Ok(out)
}
pub(crate) fn sessions(db: &Connection) -> Result<Vec<Value>> {
    let mut stmt=db.prepare("SELECT session_id,method,scopes,subject,issued_at,expires_at,last_connected_at,client_device_type,client_label,client_ip_address,client_user_agent,client_os,client_browser,client_surface,client_app_version FROM auth_sessions WHERE revoked_at IS NULL AND expires_at>? ORDER BY EXISTS(SELECT 1 FROM json_each(scopes) WHERE value='access:write') DESC,issued_at DESC,session_id DESC")?;
    let mut out = Vec::new();
    let mut rows = stmt.query([now()])?;
    while let Some(r) = rows.next()? {
        let mut client = json!({"deviceType":r.get::<_,String>(7)?});
        for (i, k) in [
            "label",
            "ipAddress",
            "userAgent",
            "os",
            "browser",
            "surface",
            "appVersion",
        ]
        .iter()
        .enumerate()
        {
            if let Some(s) = r.get::<_, Option<String>>(8 + i)? {
                client[*k] = json!(s)
            }
        }
        out.push(json!({"sessionId":r.get::<_,String>(0)?,"method":r.get::<_,String>(1)?,"scopes":serde_json::from_str::<Value>(&r.get::<_,String>(2)?)?,"subject":r.get::<_,String>(3)?,"issuedAt":r.get::<_,String>(4)?,"expiresAt":r.get::<_,String>(5)?,"lastConnectedAt":r.get::<_,Option<String>>(6)?,"connected":false,"client":client}));
    }
    Ok(out)
}
#[derive(Default)]
struct Options {
    base: Option<String>,
    dev: Option<String>,
    label: Option<String>,
    url: Option<url::Url>,
    subject: Option<String>,
    scopes: Vec<String>,
    ttl: Option<i64>,
    json: bool,
    token: bool,
    id: Option<String>,
}
fn ttl(s: &str) -> Result<i64> {
    let s = s.trim().to_ascii_lowercase();
    let n = s
        .find(|c: char| !c.is_ascii_digit())
        .ok_or("Invalid duration.")?;
    let factor = match s[n..].trim() {
        "ms" | "millis" | "millisecond" | "milliseconds" => 1,
        "s" | "second" | "seconds" => 1000,
        "m" | "minute" | "minutes" => 60_000,
        "h" | "hour" | "hours" => 3600_000,
        "d" | "day" | "days" => 86_400_000,
        "w" | "week" | "weeks" => 604_800_000,
        _ => return Err("Invalid duration. Use values like 5m, 1h, 30d, or 15 minutes.".into()),
    };
    s[..n]
        .parse::<i64>()?
        .checked_mul(factor)
        .ok_or_else(|| "Duration is too long.".into())
}
fn parse(group: &str, action: &str, args: &[OsString]) -> Result<Options> {
    let mut f = Options::default();
    let mut args = args.iter();
    let create = (group, action) == ("pairing", "create");
    let issue = (group, action) == ("session", "issue");
    while let Some(arg) = args.next() {
        let raw = arg.to_str().ok_or("Invalid argument encoding.")?;
        let (flag, inline) = raw
            .split_once('=')
            .map_or((raw, None), |(a, b)| (a, Some(b)));
        let mut val = || {
            inline
                .or_else(|| args.next()?.to_str())
                .ok_or("Missing flag value.")
        };
        match flag {
            "--base-dir" => f.base = Some(val()?.into()),
            "--dev-url" => {
                let s = val()?;
                url::Url::parse(s)?;
                f.dev = Some(s.to_owned())
            }
            "--scope" if create || issue => {
                let s = val()?;
                if !auth::valid_scope(s) {
                    return Err("Unknown authorization scope.".into());
                }
                if !f.scopes.iter().any(|x| x == s) {
                    f.scopes.push(s.into())
                }
            }
            "--label" if create || issue => f.label = Some(val()?.into()),
            "--subject" if issue => f.subject = Some(val()?.into()),
            "--base-url" if create => {
                let u = url::Url::parse(val()?)?;
                if !matches!(u.scheme(), "http" | "https") {
                    return Err("Expected an http:// or https:// URL.".into());
                }
                f.url = Some(u)
            }
            "--ttl" if create || issue => f.ttl = Some(ttl(val()?)?),
            "--json" if inline.is_none() && (create || issue || action == "list") => f.json = true,
            "--token-only" if inline.is_none() && issue => f.token = true,
            _ if !raw.starts_with('-')
                && matches!(action, "approve" | "revoke")
                && f.id.is_none()
                && !raw.trim().is_empty() =>
            {
                f.id = Some(raw.trim().into())
            }
            _ => return Err(format!("Unexpected auth argument {raw}.").into()),
        }
    }
    if f.scopes.is_empty() {
        f.scopes = auth::SCOPES.iter().map(|s| s.to_string()).collect()
    }
    Ok(f)
}
/// The sessions the running server holds a WebSocket for. A server that cannot
/// say leaves every session listed as disconnected.
fn connected(dir: &Path) -> Vec<String> {
    let ask = || -> Result<Vec<String>> {
        // Dropping the lease revokes this command's session before the list is read.
        let lease = auth::cli_session(dir, &["access:read"])?;
        let reply = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout(Duration::from_secs(10))
            .build()
            .get(&format!("{}/api/auth/clients", lease.origin))
            .set("Authorization", &format!("Bearer {}", lease.token))
            .call()?;
        let clients: Vec<Value> = serde_json::from_reader(reply.into_reader())?;
        Ok(clients
            .iter()
            .filter(|v| v["connected"] == true)
            .filter_map(|v| v["sessionId"].as_str().map(str::to_owned))
            .collect())
    };
    ask().unwrap_or_else(|_| {
        eprintln!(
            "Could not ask the Appz Studio server which sessions are connected; listing every session as disconnected."
        );
        Vec::new()
    })
}
fn list(group: &str, db: &Connection, json_mode: bool, connected: &[String]) -> Result<String> {
    let mut lines = Vec::new();
    let value = match group {
        "pairing" => {
            let links = links(db)?;
            for l in &links {
                let v = &l.pair;
                lines.push(format!(
                    "{}{}\n  scopes: {}\n  created: {}\n  expires: {}",
                    l.id,
                    v["label"]
                        .as_str()
                        .map_or(String::new(), |s| format!(" ({s})")),
                    scopes(v),
                    string(v, "createdAt"),
                    string(v, "expiresAt")
                ))
            }
            if lines.is_empty() {
                lines.push("No active pairing credentials.".into())
            }
            json!(links.into_iter().map(|l| l.pair).collect::<Vec<_>>())
        }
        "session" => {
            let mut sessions = sessions(db)?;
            for v in &mut sessions {
                v["connected"] = connected
                    .iter()
                    .any(|id| v["sessionId"] == id.as_str())
                    .into();
            }
            for v in &sessions {
                lines.push(format!("{}{}\n  scopes: {}\n  method: {}\n  subject: {}\n  client: {}\n  issued: {}\n  last connected: {}\n  expires: {}",string(v,"sessionId"),if v["connected"]==true{" connected"}else{""},scopes(v),string(v,"method"),string(v,"subject"),describe(&v["client"]),string(v,"issuedAt"),v["lastConnectedAt"].as_str().unwrap_or("never"),string(v,"expiresAt")))
            }
            if lines.is_empty() {
                lines.push("No active sessions.".into())
            }
            json!(sessions)
        }
        "connect-device" => {
            let waiting: Vec<_> = links(db)?.into_iter().filter_map(|l| l.request).collect();
            let devices = trusted(db)?;
            let mut w = vec![
                if waiting.is_empty() {
                    "No devices are waiting for approval."
                } else {
                    "Waiting for approval:"
                }
                .to_owned(),
            ];
            for d in &waiting {
                w.push(format!(
                    "  {}  {}",
                    string(d, "verificationCode"),
                    describe(&d["client"])
                ))
            }
            lines.push(w.join("\n"));
            let mut d = vec![
                if devices.is_empty() {
                    "No trusted T3 Connect devices."
                } else {
                    "Trusted:"
                }
                .to_owned(),
            ];
            for v in &devices {
                d.push(format!(
                    "  {}  {}  since {}",
                    string(v, "verificationCode"),
                    describe(&v["client"]),
                    string(v, "approvedAt")
                ))
            }
            lines.push(d.join("\n"));
            json!({"waiting":waiting,"trusted":devices})
        }
        _ => return Err("Unknown auth group.".into()),
    };
    Ok(if json_mode {
        serde_json::to_string_pretty(&value)?
    } else {
        lines.join("\n\n")
    })
}
fn run(group: &str, action: &str, f: Options) -> Result<String> {
    let mut dir = policy_cli::state_directory(f.base.as_deref());
    if f.dev.is_some() {
        dir.set_file_name("dev");
    }
    let owner = serve::ownership(&dir);
    if owner.is_ok() {
        serve::bootstrap(&dir)?;
    } else if !dir.join("statev2.sqlite").is_file() {
        return Err("Could not open auth state.".into());
    }
    let mut db = Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?;
    db.busy_timeout(Duration::from_secs(3))?;
    if action == "list" {
        // Only a running server knows which sessions hold a WebSocket.
        let open = if group == "session" && owner.is_err() {
            connected(&dir)
        } else {
            Vec::new()
        };
        return list(group, &db, f.json, &open);
    }
    if (group, action) == ("pairing", "create") {
        if policy_cli::installed_policy()?.is_some_and(|(_, p)| {
            p["limits"]["clients"]
                .as_array()
                .is_some_and(|a| !a.iter().any(|s| s == "remote"))
        }) {
            return Err("Managed policy disallows pairing remote clients.".into());
        }
        let (credential, exp) = auth::issue_code(
            &dir,
            &f.scopes,
            "one-time-token",
            f.label.as_deref(),
            f.ttl.unwrap_or(300_000),
        )?;
        let id: String = db.query_row(
            "SELECT id FROM auth_pairing_links WHERE credential=?",
            [&credential],
            |r| r.get(0),
        )?;
        let mut v = json!({"id":id,"credential":credential,"scopes":f.scopes,"expiresAt":exp});
        if let Some(s) = f.label {
            v["label"] = json!(s)
        }
        let mut output = format!("Issued client pairing token {id}.\nToken: {credential}");
        if let Some(u) = f.url {
            let mut u = u.join("/pair")?;
            u.set_fragment(Some(&format!("token={credential}")));
            output += &format!("\nPair URL: {u}");
            v["pairUrl"] = json!(u.as_str())
        }
        return Ok(if f.json {
            serde_json::to_string_pretty(&v)?
        } else {
            format!("{output}\nExpires at: {exp}")
        });
    }
    if (group, action) == ("session", "issue") {
        let v = auth::Authority::issue_public(
            &dir,
            f.subject.as_deref().unwrap_or("cli-issued-session"),
            f.label.as_deref(),
            &f.scopes,
            f.ttl.unwrap_or(30 * 86_400_000),
        )?;
        return Ok(if f.token {
            string(&v, "token").into()
        } else if f.json {
            serde_json::to_string_pretty(&v)?
        } else {
            format!(
                "Issued bearer access token {}.\nScopes: {}\nToken: {}\nSubject: {}\nClient: {}\nExpires at: {}",
                string(&v, "sessionId"),
                scopes(&v),
                string(&v, "token"),
                string(&v, "subject"),
                describe(&v["client"]),
                string(&v, "expiresAt")
            )
        });
    }
    let id =
        f.id.as_deref()
            .ok_or("An identifier or device code is required.")?;
    let (path, payload, success, failure) = match (group, action) {
        ("session", "revoke") => (
            SESSION_REVOKE,
            json!({"sessionId":id}),
            format!("Revoked session {id}."),
            format!("No active session found for {id}."),
        ),
        ("pairing", "revoke") => (
            PAIR_REVOKE,
            json!({"id":id}),
            format!("Revoked pairing credential {id}."),
            format!("No active pairing credential found for {id}."),
        ),
        ("connect-device", "approve") => {
            let matches: Vec<_> = links(&db)?
                .into_iter()
                .filter(|l| {
                    l.key
                        .as_ref()
                        .is_some_and(|s| normalized(&code(s)) == normalized(id))
                })
                .collect();
            let failure = format!("No device waiting for approval shows {id}.");
            if matches.len() != 1 {
                return Ok(failure);
            }
            (
                DEVICE_APPROVE,
                json!({"pairingLinkId":matches[0].id}),
                format!("Approved {id}. The device connects on its next try."),
                failure,
            )
        }
        ("connect-device", "revoke") => {
            let matches: Vec<_> = trusted(&db)?
                .into_iter()
                .filter(|v| normalized(string(v, "verificationCode")) == normalized(id))
                .collect();
            if matches.len() > 1 {
                return Ok(format!(
                    "More than one trusted device shows {id}; revoke it from a client."
                ));
            }
            let failure = format!("No trusted device shows {id}.");
            let Some(v) = matches.first() else {
                return Ok(failure);
            };
            (
                DEVICE_REVOKE,
                json!({"proofKeyThumbprint":v["proofKeyThumbprint"]}),
                format!(
                    "Revoked {id}. If approval for new devices is off, it can connect again on its own."
                ),
                failure,
            )
        }
        _ => return Err("Unknown auth command.".into()),
    };
    let result = if owner.is_ok() {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let v = change(&tx, path, &payload)?;
        tx.commit()?;
        v
    } else {
        remote(&dir, path, &payload)?
    };
    Ok(if result["revoked"] == true || result["approved"] == true {
        success
    } else {
        failure
    })
}
fn remote(dir: &Path, path: &str, data: &Value) -> Result<Value> {
    let session = auth::cli_session(dir, &["access:write"])?;
    let client = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(15))
        .build();
    let response = client
        .post(&format!("{}{path}", session.origin))
        .set("Authorization", &format!("Bearer {}", session.token))
        .set("Content-Type", "application/json")
        .send_bytes(&serde_json::to_vec(data)?)?;
    Ok(serde_json::from_str(&response.into_string()?)?)
}
pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "auth" {
        return None;
    }
    let run = || -> Result<String> {
        let group = args
            .get(1)
            .and_then(|s| s.to_str())
            .ok_or("Expected an auth command group.")?;
        let action = args
            .get(2)
            .and_then(|s| s.to_str())
            .ok_or("Expected an auth command.")?;
        if !matches!(
            (group, action),
            ("pairing", "create" | "revoke" | "list")
                | ("session", "issue" | "revoke" | "list")
                | ("connect-device", "approve" | "revoke" | "list")
        ) {
            return Err("Unknown auth command.".into());
        }
        run(group, action, parse(group, action, &args[3..])?)
    };
    Some(match run() {
        Ok(s) => {
            println!("{s}\n");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    })
}
