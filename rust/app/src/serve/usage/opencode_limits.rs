use super::{PathBuf, Value, fs, host_path, instance_environment, iso, json, now, timestamp};
use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    time::{Duration, Instant},
};
use url::Url;

const GO_URL: &str = "https://opencode.ai/zen/go/v1/usage";
const GO_FAILED: &str = "OpenCode Go could not read usage.";
const SERVER_FAILED: &str = "OpenCode could not read workspace usage.";

fn unavailable(checked: i64, reason: &str, message: Option<&str>) -> Value {
    let mut report = json!({"checkedAt":iso(checked),"windows":[],"unavailable":{"reason":reason}});
    if let Some(message) = message {
        report["unavailable"]["message"] = message.into();
    }
    report
}

pub(super) fn read(instance: &Value, active: impl Fn() -> bool) -> Value {
    let checked = now();
    let deadline = Instant::now() + Duration::from_secs(5);
    let server = instance["config"]["serverUrl"]
        .as_str()
        .unwrap_or_default()
        .trim();
    if !active() {
        return unavailable(checked, "unsupported", None);
    }
    if !server.is_empty() {
        return server_limits(instance, server, checked, deadline, &active)
            .unwrap_or_else(|| unavailable(checked, "probeFailed", Some(SERVER_FAILED)));
    }
    go_limits(instance, checked, deadline, &active)
        .unwrap_or_else(|| unavailable(checked, "probeFailed", Some(GO_FAILED)))
}

fn go_limits(
    instance: &Value,
    checked: i64,
    deadline: Instant,
    active: &impl Fn() -> bool,
) -> Option<Value> {
    let keys = go_keys(instance).ok()?;
    let mut keys = keys.iter().peekable();
    while let Some(key) = keys.next() {
        if !active() {
            break;
        }
        let response = get(GO_URL, &format!("Bearer {key}"), deadline)?;
        if matches!(response.status(), 401 | 403) && keys.peek().is_some() {
            continue;
        }
        if response.status() == 403 {
            break;
        }
        let windows = go_windows(&success_json(response)?)?;
        let fingerprint = format!(
            "{:x}",
            Sha256::digest(format!("opencode-go\0{key}").as_bytes())
        );
        return Some(
            json!({"checkedAt":iso(checked),"windows":windows,"credentialFingerprint":fingerprint}),
        );
    }
    Some(unavailable(checked, "unsupported", None))
}

fn env(instance: &Value, name: &str) -> Option<String> {
    instance_environment(instance, name).filter(|value| !value.is_empty())
}

fn go_keys(instance: &Value) -> Result<Vec<String>, ()> {
    let home = || {
        env(instance, "HOME")
            .or_else(|| env(instance, "USERPROFILE"))
            .map_or_else(host_path, PathBuf::from)
    };
    let directory = env(instance, "XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/share"))
        .join("opencode");
    let inline = env(instance, "OPENCODE_AUTH_CONTENT");
    let auth = if let Some(contents) = inline.as_ref() {
        serde_json::from_str::<Value>(contents).map_err(|_| ())?
    } else {
        match fs::read_to_string(directory.join("auth.json")) {
            Ok(contents) => serde_json::from_str::<Value>(&contents).map_err(|_| ())?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(_) => return Err(()),
        }
    };
    if !auth.is_object() {
        return Err(());
    }
    let go = &auth["opencode-go"];
    let go = if go["type"] == "api" && go["key"].is_string() {
        go["key"].as_str().map(str::to_owned)
    } else {
        env(instance, "OPENCODE_API_KEY")
    };
    let database_file =
        instance_environment(instance, "OPENCODE_DB").unwrap_or_else(|| "opencode.db".into());
    let mut keys = Vec::new();
    if inline.is_none()
        && database_file != ":memory:"
        && let Ok(db) = Connection::open_with_flags(
            directory.join(database_file),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        && db.busy_timeout(Duration::from_millis(100)).is_ok()
    {
        keys.extend(
            ["opencode", "opencode-go"]
                .into_iter()
                .filter_map(|id| stored_key(&db, id)),
        );
    }
    keys.extend(go);
    let mut unique = Vec::new();
    for key in keys {
        let key = key.trim();
        if !key.is_empty()
            && key.bytes().all(|byte| byte.is_ascii_graphic())
            && !unique.iter().any(|existing| existing == key)
        {
            unique.push(key.to_owned());
        }
    }
    Ok(unique)
}

fn stored_key(db: &Connection, integration: &str) -> Option<String> {
    let value: String = db
        .query_row(
            "SELECT value FROM credential
         WHERE integration_id = ?1 AND active IS NOT 0
         ORDER BY active DESC, time_created DESC, id DESC LIMIT 1",
            [integration],
            |row| row.get(0),
        )
        .ok()?;
    let value: Value = serde_json::from_str(&value).ok()?;
    if value["type"] != "key"
        || value
            .get("metadata")
            .is_some_and(|metadata| !metadata.is_null() && !metadata.is_object())
    {
        return None;
    }
    if let Some(server) = value["metadata"]["server"].as_str() {
        let url = Url::parse(server).ok()?;
        if url.origin().ascii_serialization() != "https://opencode.ai"
            || url.path().trim_end_matches('/') != "/console"
        {
            return None;
        }
    }
    value["key"].as_str().map(str::to_owned)
}

const GO_WINDOWS: [(&str, &str, &str, Option<u32>); 3] = [
    ("rolling", "session", "Go · Session", Some(300)),
    ("weekly", "weekly", "Go · Weekly", Some(10080)),
    ("monthly", "monthly", "Go · Monthly", None),
];

fn go_windows(body: &Value) -> Option<Vec<Value>> {
    GO_WINDOWS
        .into_iter()
        .map(|(key, kind, label, duration)| {
            let meter = &body["usage"][key];
            let used = meter["percent"].as_f64()?.clamp(0.0, 100.0);
            Some(json!({"id":format!("go_{key}"),"kind":kind,"label":label,
            "windowDurationMins":duration.unwrap_or(43200),"usedPercent":used,
            "resetsAt":iso(timestamp(&meter["resetsAt"])?)?}))
        })
        .collect()
}

fn get(url: &str, authorization: &str, deadline: Instant) -> Option<ureq::Response> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(remaining)
        .build();
    match agent.get(url).set("Authorization", authorization).call() {
        Ok(response) | Err(ureq::Error::Status(_, response)) => Some(response),
        Err(_) => None,
    }
}

fn read_json(response: ureq::Response) -> Option<Value> {
    const MAX_BODY: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_BODY + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_BODY)
        .then(|| serde_json::from_slice(&bytes).ok())
        .flatten()
}

fn success_json(response: ureq::Response) -> Option<Value> {
    (200..300)
        .contains(&response.status())
        .then(|| read_json(response))
        .flatten()
}

#[derive(Deserialize)]
struct Workspace {
    id: String,
    name: Option<String>,
    #[serde(rename = "usageURL")]
    usage_url: String,
}

#[derive(Deserialize)]
struct WorkspaceUsage {
    workspace: Workspace,
    go: Option<GoMeters>,
    budgets: Vec<Budget>,
}

#[derive(Deserialize)]
struct GoMeters {
    rolling: Meter,
    weekly: Meter,
    monthly: Meter,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meter {
    percent: f64,
    limited: bool,
    resets_at: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Budget {
    id: String,
    limit: f64,
    spent: f64,
    scope: Scope,
    per: Per,
    coverage: Coverage,
    models: Vec<Model>,
    shared: bool,
    resets_at: f64,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Scope {
    Each,
    Combined,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Per {
    Set,
    Model,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Coverage {
    All,
    Models,
}

#[derive(Deserialize)]
struct Model {
    #[serde(rename = "providerID")]
    provider: String,
    #[serde(rename = "modelID")]
    id: String,
    name: String,
    spent: Option<f64>,
}

impl Model {
    fn selector(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }
}

fn http_url(url: &str) -> Option<Url> {
    let url = Url::parse(url).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn endpoint(url: &Url, path: &str) -> Url {
    let mut result = url.clone();
    result.set_query(None);
    result.set_fragment(None);
    result.set_path(&format!("{}{path}", url.path().trim_end_matches('/')));
    result
}

fn server_limits(
    instance: &Value,
    server: &str,
    checked: i64,
    deadline: Instant,
    active: &impl Fn() -> bool,
) -> Option<Value> {
    let url = http_url(server)?;
    let password = match instance["config"].get("serverPassword") {
        None => "",
        Some(Value::String(password))
            if password != crate::provider_status::ANTIGRAVITY_SECRET_REDACTED =>
        {
            password.trim()
        }
        _ => return None,
    };
    let authorization = format!("Basic {}", STANDARD.encode(format!("opencode:{password}")));
    let response = get(
        endpoint(&url, "/api/experimental/usage/limits").as_str(),
        &authorization,
        deadline,
    )?;
    let status = response.status();
    if matches!(status, 404 | 405)
        || status == 200
            && response
                .header("content-type")
                .and_then(|value| value.split(';').next())
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/html"))
    {
        return Some(unavailable(checked, "unsupported", None));
    }
    if !(200..300).contains(&status) {
        let detail = read_json(response)
            .and_then(|body| body["message"].as_str().map(str::trim).map(str::to_owned));
        let message = detail.as_deref().filter(|detail| {
            !detail.is_empty()
                && detail.len() <= 1024
                && !detail.contains(authorization.trim_start_matches("Basic "))
                && (password.is_empty() || !detail.contains(password))
        });
        return Some(unavailable(
            checked,
            "probeFailed",
            Some(message.unwrap_or(SERVER_FAILED)),
        ));
    }
    let data = read_json(response)?;
    data["location"]["directory"].as_str()?;
    let data = data.get("data")?;
    if data.is_null() {
        return Some(unavailable(checked, "unsupported", None));
    }
    let usage: WorkspaceUsage = serde_json::from_value(data.clone()).ok()?;
    let providers = if usage
        .budgets
        .iter()
        .any(|band| band.coverage == Coverage::All && band.per == Per::Set)
        && active()
    {
        get(
            endpoint(&url, "/api/provider").as_str(),
            &authorization,
            deadline,
        )
        .and_then(success_json)
        .and_then(|value| console_providers(&value))
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    workspace_report(usage, checked, &providers)
}

fn console_providers(body: &Value) -> Option<Vec<String>> {
    let mut ids = Vec::new();
    for provider in body["data"].as_array()? {
        let id = provider["id"].as_str()?;
        if provider["integrationID"] == "opencode" && id != "opencode-go" {
            ids.push(id.to_owned());
        }
    }
    Some(ids)
}

fn workspace_report(usage: WorkspaceUsage, checked: i64, providers: &[String]) -> Option<Value> {
    let mut windows = Vec::new();
    let instant = |ms: f64| {
        (ms.abs() <= 8_640_000_000_000_000.0)
            .then(|| iso(ms as i64))
            .flatten()
    };
    if let Some(go) = usage.go {
        for ((key, kind, label, duration), meter) in GO_WINDOWS
            .into_iter()
            .zip([go.rolling, go.weekly, go.monthly])
        {
            let used = if meter.limited {
                100.0
            } else {
                meter.percent.clamp(0.0, 100.0)
            };
            let mut window = json!({"id":format!("go_{key}"),"kind":kind,"label":label,
                "usedPercent":used,"resetsAt":instant(meter.resets_at)?});
            if let Some(duration) = duration {
                window["windowDurationMins"] = duration.into();
            }
            windows.push(window);
        }
    }
    for budget in usage.budgets {
        let scope = if budget.shared || budget.scope == Scope::Combined {
            "Shared"
        } else {
            "Individual"
        };
        let percent = |spent: f64| {
            if budget.limit <= 0.0 {
                100.0
            } else {
                (spent / budget.limit * 100.0).clamp(0.0, 100.0)
            }
        };
        let reset = instant(budget.resets_at)?;
        if budget.per == Per::Model
            && budget.coverage == Coverage::Models
            && !budget.models.is_empty()
            && budget.models.iter().all(|model| model.spent.is_some())
        {
            for model in budget.models {
                windows.push(json!({
                    "id":format!("budget_{}_{}_{}",budget.id,model.provider,model.id),"kind":"other",
                    "label":format!("Console · {scope} · {}",model.name),"modelIds":[model.selector()],
                    "usedPercent":percent(model.spent.unwrap_or(budget.spent)),"resetsAt":reset
                }));
            }
        } else {
            let names = budget
                .models
                .iter()
                .map(|model| model.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let covered = match budget.coverage {
                Coverage::All => "All spend",
                Coverage::Models if names.is_empty() => "Models",
                Coverage::Models => &names,
            };
            let suffix = if budget.per == Per::Model {
                " · Most used model"
            } else {
                ""
            };
            let mut window = json!({"id":format!("budget_{}",budget.id),"kind":"other",
                "label":format!("Console · {scope} · {covered}{suffix}"),
                "usedPercent":percent(budget.spent),"resetsAt":reset});
            if budget.per == Per::Model {
                window["modelIds"] = json!([]);
            } else if budget.coverage == Coverage::Models {
                window["modelIds"] = json!(
                    budget
                        .models
                        .iter()
                        .map(Model::selector)
                        .collect::<Vec<_>>()
                );
            } else {
                window["providerIds"] = json!(providers);
            }
            windows.push(window);
        }
    }
    let workspace = usage.workspace;
    let mut report = if windows.is_empty() {
        unavailable(checked, "unsupported", None)
    } else {
        json!({"checkedAt":iso(checked),"windows":windows,"credentialFingerprint":format!("workspace:{}",workspace.id)})
    };
    if let Some(url) = http_url(&workspace.usage_url) {
        let label = workspace
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&workspace.id);
        report["externalUsage"] = json!({"label":label,"url":url.as_str()});
    }
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    #[test]
    fn go_prefers_selected_official_database_keys_and_honors_inline_override() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("opencode");
        fs::create_dir(&data).unwrap();
        fs::write(
            data.join("auth.json"),
            r#"{"opencode-go":{"type":"api","key":"fixture-go"}}"#,
        )
        .unwrap();
        let db = Connection::open(data.join("fixture.db")).unwrap();
        db.execute_batch(r#"
            CREATE TABLE credential(id TEXT, integration_id TEXT, active INTEGER, time_created INTEGER, value TEXT);
            INSERT INTO credential VALUES
            ('old-console','opencode',NULL,100,'{"type":"key","key":"old-console"}'),
            ('console','opencode',1,1,'{"type":"key","key":"fixture-console","metadata":{"server":"https://opencode.ai/console/"}}'),
            ('unused','opencode-go',0,100,'{"type":"key","key":"disabled-go"}'),
            ('selected','opencode-go',1,5,'{"type":"key","key":"self-hosted-go","metadata":{"server":"https://example.test/console"}}'),
            ('old-go','opencode-go',NULL,10,'{"type":"key","key":"old-go"}');
        "#).unwrap();
        let mut instance = json!({"environment":[
            {"name":"XDG_DATA_HOME","value":directory.path()},
            {"name":"OPENCODE_API_KEY","value":"fixture-env"},
            {"name":"OPENCODE_AUTH_CONTENT","value":""},
            {"name":"OPENCODE_DB","value":"fixture.db"}
        ]});
        assert_eq!(
            go_keys(&instance),
            Ok(vec!["fixture-console".to_owned(), "fixture-go".to_owned()])
        );
        instance["environment"][2]["value"] =
            json!(r#"{"opencode-go":{"type":"api","key":"fixture-inline"}}"#);
        assert_eq!(go_keys(&instance), Ok(vec!["fixture-inline".to_owned()]));
    }

    #[test]
    fn go_uses_three_clamped_windows() {
        let windows = go_windows(&json!({"usage":{
            "rolling":{"percent":-4,"resetsAt":"2026-09-17T13:00:00+01:00"},
            "weekly":{"percent":23,"resetsAt":"2026-09-17T12:00:00Z"},
            "monthly":{"percent":125,"resetsAt":"2026-09-17T12:00:00Z"}
        }}))
        .unwrap();
        assert_eq!(windows[0]["usedPercent"], 0.0);
        assert_eq!(windows[0]["resetsAt"], "2026-09-17T12:00:00.000Z");
        assert_eq!(windows[2]["usedPercent"], 100.0);
        assert_eq!(windows[2]["windowDurationMins"], 43200);
    }

    #[test]
    fn configured_workspace_reads_its_own_usage_and_provider_coverage() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/prefix/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let meter = json!({"percent":23,"limited":false,"resetsAt":1_793_491_200_000_i64});
            let response = json!({"location":{"directory":"/remote"},"data":{
                "workspace":{"id":"fixture","name":"Remote Workspace","usageURL":"https://opencode.ai/console/fixture"},
                "go":{"rolling":meter,"weekly":{"percent":70,"limited":true,"resetsAt":1_793_491_200_000_i64},"monthly":meter},
                "budgets":[
                    {"id":"all","limit":20,"spent":15,"scope":"combined","per":"set","coverage":"all","models":[],"shared":false,"resetsAt":1_793_491_200_000_i64},
                    {"id":"model","limit":10,"spent":5,"scope":"each","per":"model","coverage":"models","models":[
                        {"providerID":"opencode","modelID":"a","name":"Model A","spent":8}
                    ],"shared":false,"resetsAt":1_793_491_200_000_i64}
                ]
            }});
            let providers = json!({"data":[
                {"id":"opencode","integrationID":"opencode"},
                {"id":"opencode-go","integrationID":"opencode"},
                {"id":"custom","integrationID":"custom"}
            ]});
            for (path, body) in [
                ("api/experimental/usage/limits", response),
                ("api/provider", providers),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = BufReader::new(&mut stream);
                let mut line = String::new();
                request.read_line(&mut line).unwrap();
                assert_eq!(line, format!("GET /prefix/{path} HTTP/1.1\r\n"));
                let mut authenticated = false;
                loop {
                    line.clear();
                    let count = request.read_line(&mut line).unwrap();
                    if count == 0 || line == "\r\n" {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("authorization: ") {
                        authenticated = line.trim().ends_with("Basic b3BlbmNvZGU6Zml4dHVyZQ==");
                    }
                }
                assert!(authenticated);
                let body = body.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let report = read(
            &json!({"config":{"serverUrl":url,"serverPassword":"fixture"}}),
            || true,
        );
        assert_eq!(report["credentialFingerprint"], "workspace:fixture");
        assert_eq!(report["externalUsage"]["label"], "Remote Workspace");
        assert_eq!(report["windows"][1]["usedPercent"], 100.0);
        assert!(report["windows"][2].get("windowDurationMins").is_none());
        assert_eq!(report["windows"][3]["providerIds"], json!(["opencode"]));
        assert_eq!(report["windows"][4]["modelIds"], json!(["opencode/a"]));
        assert_eq!(report["windows"][4]["usedPercent"], 80.0);
        server.join().unwrap();
    }
}
