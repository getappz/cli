#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monthly_limits_use_the_reported_percentages_and_cycle() {
        let body = json!({
            "billingCycleStart":1794045847072u64,
            "billingCycleEnd":"1796637847072",
            "planUsage":{"totalPercentUsed":0,"apiPercentUsed":130}
        });
        assert_eq!(
            monthly_windows(body).unwrap(),
            vec![
                json!({"id":"apiPercentUsed","kind":"monthly","label":"Other Models","usedPercent":100.0,
                    "resetsAt":"2026-12-07T10:04:07.072Z","windowDurationMins":43200}),
                json!({"id":"totalPercentUsed","kind":"monthly","label":"Overall","usedPercent":0.0,
                    "resetsAt":"2026-12-07T10:04:07.072Z","windowDurationMins":43200})
            ]
        );
        assert!(monthly_windows(json!({"planUsage":{}})).unwrap().is_empty());
        assert!(monthly_windows(json!({"planUsage":{"totalPercentUsed":"40"}})).is_err());
    }

    #[test]
    fn api_key_limits_require_the_default_endpoint() {
        let state = tempfile::tempdir().unwrap();
        let instance = json!({
            "config":{"apiEndpoint":"http://127.0.0.1:1"},
            "environment":[
                {"name":"CURSOR_AUTH_TOKEN","value":""},
                {"name":"CURSOR_API_KEY","value":"test-fixture"}
            ]
        });
        let report = usage_limits(state.path(), "cursor", &instance, || true).unwrap();
        assert_eq!(
            report["usageLimits"]["unavailable"]["reason"],
            "unsupported"
        );
    }

    #[test]
    fn limits_query_uses_the_configured_endpoint_and_token() {
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let fixture_token = "fixture-token";
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut reader = BufReader::new(&socket);
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                request.push(line.trim_end().to_owned());
            }
            assert_eq!(request[0], format!("POST {CURRENT_PERIOD_ROUTE} HTTP/1.1"));
            assert!(
                request
                    .iter()
                    .any(|line| line.eq_ignore_ascii_case(&format!("Authorization: Bearer {fixture_token}")))
            );
            assert!(
                request
                    .iter()
                    .any(|line| line.eq_ignore_ascii_case("X-Cursor-Client-Type: cli"))
            );
            let mut payload = [0; 2];
            reader.read_exact(&mut payload).unwrap();
            assert_eq!(&payload, b"{}");
            let body = r#"{"planUsage":{"totalPercentUsed":42}}"#;
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let state = tempfile::tempdir().unwrap();
        let instance = json!({
            "config":{"apiEndpoint":endpoint},
            "environment":[{"name":"CURSOR_AUTH_TOKEN","value":fixture_token}]
        });
        let report = usage_limits(state.path(), "cursor", &instance, || true).unwrap();
        assert_eq!(report["usageLimits"]["windows"][0]["usedPercent"], 42.0);
        server.join().unwrap();
    }

    #[test]
    fn counted_page_overlap_drops_copies_but_preserves_repeated_billed_events() {
        let event = json!({
            "timestamp":"2000","model":"cursor-grok-4-thinking-high-fast","conversationId":"s1",
            "tokenUsage":{"inputTokens":50,"outputTokens":20,"cacheReadTokens":10,"totalCents":5}
        });
        let repeated = vec![event.clone(); PAGE_SIZE];
        let trailing = vec![event];
        let mut responses = [
            json!({"totalUsageEventsCount":PAGE_SIZE,"usageEventsDisplay":repeated}),
            json!({"totalUsageEventsCount":PAGE_SIZE,"usageEventsDisplay":trailing}),
        ]
        .into_iter();
        let records = read_scope("account", None, (1_000, 3_000), |body| {
            assert!(body.get("teamId").is_none());
            responses.next().ok_or(Failure::Invalid)
        })
        .unwrap();
        assert_eq!(records.len(), PAGE_SIZE);
        assert_ne!(records[0].key, records[1].key);
        assert_eq!(records[0].cost, Some(0.05));
        assert_eq!(records[0].rate_model.as_deref(), Some("xai/grok-4"));
        assert_eq!(records[0].tokens, [50, 10, 0, 20, 0]);
    }

    #[test]
    fn imports_node_cache_using_the_allowed_instance_credential() {
        let state = tempfile::tempdir().unwrap();
        let api_key = "fixture-key";
        let auth_binding = digest("6:cursorfixture");
        let secrets = state.path().join("secrets");
        fs::create_dir(&secrets).unwrap();
        fs::write(
            secrets.join(format!("provider-auth-{auth_binding}.bin")),
            json!({"version":1,"backendUrl":ENDPOINT,"createdAtMs":0,"apiKey":api_key}).to_string(),
        )
        .unwrap();
        let at = now();
        let cache_key = format!("api-key:{}", digest(api_key));
        let account = digest("synthetic-subject");
        let cache = json!({
            "version":2, "strings":["cursor-gpt-5-high","conversation"],
            "accounts":{(cache_key): {
                "accountKey":account, "sinceMs":1000, "untilMs":at, "fetchedAtMs":at,
                "records":[[2000,0,1,50,10,0,20,0.05,"fixture-billed-event"]]
            }}
        });
        fs::write(state.path().join(NODE_CACHE_NAME), cache.to_string()).unwrap();
        let allowed = vec![(
            "fixture".into(),
            json!({"environment":[{"name":"CURSOR_API_KEY","value":""}]}),
        )];
        assert!(scan(state.path(), &[], 1000, 1000, false).is_empty());
        let sources = scan(state.path(), &allowed, 1000, 1000, true);
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].1.host_id.as_deref(), Some("cursor.com"));
        assert_eq!(sources[0].1.volume_id.as_deref(), Some(account.as_str()));
        assert_eq!(sources[0].1.records[0].tokens, [50, 10, 0, 20, 0]);
    }
}
use super::{
    Value, instance_environment, iso, json, now,
    transcripts::{Record, Scan},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, LazyLock, Mutex},
    time::{Duration, Instant},
};

const ENDPOINT: &str = "https://api2.cursor.sh";
const DASHBOARD: &str = "/aiserver.v1.DashboardService/";
const CURRENT_PERIOD_ROUTE: &str = "/aiserver.v1.DashboardService/GetCurrentPeriodUsage";
const EXCHANGE_ROUTE: &str = "/auth/exchange_user_api_key";
const PAGE_SIZE: usize = 1_000;
const TTL: i64 = 60_000;
const FETCH_OVERLAP: i64 = 3_600_000;
const CACHE_NAME: &str = "usage-cursor-account-cache-rust-v1.json";
const NODE_CACHE_NAME: &str = "usage-cursor-account-cache-v2.json";

#[derive(Clone, Copy, Debug)]
enum Failure {
    Invalid,
    Authentication,
}

impl Failure {
    fn message(self) -> &'static str {
        match self {
            Self::Invalid => "Cursor account usage could not be read.",
            Self::Authentication => "Sign in to Cursor again to read account usage.",
        }
    }
}

fn digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

static RATE_SUFFIX: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?:-thinking)?(?:-(?:none|minimal|low|medium|high|xhigh|max))?(?:-fast)?$")
        .unwrap()
});

pub(super) fn rate_model(model: &str) -> String {
    let base = RATE_SUFFIX.replace(model.strip_prefix("cursor-").unwrap_or(model), "");
    if base.starts_with("grok-") {
        format!("xai/{base}")
    } else {
        base.into_owned()
    }
}

fn request(agent: &ureq::Agent, route: &str, bearer: &str, body: Value) -> Result<Value, Failure> {
    request_at(agent, ENDPOINT, route, bearer, body, None)
}

fn request_at(
    agent: &ureq::Agent,
    endpoint: &str,
    route: &str,
    bearer: &str,
    body: Value,
    deadline: Option<Instant>,
) -> Result<Value, Failure> {
    let mut request = agent
        .post(&format!("{endpoint}{route}"))
        .set("Authorization", &format!("Bearer {bearer}"))
        .set("Connect-Protocol-Version", "1")
        .set("Content-Type", "application/json");
    if route == CURRENT_PERIOD_ROUTE {
        request = request.set("X-Cursor-Client-Type", "cli");
    }
    if let Some(deadline) = deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Failure::Invalid);
        }
        request = request.timeout(remaining);
    }
    let response = request.send_string(&body.to_string());
    let response = match response {
        Ok(response) if (200..300).contains(&response.status()) => response,
        Err(ureq::Error::Status(401 | 403, _)) if route.ends_with("GetFilteredUsageEvents") => {
            return Err(Failure::Authentication);
        }
        _ => return Err(Failure::Invalid),
    };
    let mut data = Vec::new();
    response
        .into_reader()
        .take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(|_| Failure::Invalid)?;
    if data.len() > 16 * 1024 * 1024 {
        return Err(Failure::Invalid);
    }
    let body: Value = serde_json::from_slice(&data).map_err(|_| Failure::Invalid)?;
    if !body.is_object()
        || ["code", "error", "message"]
            .iter()
            .any(|name| body.get(name).is_some())
    {
        return Err(Failure::Invalid);
    }
    Ok(body)
}

fn membership_id(value: &Value) -> Result<u64, Failure> {
    value
        .as_u64()
        .filter(|id| (1..(1 << 53)).contains(id))
        .ok_or(Failure::Invalid)
}

fn account_read(key: &str, range: (i64, i64)) -> Result<(String, Vec<Record>), Failure> {
    let started = Instant::now();
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build();
    let exchanged = request(&agent, EXCHANGE_ROUTE, key, json!({}))?;
    let token = exchanged["accessToken"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or(Failure::Invalid)?;
    let payload = token.split('.').nth(1).ok_or(Failure::Invalid)?;
    let decoded = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| Failure::Invalid)?;
    let claims: Value = serde_json::from_slice(&decoded).map_err(|_| Failure::Invalid)?;
    let subject = claims["sub"]
        .as_str()
        .filter(|subject| !subject.is_empty())
        .ok_or(Failure::Invalid)?;
    let account = digest(subject);
    let teams = request(&agent, &format!("{DASHBOARD}GetTeams"), token, json!({}))?;
    let me = request(&agent, &format!("{DASHBOARD}GetMe"), token, json!({}))?;
    let user = membership_id(&me["userId"])?;
    let mut seen = HashSet::new();
    let mut scopes = vec![None];
    if let Some(teams) = teams.get("teams") {
        for team in teams.as_array().ok_or(Failure::Invalid)? {
            let team = membership_id(&team["id"])?;
            if seen.insert(team) {
                scopes.push(Some((team, user)));
            }
        }
    }
    let mut records = Vec::new();
    for scope in scopes {
        records.extend(read_scope(&account, scope, range, |body| {
            if started.elapsed() >= Duration::from_secs(60) {
                return Err(Failure::Invalid);
            }
            request(
                &agent,
                &format!("{DASHBOARD}GetFilteredUsageEvents"),
                token,
                body,
            )
        })?);
    }
    Ok((account, records))
}

fn usage_event(
    event: &Value,
    team: Option<u64>,
    range: (i64, i64),
) -> Result<Option<Record>, Failure> {
    let usage = &event["tokenUsage"];
    if usage.is_null() {
        return Ok(None);
    }
    let amount = |key| {
        usage
            .get(key)
            .map(|value| {
                value
                    .as_f64()
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .ok_or(Failure::Invalid)
            })
            .transpose()
    };
    let tokens = [
        amount("inputTokens")?.unwrap_or_default() as u64,
        amount("cacheReadTokens")?.unwrap_or_default() as u64,
        amount("cacheWriteTokens")?.unwrap_or_default() as u64,
        amount("outputTokens")?.unwrap_or_default() as u64,
        0,
    ];
    let cost = amount("totalCents")?.map(|value| value / 100.0);
    let millis = event["timestamp"]
        .as_f64()
        .or_else(|| event["timestamp"].as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite())
        .ok_or(Failure::Invalid)?;
    let model = event["model"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or(Failure::Invalid)?;
    if millis < range.0 as f64 || millis > range.1 as f64 {
        return Ok(None);
    }
    let session = event["conversationId"].as_str().unwrap_or_default();
    let [input, read, write, output, _] = tokens;
    let totals = json!({
        "uncachedInputTokens": input, "cachedInputTokens": read, "cacheCreationTokens": write,
        "outputTokens": output, "reasoningTokens": 0
    });
    let stamp = (millis.fract() == 0.0)
        .then(|| json!(millis as i64))
        .unwrap_or_else(|| json!(millis));
    let cost_value = cost.map(|cost| {
        if cost.fract() == 0.0 {
            json!(cost as u64)
        } else {
            json!(cost)
        }
    });
    let identity = match team {
        Some(team) => json!([team, stamp, model, session, totals, cost_value]),
        None => json!([stamp, model, session, totals, cost_value]),
    };
    Ok(Some(Record {
        timestamp: millis as i64,
        session: session.to_owned(),
        model: model.to_owned(),
        key: Some(digest(&identity.to_string())),
        tokens,
        rate_model: Some(rate_model(model)),
        one_hour: 0,
        model_calls: 0,
        cost,
        fast: false,
        ultrafast: false,
    }))
}

fn ordered(value: &Value) -> Value {
    match value {
        Value::Array(list) => Value::Array(list.iter().map(ordered).collect()),
        Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort_unstable();
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), ordered(&map[key])))
                    .collect(),
            )
        }
        _ => value.clone(),
    }
}

fn boundary_overlap(previous: &[Value], current: &[Value]) -> usize {
    if previous.is_empty() || current.is_empty() {
        return 0;
    }
    let first = &current[0]["timestamp"];
    if (first.is_number() || first.is_string())
        && !previous.iter().any(|event| &event["timestamp"] == first)
    {
        return 0;
    }
    let previous: Vec<_> = previous.iter().map(ordered).collect();
    let current: Vec<_> = current.iter().map(ordered).collect();
    (1..=previous.len().min(current.len()))
        .rev()
        .find(|&length| previous[previous.len() - length..] == current[..length])
        .unwrap_or(0)
}

fn read_scope(
    account: &str,
    scope: Option<(u64, u64)>,
    range: (i64, i64),
    mut read: impl FnMut(Value) -> Result<Value, Failure>,
) -> Result<Vec<Record>, Failure> {
    let mut total: Option<usize> = None;
    let mut pages = Vec::new();
    let mut previous = Vec::new();
    let mut raw_count = 0usize;
    for page in 1.. {
        let limit = total.map_or(1000, |total| {
            total
                .div_ceil(PAGE_SIZE)
                .saturating_mul(2)
                .saturating_add(1)
        });
        if page > limit {
            return Err(Failure::Invalid);
        }
        let mut body = json!({
            "page":page,"pageSize":PAGE_SIZE,"startDate":range.0.to_string(),"endDate":range.1.to_string()
        });
        if let Some((team, user)) = scope {
            body["teamId"] = team.into();
            body["userId"] = user.into();
        }
        let response = read(body)?;
        let object = response.as_object().ok_or(Failure::Invalid)?;
        let explicit_count = object.get("totalUsageEventsCount");
        if object.is_empty() || explicit_count.is_some() {
            let count = if let Some(count) = explicit_count {
                count
                    .as_u64()
                    .filter(|n| *n < (1 << 53))
                    .and_then(|count| usize::try_from(count).ok())
                    .ok_or(Failure::Invalid)?
            } else {
                0
            };
            if total.is_some_and(|known| known != count) {
                return Err(Failure::Invalid);
            }
            total = Some(count);
        }
        let events = if object.is_empty() || (object.len() == 1 && explicit_count.is_some()) {
            Vec::new()
        } else {
            object
                .get("usageEventsDisplay")
                .and_then(Value::as_array)
                .filter(|events| events.len() <= PAGE_SIZE)
                .cloned()
                .ok_or(Failure::Invalid)?
        };
        let overlap = boundary_overlap(&previous, &events);
        let normalized = events
            .iter()
            .map(|event| usage_event(event, scope.map(|(team, _)| team), range))
            .collect::<Result<Vec<_>, _>>()?;
        raw_count += events.len();
        let end = events.len() < PAGE_SIZE;
        pages.push((overlap, normalized));
        previous = events;
        if end {
            break;
        }
    }
    let mut to_remove = raw_count
        .checked_sub(total.unwrap_or(raw_count))
        .ok_or(Failure::Invalid)?;
    let mut occurrences = HashMap::<String, usize>::new();
    let mut records = Vec::new();
    for (overlap, page) in pages {
        let skip = overlap.min(to_remove);
        to_remove -= skip;
        for mut record in page.into_iter().skip(skip).flatten() {
            if let Some(hash) = record.key.take() {
                let occurrence = occurrences.entry(hash.clone()).or_default();
                record.key = Some(format!("cursor-account:{account}:{hash}:{occurrence}"));
                *occurrence += 1;
            }
            records.push(record);
        }
    }
    if to_remove == 0 {
        Ok(records)
    } else {
        Err(Failure::Invalid)
    }
}

#[derive(Deserialize, Serialize)]
struct Account {
    identity: String,
    since: i64,
    until: i64,
    fetched_at: i64,
    records: Vec<Record>,
}

#[derive(Default)]
struct Store {
    accounts: HashMap<String, Arc<Account>>,
    failures: HashMap<String, (i64, Failure)>,
    spans: HashMap<String, i64>,
    refreshing: HashSet<String>,
}

static STORES: LazyLock<Mutex<HashMap<PathBuf, Store>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static FINISHED: Condvar = Condvar::new();

fn snapshot(dir: &Path) -> Store {
    let mut accounts = fs::read(dir.join(CACHE_NAME))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<HashMap<String, Account>>(&bytes).ok())
        .unwrap_or_default();
    if let Some(node) = fs::read(dir.join(NODE_CACHE_NAME))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|root| root["version"] == 2)
    {
        if let (Some(strings), Some(entries)) =
            (node["strings"].as_array(), node["accounts"].as_object())
        {
            for (credential, account) in entries {
                if let Some(imported) = decode_node(account, strings) {
                    accounts.entry(credential.to_owned()).or_insert(imported);
                }
            }
        }
    }
    Store {
        accounts: accounts
            .into_iter()
            .map(|(key, account)| (key, Arc::new(account)))
            .collect(),
        ..Store::default()
    }
}

fn decode_node(value: &Value, strings: &[Value]) -> Option<Account> {
    let identity = value["accountKey"].as_str()?;
    if identity.len() != 64 || !identity.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut records = Vec::new();
    for row in value["records"].as_array()? {
        let row = row.as_array()?;
        let [stamp, model, session, input, read, write, output, cost, key] = row.as_slice() else {
            return None;
        };
        let at = |value: &Value| {
            strings
                .get(usize::try_from(value.as_u64()?).ok()?)?
                .as_str()
        };
        let model = at(model)?;
        records.push(Record {
            timestamp: stamp.as_i64()?,
            session: at(session)?.into(),
            model: model.into(),
            key: if key.is_null() {
                None
            } else {
                Some(key.as_str()?.to_owned())
            },
            tokens: [
                input.as_u64()?,
                read.as_u64()?,
                write.as_u64()?,
                output.as_u64()?,
                0,
            ],
            rate_model: Some(rate_model(model)),
            one_hour: 0,
            model_calls: 0,
            cost: if cost.is_null() {
                None
            } else {
                Some(cost.as_f64()?)
            },
            fast: false,
            ultrafast: false,
        });
    }
    Some(Account {
        identity: identity.into(),
        since: value["sinceMs"].as_i64()?,
        until: value["untilMs"].as_i64()?,
        fetched_at: value["fetchedAtMs"].as_i64()?,
        records,
    })
}

fn persist(dir: &Path, store: &Store) {
    let Ok(mut file) = tempfile::NamedTempFile::new_in(dir) else {
        return;
    };
    let snapshot: HashMap<_, _> = store
        .accounts
        .iter()
        .map(|(key, account)| (key, account.as_ref()))
        .collect();
    if serde_json::to_writer(&mut file, &snapshot).is_ok() {
        let _ = file.persist(dir.join(CACHE_NAME));
    }
}

/// Node's `ProviderCredentialStore.make("cursor", instance)` slot.
pub(crate) fn credential_slot(dir: &Path, instance: &str) -> std::path::PathBuf {
    let hash = digest(&format!("6:cursor{instance}"));
    dir.join("secrets")
        .join(format!("provider-auth-{hash}.bin"))
}

pub(crate) fn stored_key(dir: &Path, instance: &str) -> Option<String> {
    let path = credential_slot(dir, instance);
    let credentials: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    if credentials["version"] != 1
        || !credentials["backendUrl"].is_string()
        || !credentials["createdAtMs"].is_number()
        || credentials.get("apiKeyExpiresAtMs").is_some_and(|expires| {
            expires
                .as_f64()
                .is_none_or(|expires| expires <= now() as f64)
        })
    {
        return None;
    }
    credentials["apiKey"]
        .as_str()
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BillingDate {
    Text(String),
    Numeric(f64),
}

impl BillingDate {
    fn millis(self) -> Option<f64> {
        let value = match self {
            Self::Text(text) => text.trim().parse::<f64>().ok()?,
            Self::Numeric(value) => value,
        };
        (value.is_finite() && value > 0.0).then_some(value)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeriodUsage {
    billing_cycle_start: Option<BillingDate>,
    billing_cycle_end: Option<BillingDate>,
    plan_usage: Option<PlanUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlanUsage {
    total_percent_used: Option<f64>,
    auto_percent_used: Option<f64>,
    api_percent_used: Option<f64>,
}

fn monthly_windows(body: Value) -> Result<Vec<Value>, Failure> {
    let usage: PeriodUsage = serde_json::from_value(body).map_err(|_| Failure::Invalid)?;
    let Some(plan) = usage.plan_usage else {
        return Ok(Vec::new());
    };
    let end = usage.billing_cycle_end.and_then(BillingDate::millis);
    let start = usage.billing_cycle_start.and_then(BillingDate::millis);
    let reset = end.and_then(|millis| iso(millis as i64));
    let minutes = end
        .zip(start)
        .filter(|_| reset.is_some())
        .map(|(end, start)| ((end - start) / 60_000.0).round())
        .filter(|minutes| *minutes > 0.0);
    Ok([
        ("apiPercentUsed", "Other Models", plan.api_percent_used),
        ("autoPercentUsed", "Cursor Models", plan.auto_percent_used),
        ("totalPercentUsed", "Overall", plan.total_percent_used),
    ]
    .into_iter()
    .filter_map(|(id, label, used)| {
        let mut window =
            json!({"id":id,"kind":"monthly","label":label,"usedPercent":used?.clamp(0.0, 100.0)});
        if let Some(reset) = &reset {
            window["resetsAt"] = reset.as_str().into();
        }
        if let Some(minutes) = minutes {
            window["windowDurationMins"] = (minutes as u64).into();
        }
        Some(window)
    })
    .collect())
}

pub(super) fn usage_limits(
    dir: &Path,
    id: &str,
    instance: &Value,
    active: impl Fn() -> bool,
) -> Option<Value> {
    if !active() {
        return None;
    }
    let checked = iso(now());
    let unavailable = |reason: &str, message: Option<&str>| {
        let mut report = json!({"checkedAt":checked,"windows":[],"unavailable":{"reason":reason}});
        if let Some(message) = message {
            report["unavailable"]["message"] = message.into();
        }
        json!({"usageLimits":report})
    };
    let from_env = |key| {
        instance_environment(instance, key)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let token = from_env("CURSOR_AUTH_TOKEN");
    let key = token
        .is_none()
        .then(|| from_env("CURSOR_API_KEY").or_else(|| stored_key(dir, id)))
        .flatten();
    if token.is_none() && key.is_none() {
        return None;
    }
    let env_endpoint = from_env("CURSOR_API_ENDPOINT");
    let endpoint = instance["config"]["apiEndpoint"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(env_endpoint.as_deref())
        .unwrap_or(ENDPOINT);
    let endpoint = endpoint.strip_suffix('/').unwrap_or(endpoint);
    if key.is_some() && endpoint != ENDPOINT {
        return Some(unavailable(
            "unsupported",
            Some("Grok Build usage for an API key requires the default Cursor endpoint."),
        ));
    }
    let result = (|| {
        let url = url::Url::parse(endpoint).map_err(|_| Failure::Invalid)?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(Failure::Invalid);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let agent = ureq::AgentBuilder::new().redirects(0).build();
        if !active() {
            return Err(Failure::Invalid);
        }
        let token = match (token, key) {
            (Some(token), _) => token,
            (_, Some(key)) => request_at(
                &agent,
                ENDPOINT,
                EXCHANGE_ROUTE,
                &key,
                json!({}),
                Some(deadline),
            )?["accessToken"]
                .as_str()
                .filter(|token| !token.is_empty())
                .ok_or(Failure::Invalid)?
                .to_owned(),
            _ => return Err(Failure::Invalid),
        };
        if !active() {
            return Err(Failure::Invalid);
        }
        monthly_windows(request_at(
            &agent,
            endpoint,
            CURRENT_PERIOD_ROUTE,
            &token,
            json!({}),
            Some(deadline),
        )?)
    })();
    Some(match result {
        Ok(windows) if windows.is_empty() => unavailable("unsupported", None),
        Ok(windows) => json!({"usageLimits":{"checkedAt":checked,"windows":windows}}),
        Err(_) => unavailable(
            "probeFailed",
            Some("Grok Build could not read usage limits."),
        ),
    })
}

fn fetch_range(account: Option<&Account>, retention: i64, end: i64, span: i64) -> (i64, i64) {
    match account {
        Some(cache) if cache.until.saturating_sub(FETCH_OVERLAP) >= retention => {
            if cache.until < end || cache.since <= retention {
                let since = cache.until - FETCH_OVERLAP.min(span / 2);
                (since, end.min(since.saturating_add(span)))
            } else {
                (cache.since.saturating_sub(span).max(retention), cache.since)
            }
        }
        _ => (end.saturating_sub(span).max(retention), end),
    }
}

fn merge(
    account: Option<&Account>,
    identity: String,
    range: (i64, i64),
    mut fetched: Vec<Record>,
    at: i64,
    retention: i64,
) -> Account {
    let base = account
        .filter(|base| base.identity == identity && range.0 <= base.until && range.1 >= base.since);
    let older = base.is_some_and(|base| range.1 <= base.since);
    let kept = base
        .into_iter()
        .flat_map(|base| &base.records)
        .filter(|record| {
            record.timestamp >= retention && !(range.0..=range.1).contains(&record.timestamp)
        })
        .cloned();
    fetched.retain(|record| {
        record.timestamp >= retention && (range.0..=range.1).contains(&record.timestamp)
    });
    let records = if older {
        fetched.into_iter().chain(kept).collect()
    } else {
        kept.chain(fetched).collect()
    };
    Account {
        identity,
        since: base
            .map_or(range.0, |base| base.since.min(range.0))
            .max(retention),
        until: base.map_or(range.1, |base| base.until.max(range.1)),
        fetched_at: at,
        records,
    }
}

fn refresh(dir: &Path, credential: &str, key: &str, retention: i64) {
    let at = now();
    let retention = retention.min(at);
    let mut widening = true;
    let mut widened = false;
    loop {
        let (base, span) = {
            let stores = STORES.lock().unwrap_or_else(|error| error.into_inner());
            let store = &stores[dir];
            (
                store.accounts.get(credential).cloned(),
                store.spans.get(credential).copied().unwrap_or(i64::MAX),
            )
        };
        let range = fetch_range(base.as_deref(), retention, at, span);
        let outcome = account_read(key, range);
        let mut stores = STORES.lock().unwrap_or_else(|error| error.into_inner());
        let store = stores.get_mut(dir).expect("registered Cursor store");
        match outcome {
            Ok((identity, _)) if base.as_ref().is_some_and(|base| base.identity != identity) => {
                store.accounts.remove(credential);
                persist(dir, store);
            }
            Ok((identity, records)) => {
                let account = merge(base.as_deref(), identity, range, records, at, retention);
                let complete = account.since <= retention && account.until >= at;
                store
                    .accounts
                    .insert(credential.to_owned(), Arc::new(account));
                store.failures.remove(credential);
                persist(dir, store);
                if complete {
                    store.spans.remove(credential);
                    break;
                }
                widened = widening && span < i64::MAX;
                if widened {
                    store
                        .spans
                        .insert(credential.to_owned(), span.saturating_mul(2));
                }
            }
            Err(failure) => {
                store.spans.insert(
                    credential.to_owned(),
                    (range.1.saturating_sub(range.0) / 2).max(TTL),
                );
                if widened {
                    widening = false;
                    widened = false;
                    continue;
                }
                store.failures.insert(credential.to_owned(), (at, failure));
                break;
            }
        }
    }
}

fn source(
    dir: &Path,
    key: String,
    since: i64,
    retention: i64,
    await_refresh: bool,
) -> (PathBuf, Scan) {
    let credential = format!("api-key:{}", digest(&key));
    let at = now();
    let mut stores = STORES.lock().unwrap_or_else(|error| error.into_inner());
    let store = stores
        .entry(dir.to_owned())
        .or_insert_with(|| snapshot(dir));
    let recent_failure = store
        .failures
        .get(&credential)
        .is_some_and(|(when, _)| at - when < TTL);
    let fresh = store.accounts.get(&credential).is_some_and(|account| {
        account.since <= retention && at.saturating_sub(account.fetched_at) < TTL
    });
    let refresh_needed = !recent_failure && !fresh;
    if refresh_needed && store.refreshing.insert(credential.clone()) {
        let dir = dir.to_owned();
        let credential = credential.clone();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(|| refresh(&dir, &credential, &key, retention));
            let mut stores = STORES.lock().unwrap_or_else(|error| error.into_inner());
            let store = stores.get_mut(&dir).expect("registered Cursor store");
            if result.is_err() {
                store
                    .failures
                    .insert(credential.clone(), (now(), Failure::Invalid));
            }
            store.refreshing.remove(&credential);
            FINISHED.notify_all();
        });
    }
    if await_refresh && refresh_needed {
        stores = FINISHED
            .wait_while(stores, |stores| {
                stores[dir].refreshing.contains(&credential)
            })
            .unwrap_or_else(|error| error.into_inner());
    }
    let store = &stores[dir];
    let refreshing = !await_refresh && refresh_needed;
    let failure = (!refreshing)
        .then(|| store.failures.get(&credential).map(|(_, failure)| *failure))
        .flatten();
    let Some(account) = store.accounts.get(&credential) else {
        return (
            PathBuf::from("cursor-account"),
            Scan {
                refreshing,
                status: if refreshing { "ok" } else { "missing" },
                message: (!refreshing)
                    .then(|| failure.unwrap_or(Failure::Invalid).message().into()),
                ..Scan::default()
            },
        );
    };
    let records: Vec<_> = account
        .records
        .iter()
        .filter(|record| record.timestamp >= since)
        .cloned()
        .collect();
    (
        PathBuf::from(format!("cursor-account:{}", account.identity)),
        Scan {
            status: if failure.is_some() { "partial" } else { "ok" },
            message: failure.map(|failure| failure.message().into()),
            scanned: usize::from(!records.is_empty()),
            host_id: Some("cursor.com".into()),
            volume_id: Some(account.identity.clone()),
            refreshing,
            records,
            ..Scan::default()
        },
    )
}

pub(super) fn scan(
    dir: &Path,
    allowed: &[(String, Value)],
    since: i64,
    retention: i64,
    await_refresh: bool,
) -> Vec<(PathBuf, Scan)> {
    let mut credentials = HashSet::new();
    let mut sources: Vec<(PathBuf, Scan)> = Vec::new();
    let rank = |scan: &Scan| {
        if scan.status == "ok" && scan.host_id.is_some() {
            2
        } else if scan.refreshing {
            1
        } else {
            0
        }
    };
    for (id, instance) in allowed {
        let key = instance_environment(instance, "CURSOR_API_KEY")
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty())
            .or_else(|| stored_key(dir, id));
        let Some(key) = key.filter(|key| credentials.insert(digest(key))) else {
            continue;
        };
        let next = source(dir, key, since, retention, await_refresh);
        if let Some(same) = sources.iter_mut().find(|(path, _)| path == &next.0) {
            if rank(&next.1) > rank(&same.1) {
                *same = next;
            }
        } else {
            sources.push(next);
        }
    }
    sources
}
