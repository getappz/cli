use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use rusqlite::{OpenFlags, OptionalExtension, params};
use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::sync::{Mutex, MutexGuard, PoisonError};

pub(super) mod connect_exchange;

pub(crate) const SCOPES: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
];
const COOKIE: &str = "browser-session-cookie";
pub(super) const BROWSER_SESSION_MS: i64 = 30 * 86_400_000;
const CODE: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
pub(super) fn millis() -> i64 {
    DateTime::<Utc>::from(SystemTime::now()).timestamp_millis()
}
fn iso(ms: i64) -> Result<String> {
    Ok(DateTime::from_timestamp_millis(ms)
        .ok_or("Invalid timestamp")?
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}
fn db(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_secs(10))?;
    db.set_prepared_statement_cache_capacity(100);
    let _ = db.execute_batch(
        "PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -65536;
         PRAGMA mmap_size = 268435456;",
    );
    Ok(db)
}
pub(crate) fn valid_scope(s: &str) -> bool {
    SCOPES.contains(&s) || s == "relay:configure"
}
fn legacy(scopes: &[String]) -> Vec<&String> {
    scopes
        .iter()
        .filter(|s| {
            matches!(
                s.as_str(),
                "orchestration:read"
                    | "orchestration:operate"
                    | "terminal:operate"
                    | "access:read"
                    | "access:write"
                    | "relay:read"
                    | "relay:write"
            )
        })
        .collect()
}

pub(super) fn pair(args: &[OsString]) -> Result<()> {
    let mut base = env::var_os("T3CODE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::policy_cli::home().join(".appz"));
    let mut scopes = Vec::<String>::new();
    let mut label = String::from("t3 pair");
    let mut ttl = 300_000;
    let mut tailscale = false;
    let mut serve_port = super::tailscale::DEFAULT_SERVE_PORT;
    let mut args = args.iter().peekable();
    while let Some(option) = args.next() {
        let raw = option.to_str().ok_or("Invalid pairing option")?;
        let (flag, inline) = raw
            .split_once('=')
            .map_or((raw, None), |(k, v)| (k, Some(v)));
        if matches!(flag, "--tailscale" | "--no-tailscale") {
            tailscale = super::boolean_flag(flag, "--no-tailscale", inline, &mut args)?;
            continue;
        }
        let val = inline
            .or_else(|| args.next()?.to_str())
            .ok_or("Missing pairing option value")?;
        match flag {
            "--base-dir" => base = val.into(),
            "--scope" if valid_scope(val) => {
                if !scopes.iter().any(|s| s == val) {
                    scopes.push(val.to_owned());
                }
            }
            "--label" => label = val.into(),
            "--tailscale-serve-port" => serve_port = super::parse_port(val)?,
            "--ttl" => {
                let n = val
                    .find(|c: char| !c.is_ascii_digit())
                    .ok_or("TTL requires a unit")?;
                let unit = match val[n..].trim() {
                    "ms" | "milliseconds" => 1,
                    "s" | "seconds" => 1000,
                    "m" | "minutes" => 60_000,
                    "h" | "hours" => 3_600_000,
                    "d" | "days" => 86_400_000,
                    _ => return Err("Invalid TTL unit".into()),
                };
                ttl = val[..n]
                    .parse::<i64>()?
                    .checked_mul(unit)
                    .filter(|&n| n > 0)
                    .ok_or("Invalid TTL")?;
            }
            _ => return Err(format!("Unsupported pairing option: {flag}").into()),
        }
    }
    let policy = crate::policy_cli::installed_policy()?;
    // Serve stays on after this command exits, so refuse before turning it on.
    if tailscale
        && let Some((_, policy)) = &policy
        && let Some(refusal) = super::tailscale::server::refuse_serve(policy)
    {
        return Err(refusal.into());
    }
    if policy.is_some() {
        return Err("Pairing under managed policy is unavailable".into());
    }
    let dir = base.join("userdata");
    let origin = local_origin(&dir)?;
    if scopes.is_empty() {
        scopes.extend(SCOPES.iter().map(|s| s.to_string()));
    }
    // Serve is set up before the code is minted, so a failure leaves no unused link.
    let (tailnet, mut notes) = if tailscale {
        let (base, notes) = super::tailscale::pair::pairing_base(&dir, serve_port)
            .map_err(|refusal| refusal.to_string())?;
        (Some(base), notes)
    } else {
        (None, Vec::new())
    };
    let (code, exp) = issue_code(&dir, &scopes, "one-time-token", Some(&label), ttl)?;
    let pairing_url = match (tailnet, super::share::url(&dir)) {
        (Some(base), _) => format!("{}/pair#token={code}", base.trim_end_matches('/')),
        (None, Some(tunnel)) => super::share::hosted_link(&tunnel, &code)?,
        (None, None) => {
            notes.push("This URL is only reachable from this machine. To reach it from your other devices, run `t3 up`, or re-run with --tailscale.".into());
            format!("{origin}/pair#token={code}")
        }
    };
    let app_link = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("pairingUrl", &pairing_url)
        .finish();
    print_qr(&pairing_url)?;
    println!(
        "\nPairing URL: {pairing_url}\nApp link: t3code://pair?{app_link}\nToken: {code}\nExpires: {exp}"
    );
    for note in notes {
        println!("\nNote: {note}");
    }
    Ok(())
}

fn print_qr(text: &str) -> Result<()> {
    let qr = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium)?;
    for y in (-2..qr.size() + 2).step_by(2) {
        let row: String = (-2..qr.size() + 2)
            .map(|x| match (qr.get_module(x, y), qr.get_module(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            })
            .collect();
        println!("{row}");
    }
    Ok(())
}

pub(super) fn print_share_link(dir: &Path, tunnel: &str) -> Result<()> {
    let scopes: Vec<_> = SCOPES.iter().map(|scope| scope.to_string()).collect();
    let (code, expires) = issue_code(dir, &scopes, "one-time-token", Some("serve --share"), 300_000)?;
    let link = super::share::hosted_link(tunnel, &code)?;
    print_qr(&link)?;
    println!(
        "\nPairing link: {link}\nExpires: {expires}\nA new address can take a minute to start working.\nAnyone with this link can control this computer until it is used.\nFor another device, run `appz-code serve --share` again. Ctrl+C in the sharing window stops it."
    );
    Ok(())
}

pub(crate) fn issue_code(
    dir: &Path,
    scopes: &[String],
    subject: &str,
    label: Option<&str>,
    ttl: i64,
) -> Result<(String, String)> {
    let mut random = [0; 12];
    getrandom::fill(&mut random).map_err(|e| e.to_string())?;
    let code: String = random
        .iter()
        .map(|b| char::from(CODE[(b & 31) as usize]))
        .collect();
    let now = millis();
    let exp = iso(now.checked_add(ttl).ok_or("Invalid TTL")?)?;
    db(&dir.join("statev2.sqlite"))?.execute("INSERT INTO auth_pairing_links(id,credential,method,scopes,subject,label,requires_connect_approval,created_at,expires_at) VALUES (?1,?2,'one-time-token',?3,?7,?4,0,?5,?6)",params![Uuid::new_v4().to_string(),code,serde_json::to_string(&scopes)?,label,iso(now)?,exp,subject])?;
    Ok((code, exp))
}
pub(crate) fn issue_connect_code(
    tx: &rusqlite::Transaction<'_>,
    thumbprint: &str,
    require_approval: bool,
) -> Result<(String, String)> {
    let now = millis();
    let timestamp = iso(now)?;
    let approved: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM auth_connect_devices WHERE proof_key_thumbprint=?1)",
        [thumbprint],
        |row| row.get(0),
    )?;
    let pending = require_approval && !approved;
    if pending && let Some(existing) = tx.query_row(
        "SELECT credential,expires_at FROM auth_pairing_links
         WHERE proof_key_thumbprint=?1 AND subject='cloud-connect' AND requires_connect_approval=1
         AND consumed_at IS NULL AND revoked_at IS NULL AND expires_at>?2
         ORDER BY created_at DESC LIMIT 1",
        params![thumbprint, timestamp],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()? {
        return Ok(existing);
    }
    let mut random = [0; 12];
    getrandom::fill(&mut random).map_err(|error| error.to_string())?;
    let code: String = random.iter().map(|byte| char::from(CODE[(byte & 31) as usize])).collect();
    let expires = iso(now + if pending { 600_000 } else { 120_000 })?;
    tx.execute(
        "INSERT INTO auth_pairing_links(id,credential,method,scopes,subject,label,requires_connect_approval,
         created_at,expires_at,proof_key_thumbprint)
         VALUES (?1,?2,'one-time-token',?3,'cloud-connect','T3 Connect',?4,?5,?6,?7)",
        params![Uuid::new_v4().to_string(),code,serde_json::to_string(SCOPES)?,pending,timestamp,expires,thumbprint],
    )?;
    Ok((code, expires))
}

pub(super) fn startup_url(dir: &Path, origin: &str) -> Result<String> {
    let scopes = SCOPES
        .iter()
        .copied()
        .chain(["relay:configure"])
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let (code, _) = issue_code(dir, &scopes, "administrative-bootstrap", None, 300_000)?;
    Ok(format!("{origin}/pair#token={code}"))
}
pub(super) fn local_origin(dir: &Path) -> Result<String> {
    let owner = Connection::open_with_flags(
        dir.join("server-owner.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    owner.busy_timeout(Duration::ZERO)?;
    match owner.query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
        r.get::<_, i64>(0)
    }) {
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {}
        _ => return Err("No active standalone server owns this environment".into()),
    }
    let state: Value = serde_json::from_slice(&fs::read(dir.join("server-runtime.json"))?)?;
    let origin = state["origin"].as_str().ok_or("Missing server address")?;
    let target = origin
        .strip_prefix("http://")
        .ok_or("Expected local HTTP server")?;
    let addr: SocketAddr = if let Some(port) = target.strip_prefix("localhost:") {
        SocketAddr::from(([127, 0, 0, 1], port.parse()?))
    } else {
        target.parse()?
    };
    if !addr.ip().is_loopback()
        || state.get("nativeLocalPairing").is_some_and(|v| v != true)
        || !state["host"].as_str().is_some_and(|h| {
            h == "localhost"
                || h.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
    {
        return Err("Standalone pairing requires a loopback server".into());
    }
    let mut socket = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    write!(
        socket,
        "GET /.well-known/t3/environment HTTP/1.1\r\nHost: {target}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    socket.take(65536).read_to_string(&mut response)?;
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .ok_or("Missing environment descriptor")?;
    let descriptor: Value = serde_json::from_str(body)?;
    if !headers.starts_with("HTTP/1.1 200 ")
        || descriptor["orchestrationProtocolVersion"] != 2
        || descriptor["environmentId"].as_str()
            != Some(fs::read_to_string(dir.join("environment-id"))?.trim())
    {
        return Err("Running server does not match this environment".into());
    }
    Ok(origin.to_owned())
}

pub(crate) struct CliSession {
    pub origin: String,
    pub token: String,
    id: String,
    database: PathBuf,
}
impl Drop for CliSession {
    fn drop(&mut self) {
        if let Ok(db) = db(&self.database) {
            let _=db.execute("UPDATE auth_sessions SET revoked_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE session_id=?1 AND subject IN ('cli','mcp-client') AND revoked_at IS NULL",[&self.id]);
            let _ = db.execute("DELETE FROM native_agent_mcp_sessions WHERE session_id=?1", [&self.id]);
        }
    }
}
pub(crate) fn cli_session(dir: &Path, scopes: &[&str]) -> Result<CliSession> {
    local_session(dir, scopes, None, "t3 cli")
}
/// `access` is `full-access` or `read-only`. The expiry bounds what a killed command leaves behind.
pub(crate) fn mcp_session(dir: &Path, label: &str, access: &str, ttl: i64) -> Result<CliSession> {
    let scopes = crate::environment_cli::access(access).ok_or("Invalid MCP access level")?;
    local_session(dir, &scopes, Some((access, ttl)), label)
}
pub(crate) fn agent_mcp_session(dir: &Path, run: &str) -> Result<CliSession> {
    let conn = db(&dir.join("statev2.sqlite"))?;
    let (thread, mode): (String, String) = conn.query_row(
        "SELECT thread_id,mode FROM native_provider_jobs WHERE run_id=?1 AND state='running'",
        [run], |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let session = mcp_session(dir, "T3 agent tools", &mode, crate::mcp_client::LONG_LEASE)?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS native_agent_mcp_sessions(
        session_id TEXT PRIMARY KEY,thread_id TEXT NOT NULL,run_id TEXT NOT NULL)")?;
    conn.execute("INSERT INTO native_agent_mcp_sessions(session_id,thread_id,run_id) VALUES(?1,?2,?3)",
        params![session.id, thread, run])?;
    Ok(session)
}
fn local_session(
    dir: &Path,
    scopes: &[&str],
    mcp: Option<(&str, i64)>,
    label: &str,
) -> Result<CliSession> {
    if !scopes.iter().all(|s| valid_scope(s)) || crate::policy_cli::installed_policy()?.is_some() {
        return Err("Invalid local CLI authorization".into());
    }
    let origin = local_origin(dir)?;
    let auth = Authority::new(dir, String::new(), origin.clone())?;
    let id = Uuid::new_v4().to_string();
    let now = millis();
    let (subject, device, ttl) = match mcp {
        Some((_, ttl)) => ("mcp-client", "bot", ttl),
        None => ("cli", "unknown", 120_000),
    };
    let exp = now + ttl;
    db(&auth.path)?.execute("INSERT INTO auth_sessions(session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at) VALUES (?1,?2,?3,'bearer-access-token',?4,?5,?6,?7)",params![id,subject,serde_json::to_string(scopes)?,label,device,iso(now)?,iso(exp)?])?;
    let mut claims = json!({"v":1,"kind":"session","sid":id,"sub":subject,"scopes":scopes,"method":"bearer-access-token","iat":now,"exp":exp});
    if let Some((access, _)) = mcp {
        claims["rtc"] = access.into();
    }
    let token = auth.sign(&claims);
    Ok(CliSession {
        origin,
        token,
        id,
        database: auth.path,
    })
}

pub(crate) struct Authority {
    pub(crate) workflows: crate::workflow_host::Host,
    pub(super) thread_find: super::thread_find::Finder,
    pub(super) activity: super::activity::Activity,
    pub(super) codex_install: Arc<crate::codex_install::managed::Manager>,
    pub(super) codex_signin: Arc<crate::codex_managed::signin::SignIn>,
    pub(super) grok_signin: Arc<crate::provider_run::cursor::signin::SignIn>,
    pub(super) acp_signin: Arc<super::acp_registry::signin::SignIn>,
    pub(super) source_control_discovery: super::desktop_providers::SourceControlDiscovery,
    pub(super) git_refs: super::git_vcs::RefCache,
    pub(super) workspace_heads: crate::project_cli::WorkspaceHeads,
    pub(super) terminals: super::terminal::Manager,
    pub(super) mcp_uploads: super::attachments::McpUploads,
    pub(crate) html_preview_themes: super::html_preview_theme::Viewers,
    pub(crate) tool_exposure: crate::mcp_server::tool_search::Loaded,
    pub(super) previews: Arc<super::preview_sessions::Sessions>,
    path: PathBuf,
    state_reads: Mutex<Option<Connection>>,
    /// The sidebar every socket shares; it closes with the last one that reads it.
    shell: Mutex<std::sync::Weak<Mutex<super::shell::Feed>>>,
    commits: super::shell::Commits,
    key: [u8; 32],
    pub cookie: String,
    pub origin: String,
    /// The session of each open WebSocket.
    sockets: Mutex<Vec<String>>,
}
/// Counts one WebSocket as open until dropped.
pub(super) struct OpenSocket {
    authority: Arc<Authority>,
    session: String,
}
impl Drop for OpenSocket {
    fn drop(&mut self) {
        let mut sockets = self.authority.sockets();
        if let Some(at) = sockets.iter().position(|s| *s == self.session) {
            sockets.swap_remove(at);
        }
    }
}
pub(crate) struct McpPrincipal {
    pub peer_link: bool,
    /// Schedule edits can use narrower modes on a full-access link.
    pub schedule_write: bool,
    pub plan_only: bool,
    /// When a peer link now ends, for the linking side to record.
    pub link_expires_at: Option<String>,
    pub session_id: String,
    pub thread_id: Option<String>,
    pub scopes: Vec<String>,
    pub runtime_mode_ceiling: String,
}
impl Authority {
    pub fn new(dir: &Path, cookie: String, origin: String) -> Result<Self> {
        let secrets = dir.join("secrets");
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&secrets)?;
        let key_path = secrets.join("server-signing-key.bin");
        if !key_path.try_exists()? {
            let mut key = [0; 32];
            getrandom::fill(&mut key).map_err(|e| e.to_string())?;
            let mut f = tempfile::NamedTempFile::new_in(&secrets)?;
            f.write_all(&key)?;
            f.as_file().sync_all()?;
            if let Err(e) = f.persist_noclobber(&key_path)
                && e.error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e.into());
            }
        }
        Ok(Self {
            path: dir.join("statev2.sqlite"),
            workflows: Default::default(),
            thread_find: Default::default(),
            state_reads: Mutex::default(),
            shell: Mutex::default(),
            commits: Default::default(),
            key: fs::read(key_path)?
                .try_into()
                .map_err(|_| "Invalid server signing key")?,
            cookie,
            origin,
            sockets: Mutex::default(),
            activity: Default::default(),
            codex_install: Default::default(),
            codex_signin: Default::default(),
            grok_signin: Default::default(),
            acp_signin: Default::default(),
            source_control_discovery: Default::default(),
            git_refs: Default::default(),
            workspace_heads: Default::default(),
            terminals: super::terminal::Manager::new(dir),
            mcp_uploads: Default::default(),
            html_preview_themes: Default::default(),
            tool_exposure: Default::default(),
            previews: Arc::new(super::preview_sessions::Sessions::new(dir)),
        })
    }
    pub(super) fn shell_feed(&self) -> Arc<Mutex<super::shell::Feed>> {
        let mut shared = self.shell.lock().unwrap_or_else(PoisonError::into_inner);
        shared.upgrade().unwrap_or_else(|| {
            let feed = Arc::default();
            *shared = Arc::downgrade(&feed);
            feed
        })
    }
    pub(super) fn database_commits(&self) -> tokio::sync::watch::Receiver<std::time::Instant> {
        super::shell::commits(&self.commits, self.dir())
    }
    fn sockets(&self) -> MutexGuard<'_, Vec<String>> {
        self.sockets.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub(super) fn open_socket(self: &Arc<Self>, session: &str) -> OpenSocket {
        self.sockets().push(session.to_owned());
        OpenSocket {
            authority: self.clone(),
            session: session.to_owned(),
        }
    }
    /// Live sessions, saying which hold a WebSocket and which one is asking.
    pub(super) fn clients(&self, current: &str) -> Result<Value> {
        let mut sessions =
            crate::auth_cli::sessions(&db(&self.path)?).map_err(|e| e.to_string())?;
        let open = self.sockets();
        for session in &mut sessions {
            let id = session["sessionId"].as_str().unwrap_or_default().to_owned();
            session["connected"] = open.contains(&id).into();
            session["current"] = (id == current).into();
            // `scopes` is what older clients read; `permissions` is the full grant.
            let granted: Vec<String> = serde_json::from_value(session["scopes"].take())?;
            session["scopes"] = json!(legacy(&granted));
            session["permissions"] = json!(granted);
        }
        Ok(sessions.into())
    }
    pub(super) fn access_snapshot(&self, current: &str) -> Result<Value> {
        let db = db(&self.path)?;
        let mut links = crate::auth_cli::pairing_links(&db).map_err(|e| e.to_string())?;
        for link in &mut links {
            let granted: Vec<String> = serde_json::from_value(link["scopes"].take())?;
            link["scopes"] = json!(legacy(&granted));
            link["permissions"] = json!(granted);
        }
        Ok(json!({
            "pairingLinks": links,
            "clientSessions": self.clients(current)?,
            "connectDevices": crate::auth_cli::trusted(&db).map_err(|e| e.to_string())?,
        }))
    }
    pub(crate) fn peer_registration(&self, name: &str) -> String {
        self.sign(&json!({"kind":"peer-client","name":name,"origin":self.origin}))
    }
    pub(crate) fn peer_client_name(&self, id: &str) -> Result<String> {
        let v = self.oauth_client(id, "peer-client")?;
        Ok(v["name"].as_str().ok_or("Invalid client name")?.to_string())
    }
    pub(crate) fn oauth_client(&self, id: &str, kind: &str) -> Result<Value> {
        let (payload, sig) = id.split_once('.').ok_or("Invalid OAuth client")?;
        if id.len() > 10_240 {
            return Err("Invalid OAuth client".into());
        }
        let mut h = self.mac();
        h.update(payload.as_bytes());
        h.verify_slice(&B64.decode(sig)?)?;
        let v: Value = serde_json::from_slice(&B64.decode(payload)?)?;
        if v["kind"] != kind || v["origin"] != self.origin {
            return Err("Unknown OAuth client".into());
        }
        Ok(v)
    }
    pub(crate) fn oauth_token(
        &self,
        tx: &rusqlite::Transaction<'_>,
        name: &str,
        level: &str,
        scopes: &[&str],
        peer: bool,
    ) -> Result<Value> {
        let sid = Uuid::new_v4().to_string();
        let now = millis();
        let ttl = 30 * 86_400_000;
        let exp = now + ttl;
        let mut claims = json!({"v":1,"kind":"session","sid":sid,"sub":"mcp-client","scopes":scopes,"method":"bearer-access-token","iat":now,"exp":exp});
        claims[if peer { "plk" } else { "mcp" }] = json!(1);
        if level != "read-only" {
            claims["rtc"] = json!(level)
        }
        tx.execute("INSERT INTO auth_sessions(session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at) VALUES(?1,'mcp-client',?2,'bearer-access-token',?3,'bot',?4,?5)",params![sid,serde_json::to_string(scopes)?,name,iso(now)?,iso(exp)?])?;
        Ok(
            json!({"access_token":self.sign(&claims),"token_type":"Bearer","expires_in":ttl/1000,"scope":scopes.join(" ")}),
        )
    }
    pub(crate) fn revoke_oauth_client(&self, token: &str) -> Result<()> {
        if let Ok(v) = self.verify_claims(token, "session", true) {
            if (v["plk"] == 1 || v["mcp"] == 1) && v["sub"] == "mcp-client" {
                db(&self.path)?.execute("UPDATE auth_sessions SET revoked_at=? WHERE session_id=? AND subject='mcp-client' AND revoked_at IS NULL",params![iso(millis())?,v["sid"].as_str()])?;
            }
        }
        Ok(())
    }
    fn mac(&self) -> Hmac<Sha256> {
        Hmac::new_from_slice(&self.key).expect("valid HMAC key")
    }
    pub(crate) fn issue_public(
        dir: &Path,
        subject: &str,
        label: Option<&str>,
        scopes: &[String],
        ttl: i64,
    ) -> Result<Value> {
        let a = Self::new(dir, String::new(), String::new())?;
        let id = Uuid::new_v4().to_string();
        let now = millis();
        let exp = now.checked_add(ttl).ok_or("Invalid TTL")?;
        let expires = iso(exp)?;
        let token=a.sign(&json!({"v":1,"kind":"session","sid":id,"sub":subject,"scopes":scopes,"method":"bearer-access-token","iat":now,"exp":exp}));
        db(&a.path)?.execute("INSERT INTO auth_sessions(session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at) VALUES (?1,?2,?3,'bearer-access-token',?4,'bot',?5,?6)",params![id,subject,serde_json::to_string(scopes)?,label,iso(now)?,expires])?;
        let mut client = json!({"deviceType":"bot"});
        if let Some(label) = label {
            client["label"] = json!(label)
        }
        Ok(
            json!({"sessionId":id,"token":token,"method":"bearer-access-token","scopes":scopes,"subject":subject,"client":client,"expiresAt":expires}),
        )
    }
    pub(super) fn manage_access(
        &self,
        token: &str,
        path: &str,
        payload: &Value,
    ) -> std::result::Result<Value, StatusCode> {
        let mut conn = db(&self.path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let scopes = self
            .bearer_grants(&tx, token)
            .map_err(|_| StatusCode::UNAUTHORIZED)?;
        if !scopes.iter().any(|s| s == "access:write") {
            return Err(StatusCode::FORBIDDEN);
        }
        let result =
            crate::auth_cli::change(&tx, path, payload).map_err(|_| StatusCode::BAD_REQUEST)?;
        tx.commit().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(result)
    }
    pub(crate) fn sign(&self, claims: &Value) -> String {
        let payload = B64.encode(claims.to_string());
        let mut mac = self.mac();
        mac.update(payload.as_bytes());
        format!("{payload}.{}", B64.encode(mac.finalize().into_bytes()))
    }
    pub(super) fn verify(&self, token: &str, kind: &str) -> Result<Value> {
        let claims = self.verify_claims(token, kind, false)?;
        if claims.get("jkt").is_some() {
            return Err("Proof-bound credential requires DPoP".into());
        }
        Ok(claims)
    }
    fn verify_claims(&self, token: &str, kind: &str, mcp: bool) -> Result<Value> {
        let (payload, sig) = token.split_once('.').ok_or("Invalid token")?;
        let mut mac = self.mac();
        mac.update(payload.as_bytes());
        mac.verify_slice(&B64.decode(sig)?)
            .map_err(|_| "Invalid signature")?;
        let v: Value = serde_json::from_slice(&B64.decode(payload)?)?;
        let now = millis();
        let iat = v["iat"].as_i64().ok_or("Missing issue time")?;
        // A browser session and a peer link renew while used and their tokens are
        // never re-signed, so the session row holds their deadline, not the token.
        let row_holds_deadline = kind == "session" && (v["method"] == COOKIE || v["plk"] == 1);
        if v["v"] != 1
            || v["kind"] != kind
            || v["sid"].as_str().is_none()
            || iat > now
            || v["exp"]
                .as_i64()
                .is_none_or(|t| t <= iat || (!row_holds_deadline && t <= now))
            || (!mcp && v.get("rtc").is_some())
            || v.get("rnw").is_some()
            || (mcp && v.get("jkt").is_some())
            || v.get("plk").is_some_and(|p| !mcp || p.as_u64() != Some(1))
            || v.get("mcp").is_some_and(|p| !mcp || p.as_u64() != Some(1))
        {
            return Err("Invalid or unsupported credential".into());
        }
        Ok(v)
    }
    pub fn mcp_principal(&self, token: &str) -> Result<McpPrincipal> {
        self.principal(token, true)
    }
    /// A peer link's session whatever the setting, for routes that answer an off setting themselves.
    pub fn link_principal(&self, token: &str) -> Result<McpPrincipal> {
        self.principal(token, false)
    }
    fn principal(&self, token: &str, links_must_be_on: bool) -> Result<McpPrincipal> {
        let v = self.verify_claims(token, "session", true)?;
        let peer = v["plk"] == 1;
        let ceiling = v["rtc"].as_str().unwrap_or("read-only");
        let expected = crate::environment_cli::access(ceiling).ok_or("Invalid MCP access level")?;
        let sid = v["sid"].as_str().ok_or("Missing session id")?;
        let conn = db(&self.path)?;
        let has_agent_sessions: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='native_agent_mcp_sessions')",
            [], |row| row.get(0))?;
        let agent = if has_agent_sessions {
            conn.query_row("SELECT a.thread_id,j.mode,j.state FROM native_agent_mcp_sessions a
                LEFT JOIN native_provider_jobs j ON j.run_id=a.run_id AND j.thread_id=a.thread_id
                WHERE a.session_id=?1", [sid], |row| Ok((row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?, row.get::<_, Option<String>>(2)?))).optional()?
        } else { None };
        if let Some((_, mode, state)) = &agent
            && (mode.as_deref() != Some(ceiling) || state.as_deref() != Some("running"))
        {
            return Err("Agent run is no longer active".into());
        }
        if v["sub"] != "mcp-client"
            || v["method"] != "bearer-access-token"
            || (!peer && v["mcp"] != 1 && agent.is_none() && !matches!(ceiling, "full-access" | "read-only"))
            || v["scopes"] != json!(expected)
            || peer && links_must_be_on && !crate::environment_cli::enabled(self.dir())
        {
            return Err("Unsupported MCP credential".into());
        }
        let sid = v["sid"].as_str().unwrap();
        let (scopes,expires):(String,String)=db(&self.path)?.query_row("SELECT scopes,expires_at FROM auth_sessions WHERE session_id=?1 AND subject='mcp-client' AND method='bearer-access-token' AND proof_key_thumbprint IS NULL AND revoked_at IS NULL",[sid],|r|Ok((r.get(0)?,r.get(1)?)))?;
        let scopes: Vec<String> = serde_json::from_str(&scopes)?;
        if DateTime::parse_from_rfc3339(&expires)?.timestamp_millis() <= millis()
            || scopes != expected
        {
            return Err("Invalid MCP grant".into());
        }
        let mut link_expires_at = None;
        if peer {
            let mut session = json!({"sessionId":sid,"expiresAt":expires});
            self.renew(&mut session)?;
            link_expires_at = session["expiresAt"].as_str().map(str::to_owned);
        }
        Ok(McpPrincipal {
            peer_link: peer,
            schedule_write: (!peer || ceiling == "full-access")
                && scopes.iter().any(|scope| scope == "orchestration:operate"),
            plan_only: false,
            link_expires_at,
            session_id: sid.to_owned(),
            thread_id: agent.map(|(thread, _, _)| thread),
            scopes,
            runtime_mode_ceiling: ceiling.into(),
        })
    }
    pub fn dir(&self) -> &Path {
        self.path.parent().expect("database parent")
    }
    /// A deleted thread keeps no terminals or preview tabs.
    pub(crate) fn release_deleted_thread(&self, thread: &str) {
        let _ = self.terminals.rpc(
            "terminal.close",
            &json!({"threadId":thread,"deleteHistory":true}),
        );
        self.previews.close(thread, None);
    }
    pub(crate) fn close_idle_terminals(&self, thread: &str) {
        self.terminals.close_on_settle(thread);
    }
    pub(crate) fn preview_tabs(&self, thread: &str) -> Value {
        self.previews
            .call("preview.list", &json!({"threadId":thread}))
            .unwrap_or_default()
    }
    pub(crate) fn close_preview_tab(&self, thread: &str, tab: &str) {
        self.previews.close(thread, Some(tab));
    }
    /// The project a request is about: its thread's, the one it names, or its directory's.
    pub(super) fn project_of(&self, input: &Value) -> Option<String> {
        let db = db(&self.path).ok()?;
        let find = |sql: &str, key: &str| -> Option<String> {
            db.query_row(sql, [input[key].as_str()?], |row| row.get(0))
                .ok()
        };
        find(
            "SELECT project_id FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            "threadId",
        )
        .or_else(|| input["projectId"].as_str().map(str::to_owned))
        .or_else(|| {
            find(
                "SELECT project_id FROM projection_projects WHERE workspace_root=?1 AND deleted_at IS NULL",
                "cwd",
            )
        })
    }
    /// Whether `cwd` is a project's folder that pulls its default branch by itself.
    pub(super) fn auto_pull(&self, cwd: &str, settings: &serde_json::Value) -> bool {
        let Ok(db) = db(&self.path) else {
            return false;
        };
        db.query_row(
            "SELECT project_id, auto_pull FROM projection_projects WHERE workspace_root=?1 AND deleted_at IS NULL",
            [cwd],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
        )
        .is_ok_and(|(project, stored)| {
            crate::project_scripts::auto_pull(settings, &project, stored == Some(1))
        })
    }
    /// The thread's `enableAgentBrowserAccess`; its project's override wins.
    pub(crate) fn agent_browser_access(&self, thread: &str) -> std::result::Result<bool, String> {
        let settings = super::rpc_config::effective_saved_settings(self.dir());
        let project: Option<String> = db(&self.path)
            .map_err(|e| e.to_string())?
            .query_row(
                "SELECT project_id FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [thread],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let key = "enableAgentBrowserAccess";
        let overridden = project
            .and_then(|project| settings["projectSettingsOverrides"][project][key].as_bool());
        Ok(overridden.or_else(|| settings[key].as_bool()).unwrap_or(true))
    }
    pub fn redeem(
        &self,
        code: &str,
        previous: Option<&str>,
        agent: Option<&str>,
        ip: Option<&str>,
    ) -> Result<(Value, String)> {
        let code = code.trim().replace([' ', '-'], "").to_ascii_uppercase();
        if code.len() != 12 || !code.as_bytes().iter().all(|b| CODE.contains(b)) {
            return Err("Invalid credential".into());
        }
        let prior = previous
            .and_then(|t| self.session(t).ok())
            .and_then(|v| v["sessionId"].as_str().map(str::to_owned));
        let mut conn = db(&self.path)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = millis();
        let start = iso(now)?;
        let (allowed,subject,label):(String,String,Option<String>)=tx.query_row(
            "UPDATE auth_pairing_links SET consumed_at=?1 WHERE credential=?2 AND method='one-time-token'
             AND subject IN ('one-time-token','administrative-bootstrap') AND proof_key_thumbprint IS NULL AND requires_connect_approval=0
             AND julianday(expires_at)>julianday(?1) AND revoked_at IS NULL AND consumed_at IS NULL RETURNING scopes,subject,label",
             params![start,code],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        let scopes: Vec<String> = serde_json::from_str(&allowed)?;
        if !scopes.iter().all(|s| valid_scope(s)) {
            return Err("Unsupported scope".into());
        }
        let sid = Uuid::new_v4().to_string();
        let exp = now + BROWSER_SESSION_MS;
        let expires = iso(exp)?;
        if let Some(prior) = prior {
            tx.execute(
                "UPDATE auth_sessions SET revoked_at=?1 WHERE session_id=?2 AND revoked_at IS NULL",
                params![start, prior],
            )?;
        }
        tx.execute("INSERT INTO auth_sessions(session_id,subject,scopes,method,client_label,client_user_agent,client_device_type,issued_at,expires_at,client_ip_address)
            VALUES (?1,?2,?3,?4,?5,?6,'unknown',?7,?8,?9)",params![sid,subject,allowed,COOKIE,label,agent,start,expires,ip])?;
        let token=self.sign(&json!({"v":1,"kind":"session","sid":sid,"sub":subject,"scopes":scopes,"method":COOKIE,"iat":now,"exp":exp}));
        tx.commit()?;
        Ok((
            json!({"authenticated":true,"permissions":scopes,"scopes":legacy(&scopes),"expiresAt":expires,"sessionMethod":COOKIE}),
            token,
        ))
    }
    fn active(&self, sid: &str, subject: Option<&str>) -> Result<Value> {
        let (scopes, expires): (String, String) = self.session_row(
            "SELECT scopes,expires_at FROM auth_sessions WHERE session_id=?1 AND subject IN ('one-time-token','administrative-bootstrap') AND (?3 IS NULL OR subject=?3) AND method=?2 AND proof_key_thumbprint IS NULL AND revoked_at IS NULL",
            params![sid, COOKIE, subject],
        )?;
        let scopes: Vec<String> = serde_json::from_str(&scopes)?;
        if DateTime::parse_from_rfc3339(&expires)?.timestamp_millis() <= millis()
            || !scopes.iter().all(|s| valid_scope(s))
        {
            return Err("Invalid session".into());
        }
        Ok(
            json!({"authenticated":true,"permissions":scopes,"scopes":legacy(&scopes),"sessionId":sid,"expiresAt":expires,"sessionMethod":COOKIE}),
        )
    }
    fn active_bearer(&self, sid: &str, subject: Option<&str>) -> Result<Value> {
        let (raw, exp): (String, String) = self.session_row(
            "SELECT scopes,expires_at FROM auth_sessions WHERE session_id=?1 AND method='bearer-access-token' AND proof_key_thumbprint IS NULL AND revoked_at IS NULL AND (?2 IS NULL OR subject=?2) AND expires_at>?3",
            params![sid, subject, iso(millis())?],
        )?;
        let scopes: Vec<String> = serde_json::from_str(&raw)?;
        if !scopes.iter().all(|s| valid_scope(s)) {
            return Err("Invalid bearer scopes".into());
        }
        Ok(
            json!({"authenticated":true,"permissions":scopes,"scopes":legacy(&scopes),"sessionId":sid,"expiresAt":exp,"sessionMethod":"bearer-access-token"}),
        )
    }
    fn session_row(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<(String, String)> {
        // Reuse the connection, but read the current row on every authorization check.
        self.read_state(|db| {
            db.prepare_cached(sql)?.query_row(params, |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
        })
    }
    pub(super) fn read_state<T>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        let mut reader = self.state_reads.lock().unwrap_or_else(PoisonError::into_inner);
        if reader.is_none() {
            *reader = Some(db(&self.path)?);
        }
        Ok(read(reader.as_ref().unwrap())?)
    }
    pub fn bearer(&self, token: &str) -> Result<Value> {
        let v = self.verify(token, "session")?;
        if v["method"] != "bearer-access-token" {
            return Err("Invalid bearer method".into());
        }
        let grant = self.active_bearer(
            v["sid"].as_str().ok_or("Invalid session id")?,
            Some(v["sub"].as_str().ok_or("Invalid subject")?),
        )?;
        if grant["permissions"] != v["scopes"] {
            return Err("Session grant mismatch".into());
        }
        Ok(grant)
    }
    fn active_dpop(&self, sid: &str, thumbprint: Option<&str>) -> Result<Value> {
        let (raw, expires) = self.session_row(
            "SELECT scopes,expires_at FROM auth_sessions WHERE session_id=?1
             AND subject='cloud-connect' AND method=?2 AND proof_key_thumbprint IS NOT NULL
             AND revoked_at IS NULL AND (?3 IS NULL OR proof_key_thumbprint=?3) AND expires_at>?4",
            params![sid, connect_exchange::DPOP, thumbprint, iso(millis())?],
        )?;
        let scopes: Vec<String> = serde_json::from_str(&raw)?;
        if !scopes.iter().all(|scope| valid_scope(scope)) {
            return Err("Invalid DPoP scopes".into());
        }
        Ok(json!({
            "authenticated":true,"permissions":scopes,"scopes":legacy(&scopes),"sessionId":sid,
            "expiresAt":expires,"sessionMethod":connect_exchange::DPOP,
        }))
    }
    pub(super) fn dpop_session(
        &self,
        token: &str,
        proof: Option<&str>,
        method: &Method,
        url: Option<&url::Url>,
    ) -> std::result::Result<Value, &'static str> {
        let claims = self.verify_claims(token, "session", false).map_err(|_| "invalid_credential")?;
        let thumbprint = claims["jkt"].as_str().filter(|value| !value.is_empty()).ok_or("invalid_proof")?;
        if claims["method"] != connect_exchange::DPOP || claims["sub"] != "cloud-connect" {
            return Err("invalid_proof");
        }
        let sid = claims["sid"].as_str().ok_or("invalid_credential")?;
        let mut session = self.active_dpop(sid, Some(thumbprint)).map_err(|_| "invalid_credential")?;
        if session["permissions"] != claims["scopes"] {
            return Err("invalid_credential");
        }
        connect_exchange::consume_proof(self, proof, method, url, thumbprint, token)?;
        session["proofKeyThumbprint"] = thumbprint.into();
        Ok(session)
    }
    pub fn session(&self, token: &str) -> Result<Value> {
        let v = self.verify(token, "session")?;
        let mut session = self.active(
            v["sid"].as_str().unwrap(),
            Some(v["sub"].as_str().ok_or("Invalid browser subject")?),
        )?;
        if v["method"] != COOKIE || v["scopes"] != session["permissions"] {
            return Err("Session grant mismatch".into());
        }
        self.renew(&mut session)?;
        Ok(session)
    }
    /// A used browser session or peer link does not lapse: its deadline moves back
    /// out to the full window once it is a day short, so a busy one writes once a day.
    fn renew(&self, session: &mut Value) -> Result<()> {
        let expires = session["expiresAt"].as_str().ok_or("Invalid session")?;
        let renewed = millis() + BROWSER_SESSION_MS;
        if renewed - DateTime::parse_from_rfc3339(expires)?.timestamp_millis() < 86_400_000 {
            return Ok(());
        }
        let renewed = iso(renewed)?;
        match db(&self.path)?.execute(
            "UPDATE auth_sessions SET expires_at=?1 WHERE session_id=?2 AND revoked_at IS NULL",
            params![renewed, session["sessionId"].as_str()],
        ) {
            // A revoke landed after the check.
            Ok(0) => return Err("Session ended".into()),
            Ok(_) => session["expiresAt"] = renewed.into(),
            // Still valid until its current deadline; a later use renews it.
            Err(_) => {}
        }
        Ok(())
    }
    fn bearer_grants(&self, conn: &Connection, token: &str) -> Result<Vec<String>> {
        let v = self.verify(token, "session")?;
        if v["method"] != "bearer-access-token" {
            return Err("Invalid CLI session".into());
        }
        let id = v["sid"].as_str().unwrap();
        let (scopes,expires):(String,String)=conn.query_row("SELECT scopes,expires_at FROM auth_sessions WHERE session_id=?1 AND subject=?2 AND method='bearer-access-token' AND proof_key_thumbprint IS NULL AND revoked_at IS NULL",params![id,v["sub"].as_str().ok_or("Missing subject")?],|r|Ok((r.get(0)?,r.get(1)?)))?;
        let scopes: Vec<String> = serde_json::from_str(&scopes)?;
        if DateTime::parse_from_rfc3339(&expires)?.timestamp_millis() <= millis()
            || !scopes.iter().all(|s| valid_scope(s))
            || v["scopes"] != json!(scopes)
        {
            return Err("Invalid CLI grant".into());
        }
        Ok(scopes)
    }
    /// `vcs.listRefs`, sharing the cache the browser's calls use.
    pub(crate) fn list_refs(&self, payload: &Value) -> std::result::Result<Value, Value> {
        super::git_vcs::handle("vcs.listRefs", payload, &self.git_refs)
    }
    pub fn mutate_project(
        &self,
        token: &str,
        payload: &Value,
    ) -> std::result::Result<Value, StatusCode> {
        let mut db = db(&self.path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let grants = self
            .bearer_grants(&tx, token)
            .map_err(|_| StatusCode::UNAUTHORIZED)?;
        if !grants.iter().any(|s| s == "orchestration:operate") {
            return Err(StatusCode::FORBIDDEN);
        }
        let (project, settings, deleted) =
            crate::project_cli::apply(&tx, payload).map_err(|_| StatusCode::BAD_REQUEST)?;
        tx.commit().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        deleted.clear(self.dir(), |thread| self.release_deleted_thread(thread));
        let id = payload["projectId"].as_str().unwrap_or_default();
        super::save_project_settings(self.dir(), id, settings)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if payload["type"] == "project.delete" {
            super::project_clones::discard(self.dir(), id);
        }
        Ok(project)
    }
    pub fn authorize_read(&self, token: &str) -> std::result::Result<(), StatusCode> {
        let db = db(&self.path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let tx = db
            .unchecked_transaction()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let grants = self
            .bearer_grants(&tx, token)
            .map_err(|_| StatusCode::UNAUTHORIZED)?;
        if !grants
            .iter()
            .any(|s| s == "orchestration:read" || s == "orchestration:operate")
        {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(())
    }
    pub fn design_request(
        &self,
        token: &str,
        payload: &Value,
        turn: bool,
    ) -> std::result::Result<Value, (StatusCode, String)> {
        let internal = |_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not access server state".into(),
            )
        };
        let denied = || (StatusCode::FORBIDDEN, "Missing required permission".into());
        let unauthorized = |_| (StatusCode::UNAUTHORIZED, "Invalid session".into());
        let mut conn = db(&self.path).map_err(internal)?;
        if turn {
            let granted = || {
                self.bearer_grants(&conn, token)
                    .map(|grants| grants.iter().any(|g| g == "orchestration:operate"))
            };
            if !granted().map_err(unauthorized)? {
                return Err(denied());
            }
            if payload["type"] != "message.dispatch" || payload["design"] != true {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Expected a design message dispatch".into(),
                ));
            }
            return crate::provider_jobs::dispatch_browser_command(self.dir(), payload, || {
                granted().unwrap_or(false)
            })
            .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()));
        }
        let behavior = if payload["action"] == "status" {
            rusqlite::TransactionBehavior::Deferred
        } else {
            rusqlite::TransactionBehavior::Immediate
        };
        let tx = conn.transaction_with_behavior(behavior).map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Server state is busy".into(),
            )
        })?;
        let grants = self.bearer_grants(&tx, token).map_err(unauthorized)?;
        let scopes = crate::design::scopes(payload["action"].as_str().unwrap_or(""));
        if !scopes
            .iter()
            .all(|scope| grants.iter().any(|grant| grant == *scope))
        {
            return Err(denied());
        }
        crate::design::apply(self.dir(), &tx, payload)
            .map_err(|message| (StatusCode::BAD_REQUEST, message))
    }
    pub fn coordinate_project(
        &self,
        token: &str,
        payload: Value,
        blockers: &mut Vec<String>,
    ) -> std::result::Result<Value, StatusCode> {
        let mut db = db(&self.path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let reference = crate::project_coordination::is_reference_link(&payload);
        let read = reference || crate::project_coordination::is_summary(&payload)
            || crate::project_coordination::linked::is_transcript(&payload);
        let linked = crate::project_coordination::linked::handles(&payload);
        let behavior = if read || linked {
            rusqlite::TransactionBehavior::Deferred
        } else {
            rusqlite::TransactionBehavior::Immediate
        };
        let scope = if read { "orchestration:read" } else { "orchestration:operate" };
        let tx = db
            .transaction_with_behavior(behavior)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let grants = self
            .bearer_grants(&tx, token)
            .map_err(|_| StatusCode::UNAUTHORIZED)?;
        if !grants.iter().any(|grant| grant == scope) {
            return Err(StatusCode::FORBIDDEN);
        }
        if linked {
            tx.commit().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            return crate::project_coordination::linked::home(self.dir(), payload, blockers);
        }
        let result = crate::project_coordination::apply(self.dir(), &tx, payload, blockers)?;
        tx.commit().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if reference {
            let claims = self.verify(token, "session").map_err(|_| StatusCode::UNAUTHORIZED)?;
            let sid = claims["sid"].as_str().ok_or(StatusCode::UNAUTHORIZED)?;
            let path = result["downloadPath"].as_str().ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
            return Ok(super::attachments::issue_reference_view(self, sid, path));
        }
        Ok(result)
    }
    pub fn ticket(&self, session: &Value, audience: Option<&str>) -> Result<Value> {
        let now = millis();
        let exp = now + 300_000;
        let mut claims =
            json!({"v":1,"kind":"websocket","sid":session["sessionId"],"iat":now,"exp":exp});
        if let Some(aud) = audience {
            claims["aud"] = aud.into();
        }
        if audience != Some("media")
            && let Some(thumbprint) = session["proofKeyThumbprint"].as_str()
        {
            claims["jkt"] = thumbprint.into();
        }
        Ok(json!({"ticket":self.sign(&claims),"expiresAt":iso(exp)?}))
    }
    pub(super) fn rpc_session(
        &self,
        token: &str,
        proof: Option<&str>,
        url: Option<&url::Url>,
        local: bool,
    ) -> std::result::Result<String, &'static str> {
        let v = self.verify_claims(token, "websocket", false).map_err(|_| "invalid_credential")?;
        if v.get("aud").is_some_and(|aud| aud != "rpc") {
            return Err("invalid_credential");
        }
        let id = v["sid"].as_str().ok_or("invalid_credential")?;
        if let Some(jkt) = v.get("jkt") {
            let thumbprint = jkt.as_str().filter(|value| !value.is_empty()).ok_or("invalid_proof")?;
            self.active_dpop(id, Some(thumbprint)).map_err(|_| "invalid_credential")?;
            connect_exchange::consume_proof(self, proof, &Method::GET, url, thumbprint, token)?;
        } else {
            if proof.is_some() {
                return Err("invalid_credential");
            }
            // A bearer session's ticket works from any origin, a cookie session's only from this one.
            self.active_bearer(id, None)
                .or_else(|error| if local { self.active(id, None) } else { Err(error) })
                .map_err(|_| "invalid_credential")?;
        }
        Ok(id.into())
    }
    pub fn still_active(&self, id: &str) -> bool {
        self.active_client(id).is_ok()
    }
    pub fn has_scope(&self, id: &str, scope: &str) -> bool {
        self.active_client(id)
            .ok()
            .is_some_and(|v| {
                v["permissions"]
                    .as_array()
                    .is_some_and(|grants| grants.iter().any(|g| g == scope))
            })
    }
    /// The scopes the session holds, as a pairing it asks for may carry no more.
    pub(crate) fn scopes(&self, id: &str) -> Vec<String> {
        self.active_client(id)
            .ok()
            .and_then(|v| v["permissions"].as_array().map(|grants| {
                grants.iter().filter_map(|g| g.as_str().map(str::to_owned)).collect()
            }))
            .unwrap_or_default()
    }
    /// Node's `clientSessionLabel`: the session's label, or its browser and system.
    pub(crate) fn client_session_label(&self, id: &str) -> String {
        let row = db(&self.path).ok().and_then(|db| {
            db.query_row(
                "SELECT client_label, client_browser, client_os FROM auth_sessions WHERE session_id = ?1",
                [id],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?)),
            )
            .ok()
        });
        let (label, browser, os) = row.unwrap_or_default();
        label.unwrap_or_else(|| {
            let parts = [browser, os].into_iter().flatten().collect::<Vec<_>>();
            if parts.is_empty() { "T3 Code client".into() } else { parts.join(" on ") }
        })
    }
    fn active_client(&self, id: &str) -> Result<Value> {
        self.active(id, None)
            .or_else(|_| self.active_bearer(id, None))
            .or_else(|_| self.active_dpop(id, None))
    }
    pub fn peer_names(&self, id: &str) -> Result<Value> {
        let mut conn = db(&self.path)?;
        let tx = conn.transaction()?;
        let result = crate::peer_names::rpc(&tx, id)?;
        if result["outcome"] != "ok" {
            return Err("Access denied".into());
        }
        Ok(result["result"].clone())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn agent_mcp_grant_tracks_active_run_and_runtime_ceiling() {
        let (_dir, authority, _, _) = paired();
        let conn = db(&authority.path).unwrap();
        conn.execute_batch("CREATE TABLE IF NOT EXISTS native_provider_jobs(
            run_id TEXT PRIMARY KEY,thread_id TEXT,mode TEXT,state TEXT);
            CREATE TABLE native_agent_mcp_sessions(session_id TEXT PRIMARY KEY,thread_id TEXT,run_id TEXT);
            INSERT INTO native_provider_jobs(run_id,thread_id,mode,state)
                VALUES('agent-run','agent-thread','auto-accept-edits','running')").unwrap();
        let scopes = crate::environment_cli::access("auto-accept-edits").unwrap();
        let now = millis();
        conn.execute("INSERT INTO auth_sessions(session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at)
            VALUES('agent-session','mcp-client',?1,'bearer-access-token','Agent','bot',?2,?3)",
            params![serde_json::to_string(&scopes).unwrap(), iso(now).unwrap(), iso(now+60_000).unwrap()]).unwrap();
        let claims = json!({"v":1,"kind":"session","sid":"agent-session","sub":"mcp-client",
            "scopes":scopes,"method":"bearer-access-token","iat":now,"exp":now+60_000,"rtc":"auto-accept-edits"});
        let token = authority.sign(&claims);
        assert!(authority.mcp_principal(&token).is_err(), "Unbound clients cannot claim an agent ceiling");
        conn.execute("INSERT INTO native_agent_mcp_sessions VALUES('agent-session','agent-thread','agent-run')", []).unwrap();
        assert_eq!(authority.mcp_principal(&token).unwrap().runtime_mode_ceiling, "auto-accept-edits");
        let mut escalated = claims;
        escalated["rtc"] = json!("full-access");
        escalated["scopes"] = json!(crate::environment_cli::access("full-access").unwrap());
        assert!(authority.mcp_principal(&authority.sign(&escalated)).is_err());
        conn.execute("UPDATE native_provider_jobs SET state='succeeded' WHERE run_id='agent-run'", []).unwrap();
        assert!(authority.mcp_principal(&token).is_err(), "Completed runs lose access");
    }

    const DAY: i64 = 86_400_000;

    fn paired() -> (tempfile::TempDir, Authority, String, String) {
        let dir = tempfile::tempdir().unwrap();
        crate::serve::bootstrap(dir.path()).unwrap();
        let authority =
            Authority::new(dir.path(), "c".into(), "http://127.0.0.1:1".into()).unwrap();
        let scopes = ["orchestration:read".to_owned()];
        let (code, _) = issue_code(dir.path(), &scopes, "one-time-token", None, 60_000).unwrap();
        let (_, token) = authority.redeem(&code, None, None, None).unwrap();
        let sid = authority.session(&token).unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        (dir, authority, token, sid)
    }
    #[test]
    fn a_listed_client_shows_legacy_scopes_and_every_permission() {
        let (dir, a, _, sid) = paired();
        let scopes = ["orchestration:read", "settings:write"].map(str::to_owned);
        let (code, _) = issue_code(dir.path(), &scopes, "one-time-token", None, 60_000).unwrap();
        a.redeem(&code, None, None, None).unwrap();
        let listed = a.clients(&sid).unwrap();
        let client = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["sessionId"] != sid.as_str())
            .unwrap();
        // As the TypeScript server answers: older clients read `scopes`.
        assert_eq!(client["scopes"], json!(["orchestration:read"]));
        assert_eq!(client["permissions"], json!(scopes));
    }
    fn expire_at(a: &Authority, sid: &str, ms: i64) {
        db(&a.path)
            .unwrap()
            .execute(
                "UPDATE auth_sessions SET expires_at=?1 WHERE session_id=?2",
                params![iso(ms).unwrap(), sid],
            )
            .unwrap();
    }
    fn expiry(a: &Authority, sid: &str) -> String {
        db(&a.path)
            .unwrap()
            .query_row(
                "SELECT expires_at FROM auth_sessions WHERE session_id=?1",
                [sid],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn using_a_browser_session_moves_its_deadline_back_out() {
        let (_dir, a, token, sid) = paired();
        let before = millis();
        expire_at(&a, &sid, before + 5 * DAY);
        let session = a.session(&token).unwrap();
        let renewed = expiry(&a, &sid);
        assert_eq!(session["expiresAt"], renewed.as_str());
        assert!(renewed >= iso(before + 30 * DAY).unwrap(), "{renewed}");
    }

    #[test]
    fn a_session_used_within_the_day_is_not_rewritten() {
        let (_dir, a, token, sid) = paired();
        let deadline = millis() + 29 * DAY + DAY / 2;
        expire_at(&a, &sid, deadline);
        a.session(&token).unwrap();
        assert_eq!(expiry(&a, &sid), iso(deadline).unwrap());
    }

    #[test]
    fn the_row_holds_a_browser_deadline_and_no_plain_bearer_s() {
        let (_dir, a, token, _) = paired();
        let mut claims = a.verify(&token, "session").unwrap();
        claims["iat"] = (millis() - 31 * DAY).into();
        claims["exp"] = (millis() - DAY).into();
        assert!(a.session(&a.sign(&claims)).is_ok());
        claims["method"] = "bearer-access-token".into();
        assert!(a.verify(&a.sign(&claims), "session").is_err());
    }

    #[test]
    fn an_expired_or_revoked_session_is_not_revived() {
        let (_dir, a, token, sid) = paired();
        assert!(a.has_scope(&sid, "orchestration:read"));
        let past = millis() - 1000;
        expire_at(&a, &sid, past);
        assert!(a.session(&token).is_err());
        assert!(!a.has_scope(&sid, "orchestration:read"));
        assert_eq!(expiry(&a, &sid), iso(past).unwrap());
        expire_at(&a, &sid, millis() + 5 * DAY);
        db(&a.path)
            .unwrap()
            .execute(
                "UPDATE auth_sessions SET revoked_at='2026-01-01T00:00:00.000Z'",
                [],
            )
            .unwrap();
        assert!(a.session(&token).is_err());
        assert!(!a.has_scope(&sid, "orchestration:read"));
    }

    pub(crate) fn linked() -> (tempfile::TempDir, Authority, String, String) {
        let (dir, a, _, _) = paired();
        fs::write(
            dir.path().join("settings.json"),
            r#"{"linkedEnvironmentsEnabled":true}"#,
        )
        .unwrap();
        let mut conn = db(&a.path).unwrap();
        let tx = conn.transaction().unwrap();
        let scopes = ["orchestration:read"];
        let grant = a.oauth_token(&tx, "peer", "read-only", &scopes, true).unwrap();
        tx.commit().unwrap();
        let token = grant["access_token"].as_str().unwrap().to_owned();
        let sid = a.mcp_principal(&token).unwrap().session_id;
        (dir, a, token, sid)
    }
    /// The same link, as it looks once its signed expiry has passed.
    fn aged(a: &Authority, token: &str) -> String {
        let mut claims = a.verify_claims(token, "session", true).unwrap();
        claims["iat"] = (millis() - 31 * DAY).into();
        claims["exp"] = (millis() - DAY).into();
        a.sign(&claims)
    }

    #[test]
    fn using_a_peer_link_moves_its_deadline_back_out() {
        let (_dir, a, token, sid) = linked();
        let before = millis();
        expire_at(&a, &sid, before + 5 * DAY);
        a.mcp_principal(&token).unwrap();
        let renewed = expiry(&a, &sid);
        assert!(renewed >= iso(before + 30 * DAY).unwrap(), "{renewed}");
    }

    #[test]
    fn a_renewed_peer_link_outlives_its_signed_expiry() {
        let (_dir, a, token, sid) = linked();
        let old = aged(&a, &token);
        assert!(a.mcp_principal(&old).is_ok());
        expire_at(&a, &sid, millis() - 1000);
        assert!(a.mcp_principal(&old).is_err());
    }

    #[test]
    fn unlinking_ends_a_link_past_its_signed_expiry() {
        let (_dir, a, token, _) = linked();
        a.revoke_oauth_client(&aged(&a, &token)).unwrap();
        assert!(a.mcp_principal(&token).is_err());
    }
}
