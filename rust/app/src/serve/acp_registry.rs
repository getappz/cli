//! The ACP Registry catalog RPCs, as Node's `AcpRegistryCatalog`: `server.searchAcpRegistry`,
//! `server.prepareAcpRegistryAgent` and `server.uninstallAcpRegistryManagedBinary`; agent
//! management is in [`manage`].
use crate::provider_run::acp_registry as registry;
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use url::Url;

mod manage;
pub(crate) mod signin;
pub(crate) use manage::{AUTHENTICATION, opaque, text as bounded_text, web_url};
pub(super) use manage::{
    configure_provider, delete_session, import_session, list_providers, list_sessions, logout,
};

const SEARCH_MAX_AGE: Duration = Duration::from_secs(5 * 60);
const DEFAULT_SEARCH_LIMIT: usize = 20;
const MAX_AGENTS: usize = 512;
const MAX_QUERY: usize = 120;

static AGENT_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]*$").unwrap());
static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._+-]*$").unwrap());
const RUNNER_VERSION: &str = r"v?[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?";
static NPX_PACKAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)^(?:@[^/@\s]+/[^@\s]+|[a-z0-9][a-z0-9._-]*)@{RUNNER_VERSION}$"
    ))
    .unwrap()
});
static UVX_PACKAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)^[a-z0-9][a-z0-9._-]*(?:@|==){RUNNER_VERSION}$"
    ))
    .unwrap()
});
static PLATFORM_ENTRY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(darwin|linux|windows)-(aarch64|x86_64)(-musl)?$").unwrap());

struct Held {
    index: Value,
    fetched: Option<Instant>,
}

/// The index each state directory last fetched. A failed fetch keeps serving it.
static INDEX: LazyLock<Mutex<HashMap<PathBuf, Held>>> = LazyLock::new(Default::default);
/// Binaries prepared but not yet referenced by settings, which removal leaves in place once.
static PREPARED: LazyLock<Mutex<HashSet<(PathBuf, String)>>> = LazyLock::new(Default::default);
/// Prepare and removal of managed binaries run one at a time.
static INSTALLS: Mutex<()> = Mutex::new(());

pub(super) fn error(reason: &str, message: impl Into<String>) -> Value {
    json!({"_tag":"AcpRegistryOperationError","reason":reason,"message":message.into()})
}

/// `Err(Value::Null)` marks input the RPC schema would reject.
pub(super) type Reply = Result<Value, Value>;

fn base(dir: &Path) -> &Path {
    dir.parent().unwrap_or(dir)
}

fn text(value: &Value, max: usize) -> Option<&str> {
    value.as_str().filter(|value| value.chars().count() <= max)
}

fn trimmed(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.chars().count() <= max)
}

fn https(value: &Value) -> bool {
    text(value, 2048)
        .and_then(|url| Url::parse(url).ok())
        .is_some_and(|url| {
            url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
        })
}

fn optional(value: &Value, valid: impl Fn(&Value) -> bool) -> bool {
    value.is_null() || valid(value)
}

fn arguments(value: &Value) -> bool {
    optional(value, |args| {
        args.as_array().is_some_and(|args| {
            args.len() <= 64 && args.iter().all(|arg| text(arg, 1024).is_some())
        })
    })
}

fn environment(value: &Value) -> bool {
    optional(value, |env| {
        env.as_object().is_some_and(|env| {
            env.iter()
                .all(|(name, value)| name.chars().count() <= 256 && text(value, 1024).is_some())
        })
    })
}

fn package(value: &Value, pattern: &Regex) -> bool {
    optional(value, |entry| {
        text(&entry["package"], 256).is_some_and(|package| pattern.is_match(package))
            && arguments(&entry["args"])
            && environment(&entry["env"])
    })
}

/// Node's `AcpRegistryAgent` schema; an agent that fails it is left out of the index.
fn valid_agent(agent: &Value) -> bool {
    let distribution = &agent["distribution"];
    text(&agent["id"], 128).is_some_and(|id| AGENT_ID.is_match(id))
        && trimmed(&agent["name"], 160).is_some()
        && trimmed(&agent["version"], 128).is_some_and(|version| VERSION.is_match(version))
        && text(&agent["description"], 1024).is_some()
        && optional(&agent["authors"], |authors| {
            authors.as_array().is_some_and(|authors| {
                authors.len() <= 16 && authors.iter().all(|author| text(author, 256).is_some())
            })
        })
        && optional(&agent["license"], |license| text(license, 128).is_some())
        && ["website", "repository", "icon"]
            .iter()
            .all(|field| optional(&agent[*field], https))
        && distribution.is_object()
        && optional(&distribution["binary"], |binary| {
            binary.as_object().is_some_and(|targets| {
                targets.values().all(|target| {
                    https(&target["archive"])
                        && text(&target["cmd"], 1024).is_some()
                        && optional(&target["sha256"], |hash| {
                            hash.as_str().is_some_and(|hash| {
                                hash.len() == 64
                                    && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                            })
                        })
                        && arguments(&target["args"])
                        && environment(&target["env"])
                })
            })
        })
        && package(&distribution["npx"], &NPX_PACKAGE)
        && package(&distribution["uvx"], &UVX_PACKAGE)
}

/// Node's index envelope, with each agent decoded on its own.
fn decode_index(index: Value) -> Option<Value> {
    let version = trimmed(&index["version"], 128).filter(|version| VERSION.is_match(version))?;
    let agents = index["agents"]
        .as_array()
        .filter(|agents| agents.len() <= MAX_AGENTS)?;
    let agents: Vec<_> = agents
        .iter()
        .filter(|agent| valid_agent(agent))
        .cloned()
        .collect();
    Some(json!({"version":version,"agents":agents}))
}

pub(super) fn fetch_live() -> Result<Value, String> {
    let response = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(30))
        .build()
        .get(registry::INDEX_URL)
        .call()
        .map_err(|_| "Could not fetch the official ACP Registry index")?;
    registry::read_index(response.into_reader())
}

fn write_cache(base: &Path, index: &Value) {
    let path = registry::index_cache(base);
    let Some(parent) = path.parent() else { return };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let temporary = parent.join(format!(
        "registry.json.{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    if fs::write(&temporary, index.to_string()).is_ok() && fs::rename(&temporary, &path).is_err() {
        let _ = fs::remove_file(&temporary);
    }
}

fn read_cache(base: &Path) -> Option<Value> {
    let file = fs::File::open(registry::index_cache(base)).ok()?;
    decode_index(registry::read_index(file).ok()?)
}

/// Node's `recentRegistry` (with `max_age`) and `refreshRegistry` (without): fetches the index,
/// or falls back to the one held in memory, then the cached file.
fn index(
    dir: &Path,
    max_age: Option<Duration>,
    fetch: &dyn Fn() -> Result<Value, String>,
) -> Reply {
    let mut held = INDEX.lock().unwrap_or_else(|error| error.into_inner());
    if let (Some(max_age), Some(current)) = (max_age, held.get(dir))
        && current.fetched.is_some_and(|at| at.elapsed() < max_age)
    {
        return Ok(current.index.clone());
    }
    match fetch().ok().and_then(decode_index) {
        Some(index) => {
            write_cache(base(dir), &index);
            held.insert(
                dir.to_owned(),
                Held {
                    index: index.clone(),
                    fetched: Some(Instant::now()),
                },
            );
            Ok(index)
        }
        None => {
            if let Some(current) = held.get(dir) {
                return Ok(current.index.clone());
            }
            let cached = read_cache(base(dir)).ok_or_else(|| {
                error(
                    "registry_unavailable",
                    format!(
                        "Could not fetch ACP Registry index from {}.",
                        registry::INDEX_URL
                    ),
                )
            })?;
            held.insert(
                dir.to_owned(),
                Held {
                    index: cached.clone(),
                    fetched: None,
                },
            );
            Ok(cached)
        }
    }
}

/// The distribution `auto` selects: a binary for this host, else npx, else uvx.
fn distribution(agent: &Value) -> Option<(&'static str, &Value)> {
    let dist = &agent["distribution"];
    registry::binary_targets()
        .iter()
        .find_map(|target| {
            Some(dist["binary"].get(target.as_str())?).filter(|entry| entry.is_object())
        })
        .map(|entry| ("binary", entry))
        .or_else(|| dist["npx"].is_object().then(|| ("npx", &dist["npx"])))
        .or_else(|| dist["uvx"].is_object().then(|| ("uvx", &dist["uvx"])))
}

/// Node's `searchRank`: lower ranks first; `None` does not match.
fn rank(agent: &Value, query: &str) -> Option<u8> {
    let normalized = query.trim().to_lowercase();
    if normalized.is_empty() {
        return Some(100);
    }
    let lower = |key: &str| agent[key].as_str().unwrap_or_default().to_lowercase();
    let (id, name, description) = (lower("id"), lower("name"), lower("description"));
    let authors = agent["authors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let terms: Vec<_> = normalized.split_whitespace().collect();
    if id == normalized || name == normalized {
        return Some(0);
    }
    if id.starts_with(&normalized) || name.starts_with(&normalized) {
        return Some(10);
    }
    let identity = format!("{id} {name}");
    let tokens: Vec<_> = identity
        .split(|ch: char| !(ch.is_ascii_lowercase() || ch.is_ascii_digit()))
        .filter(|token| !token.is_empty())
        .collect();
    let every = |matches: &dyn Fn(&str) -> bool| terms.iter().all(|term| matches(term));
    if every(&|term| tokens.iter().any(|token| token.starts_with(term))) {
        return Some(20);
    }
    if every(&|term| id.contains(term) || name.contains(term)) {
        return Some(30);
    }
    if every(&|term| authors.contains(term)) {
        return Some(40);
    }
    let all = format!("{id} {name} {authors} {description}");
    every(&|term| all.contains(term)).then_some(50)
}

/// `server.searchAcpRegistry`.
pub(super) fn search(
    dir: &Path,
    payload: &Value,
    fetch: &dyn Fn() -> Result<Value, String>,
    runner: &dyn Fn(&str) -> bool,
) -> Reply {
    let query = text(&payload["query"], usize::MAX)
        .map(str::trim)
        .filter(|query| query.chars().count() <= MAX_QUERY)
        .ok_or(Value::Null)?;
    let limit = match &payload["limit"] {
        Value::Null => DEFAULT_SEARCH_LIMIT,
        limit => limit
            .as_u64()
            .filter(|limit| (1..=MAX_AGENTS as u64).contains(limit))
            .ok_or(Value::Null)? as usize,
    };
    let index = index(dir, Some(SEARCH_MAX_AGE), fetch)?;
    let mut runners = HashMap::new();
    let mut ranked = Vec::new();
    for agent in index["agents"].as_array().into_iter().flatten() {
        let (Some((kind, entry)), Some(rank)) = (distribution(agent), rank(agent, query)) else {
            continue;
        };
        if kind != "binary" && !*runners.entry(kind).or_insert_with(|| runner(kind)) {
            continue;
        }
        ranked.push((rank, agent, kind, entry));
    }
    let name = |agent: &Value| agent["name"].as_str().unwrap_or_default().to_lowercase();
    ranked.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| name(left.1).cmp(&name(right.1)))
            .then_with(|| left.1["id"].as_str().cmp(&right.1["id"].as_str()))
    });
    let or_null = |value: &Value| {
        if value.is_null() {
            Value::Null
        } else {
            value.clone()
        }
    };
    let agents: Vec<_> = ranked
        .into_iter()
        .take(limit)
        .map(|(_, agent, kind, entry)| {
            json!({
                "id":agent["id"],"name":agent["name"],"version":agent["version"],
                "description":agent["description"],
                "authors":if agent["authors"].is_array() { agent["authors"].clone() } else { json!([]) },
                "license":or_null(&agent["license"]),"website":or_null(&agent["website"]),
                "repository":or_null(&agent["repository"]),"icon":or_null(&agent["icon"]),
                "distribution":kind,
                "integrity":if kind == "binary" && entry["sha256"].is_string() { "sha256" } else { "registry" },
            })
        })
        .collect();
    Ok(json!({"agents":agents}))
}

fn agent_id(payload: &Value) -> Result<&str, Value> {
    trimmed(&payload["agentId"], 128)
        .filter(|id| AGENT_ID.is_match(id))
        .ok_or(Value::Null)
}

/// Node's `disallowedDriverReason` for the ACP Registry driver.
fn policy_block() -> Option<String> {
    let (_, policy) = crate::policy_cli::installed_policy().ok()??;
    let allowed = policy["limits"]["providers"]["allowedDrivers"].as_array()?;
    if allowed.iter().any(|driver| driver == "acpRegistry") {
        return None;
    }
    let organization = policy["organization"].as_str().map_or_else(
        || "Your organization".to_owned(),
        |name| format!("{name}'s"),
    );
    Some(format!(
        "{organization} policy does not allow the ACP Registry provider."
    ))
}

fn host() -> String {
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        os => os,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        arch => arch,
    };
    format!("{platform}-{arch}")
}

/// `server.prepareAcpRegistryAgent`: fetches the latest index and installs the agent's
/// distribution as a launch would.
pub(super) fn prepare(
    dir: &Path,
    payload: &Value,
    fetch: &dyn Fn() -> Result<Value, String>,
    runner: &dyn Fn(&str) -> bool,
    active: &impl Fn() -> bool,
) -> Reply {
    let id = agent_id(payload)?;
    if let Some(blocked) = policy_block() {
        return Err(error("install_failed", blocked));
    }
    let index = index(dir, None, fetch)?;
    let agent = index["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|agent| agent["id"] == id)
        .ok_or_else(|| {
            error(
                "agent_not_found",
                format!("ACP Registry does not contain agent '{id}'."),
            )
        })?;
    let (kind, _) = distribution(agent).ok_or_else(|| {
        error(
            "unsupported_distribution",
            format!(
                "ACP Registry agent {id} has no compatible distribution for {}.",
                host()
            ),
        )
    })?;
    if kind != "binary" && !runner(kind) {
        let manager = if kind == "npx" { "npm" } else { "uv" };
        return Err(error(
            "runner_unavailable",
            format!(
                "ACP Registry agent {id} requires '{manager}', but it is not available on this environment's PATH."
            ),
        ));
    }
    let _install = INSTALLS.lock().unwrap_or_else(|error| error.into_inner());
    let prepared = registry::prepare(base(dir), id, &index, &[], active).map_err(|detail| {
        error(
            "install_failed",
            format!("Could not install ACP Registry agent {id}: {detail}"),
        )
    })?;
    if prepared == "binary" {
        PREPARED
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert((dir.to_owned(), id.to_owned()));
    }
    Ok(json!({"agentId":id,"version":agent["version"],"distribution":prepared,"prepared":true}))
}

/// `server.uninstallAcpRegistryManagedBinary`: removes an agent's downloaded binaries unless a
/// provider instance uses them or they were just prepared.
pub(super) fn uninstall(dir: &Path, payload: &Value) -> Reply {
    let id = text(&payload["agentId"], 128)
        .filter(|id| AGENT_ID.is_match(id))
        .ok_or(Value::Null)?;
    let _install = INSTALLS.lock().unwrap_or_else(|error| error.into_inner());
    let settings = super::rpc_config::effective_saved_settings(dir);
    let referenced = settings["providerInstances"]
        .as_object()
        .into_iter()
        .flatten()
        .any(|(_, instance)| {
            instance["driver"] == "acpRegistry"
                && instance["config"]["source"] != "local"
                && instance["config"]["agentId"].as_str().map(str::trim) == Some(id)
        });
    let mut prepared = PREPARED.lock().unwrap_or_else(|error| error.into_inner());
    let key = (dir.to_owned(), id.to_owned());
    if referenced {
        prepared.remove(&key);
        return Ok(json!({"agentId":id,"removed":false}));
    }
    if prepared.contains(&key) {
        return Ok(json!({"agentId":id,"removed":false}));
    }
    drop(prepared);
    let root = base(dir).join("tools").join(id);
    if !root.is_dir() {
        return Ok(json!({"agentId":id,"removed":false}));
    }
    let failed = || {
        error(
            "install_failed",
            format!("Could not remove managed binaries for ACP Registry agent {id}."),
        )
    };
    let mut removed = false;
    let entries = |path: &Path| -> Result<Vec<(String, PathBuf)>, Value> {
        fs::read_dir(path)
            .map_err(|_| failed())?
            .map(|entry| {
                let entry = entry.map_err(|_| failed())?;
                Ok((
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.path(),
                ))
            })
            .collect()
    };
    for (_, version) in entries(&root)? {
        if !version.is_dir() {
            continue;
        }
        for (name, path) in entries(&version)? {
            if PLATFORM_ENTRY.is_match(&name) {
                fs::remove_dir_all(&path)
                    .or_else(|_| fs::remove_file(&path))
                    .map_err(|_| failed())?;
                removed = true;
            }
        }
        if entries(&version)?.is_empty() {
            fs::remove_dir(&version).map_err(|_| failed())?;
        }
    }
    if entries(&root)?.is_empty() {
        fs::remove_dir(&root).map_err(|_| failed())?;
    }
    Ok(json!({"agentId":id,"removed":removed}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(id: &str, name: &str, description: &str, distribution: Value) -> Value {
        json!({"id":id,"name":name,"version":"1.0.0","description":description,
            "authors":["Fixture Labs"],"distribution":distribution})
    }

    fn binary() -> Value {
        let targets: serde_json::Map<_, _> = registry::binary_targets()
            .into_iter()
            .map(|target| (target, json!({"archive":"https://example.test/agent.zip","cmd":"agent","sha256":"a".repeat(64)})))
            .collect();
        json!({"binary":targets})
    }

    fn fixture_index() -> Value {
        json!({"version":"1.0.0","agents":[
            agent("zeta", "Zeta Agent", "writes code", binary()),
            agent("alpha-code", "Alpha", "a coding agent", json!({"npx":{"package":"@scope/alpha@1.2.3"}})),
            agent("uv-only", "Python Helper", "coding in python", json!({"uvx":{"package":"helper==1.0.0"}})),
            agent("unpinned", "Unpinned", "coding", json!({"npx":{"package":"latest-agent"}})),
            agent("Bad-ID", "Bad", "coding", binary()),
            agent("elsewhere", "Elsewhere", "coding", json!({"binary":{"plan9-mips":{"archive":"https://example.test/a.zip","cmd":"a"}}})),
        ]})
    }

    #[test]
    fn search_ranks_filters_and_shapes_agents_like_node() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("userdata");
        let fetch = || Ok(fixture_index());
        let all = |_: &str| true;
        let result = search(&state, &json!({"query":"  "}), &fetch, &all).unwrap();
        let ids: Vec<_> = result["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|agent| agent["id"].clone())
            .collect();
        // Invalid agents are dropped; ties sort by name, then id.
        assert_eq!(ids, ["alpha-code", "uv-only", "zeta"]);
        let zeta = &result["agents"][2];
        assert_eq!(zeta["distribution"], "binary");
        assert_eq!(zeta["integrity"], "sha256");
        assert_eq!(zeta["license"], Value::Null);
        assert_eq!(result["agents"][0]["integrity"], "registry");

        let ranked = search(&state, &json!({"query":"code"}), &fetch, &all).unwrap();
        let ids: Vec<_> = ranked["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|agent| agent["id"].clone())
            .collect();
        // A token prefix (alpha-code) outranks a description match; "coding" is no match.
        assert_eq!(ids, ["alpha-code", "zeta"]);
        let exact = search(
            &state,
            &json!({"query":"Zeta Agent","limit":1}),
            &fetch,
            &all,
        )
        .unwrap();
        assert_eq!(exact["agents"][0]["id"], "zeta");
        assert_eq!(exact["agents"].as_array().unwrap().len(), 1);

        // Without uv, uvx agents are hidden.
        let no_uv = |kind: &str| kind != "uvx";
        let hidden = search(&state, &json!({"query":"python"}), &fetch, &no_uv).unwrap();
        assert_eq!(hidden["agents"], json!([]));

        for payload in [
            json!({}),
            json!({"query":"x".repeat(121)}),
            json!({"query":"a","limit":0}),
            json!({"query":"a","limit":513}),
        ] {
            assert_eq!(
                search(&state, &payload, &fetch, &all),
                Err(Value::Null),
                "{payload}"
            );
        }
    }

    #[test]
    fn the_index_falls_back_to_memory_then_the_cached_file() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("userdata");
        let offline = || Err::<Value, String>("offline".into());
        let error = index(&state, None, &offline).unwrap_err();
        assert_eq!(error["reason"], "registry_unavailable");
        // A fetched index is cached on disk for launches and later fallbacks.
        index(&state, None, &|| Ok(fixture_index())).unwrap();
        assert!(registry::index_cache(dir.path()).is_file());
        assert_eq!(
            index(&state, None, &offline).unwrap()["agents"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        INDEX.lock().unwrap().remove(&state);
        assert_eq!(index(&state, None, &offline).unwrap()["version"], "1.0.0");
        // A fresh index answers searches without fetching again.
        index(&state, None, &|| Ok(fixture_index())).unwrap();
        let unreachable = || -> Result<Value, String> { panic!("fetched a fresh index") };
        index(&state, Some(SEARCH_MAX_AGE), &unreachable).unwrap();
        INDEX.lock().unwrap().remove(&state);
    }

    #[test]
    fn prepare_reports_missing_agents_runners_and_policy() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("userdata");
        let fetch = || Ok(fixture_index());
        let none = |_: &str| false;
        let missing = prepare(&state, &json!({"agentId":"nobody"}), &fetch, &none, &|| {
            true
        })
        .unwrap_err();
        assert_eq!(
            missing,
            error(
                "agent_not_found",
                "ACP Registry does not contain agent 'nobody'."
            )
        );
        let runner = prepare(
            &state,
            &json!({"agentId":"alpha-code"}),
            &fetch,
            &none,
            &|| true,
        )
        .unwrap_err();
        assert_eq!(runner["reason"], "runner_unavailable");
        assert!(
            runner["message"]
                .as_str()
                .unwrap()
                .contains("requires 'npm'")
        );
        let unsupported = prepare(
            &state,
            &json!({"agentId":"elsewhere"}),
            &fetch,
            &none,
            &|| true,
        )
        .unwrap_err();
        assert_eq!(unsupported["reason"], "unsupported_distribution");
        assert_eq!(
            prepare(&state, &json!({"agentId":"Bad ID"}), &fetch, &none, &|| {
                true
            }),
            Err(Value::Null)
        );
        let policy =
            json!({"organization":"Corp","limits":{"providers":{"allowedDrivers":["codex"]}}});
        let blocked = crate::policy_cli::with_test_policy(Some(policy), || {
            prepare(&state, &json!({"agentId":"zeta"}), &fetch, &none, &|| true).unwrap_err()
        });
        assert_eq!(
            blocked,
            error(
                "install_failed",
                "Corp's policy does not allow the ACP Registry provider."
            )
        );
        INDEX.lock().unwrap().remove(&state);
    }

    #[test]
    fn uninstall_removes_only_unreferenced_platform_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("userdata");
        fs::create_dir_all(&state).unwrap();
        let root = dir.path().join("tools/fixture");
        for path in [
            "1.0.0/windows-x86_64/agent",
            "1.0.0/linux-aarch64-musl/agent",
            "2.0.0/notes/keep",
        ] {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::write(root.join(path), "").unwrap();
        }
        fs::write(
            state.join("settings.json"),
            json!({"providerInstances":{"acp":{
            "driver":"acpRegistry","config":{"source":"registry","agentId":" fixture "}}}})
            .to_string(),
        )
        .unwrap();
        let payload = json!({"agentId":"fixture"});
        assert_eq!(uninstall(&state, &payload).unwrap()["removed"], false);
        assert!(root.join("1.0.0/windows-x86_64/agent").is_file());

        fs::write(state.join("settings.json"), "{}").unwrap();
        PREPARED
            .lock()
            .unwrap()
            .insert((state.clone(), "fixture".into()));
        assert_eq!(uninstall(&state, &payload).unwrap()["removed"], false);
        PREPARED
            .lock()
            .unwrap()
            .remove(&(state.clone(), "fixture".into()));

        assert_eq!(
            uninstall(&state, &payload).unwrap(),
            json!({"agentId":"fixture","removed":true})
        );
        assert!(!root.join("1.0.0").exists());
        assert!(root.join("2.0.0/notes/keep").is_file());
        assert_eq!(
            uninstall(&state, &json!({"agentId":"absent"})).unwrap()["removed"],
            false
        );
        assert_eq!(
            uninstall(&state, &json!({"agentId":"../x"})),
            Err(Value::Null)
        );
    }
}
