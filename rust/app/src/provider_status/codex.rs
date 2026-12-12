//! The status of a Codex instance: a port of `makePendingCodexProvider`, `checkCodexProviderStatus`
//! and `probeCodexAppServerProvider` (apps/server/src/provider/CodexProvider.ts).
//!
//! Not ported: the usage limits, and Node's wait for Codex's own startup work before stopping
//! it. Node asks for skills, models and config at once; Rust asks in turn, within the same
//! deadline. A probe also launches `app-server` without Node's `-c thread_unload_delay_secs=0`,
//! as every Rust app-server does.
use super::{
    Ran,
    codex_models::{self, Options},
    environment_value, run_cli,
};
use crate::provider_run::{self, APP_SERVER_TIMED_OUT, run_initialized};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    cell::Cell,
    env,
    path::Path,
    process::Command,
    sync::LazyLock,
    thread,
    time::{Duration, Instant, SystemTime},
};

mod subscription;

const PROBE_TIMEOUT_MS: u64 = 20_000;
const VERSION_TIMEOUT_MS: u64 = 4_000;
/// `CODEX_DISCOVERY_MARGIN_MS`: optional requests end this long before the probe's own timeout.
const DISCOVERY_MARGIN: Duration = Duration::from_millis(250);
/// `CODEX_CONFIG_PROBE_TIMEOUT_MS` and `CODEX_CATALOG_REFRESH_TIMEOUT_MS`.
const CONFIG_TIMEOUT: Duration = Duration::from_millis(3_000);
const CATALOG_REFRESH_TIMEOUT: Duration = Duration::from_millis(3_000);
const CATALOG_REFRESH_POLL: Duration = Duration::from_millis(100);

/// How a probe of `codex app-server` can fail.
pub(super) enum Failure {
    Spawn,
    TimedOut,
    Other(String),
}

/// What `initialize`, `account/read`, `config/read` and `account/rateLimits/read` answered.
#[derive(Default)]
pub(super) struct Probe {
    version: Option<String>,
    account: Value,
    endpoint: Option<String>,
    plan_type: Option<String>,
    account_id: Option<String>,
    /// Codex's models, or `None` when they did not arrive in time.
    models: Option<Vec<Value>>,
    skills: Vec<Value>,
    options: Options,
}

/// What an answered probe lists besides its status.
#[derive(Clone, Default)]
struct Listing {
    models: Vec<Value>,
    skills: Vec<Value>,
    options: Options,
    subscription: Option<subscription::Catalog>,
}

/// The provider fields a probe decides: Node's `ProviderProbeResult` without usage limits, and
/// the models and skills of an answered probe.
#[derive(Clone)]
pub(crate) struct Status {
    installed: bool,
    version: Option<String>,
    state: &'static str,
    auth: Value,
    message: Option<String>,
    listing: Option<Listing>,
}

impl Status {
    fn new(installed: bool, state: &'static str, message: impl Into<String>) -> Self {
        Self {
            installed,
            version: None,
            state,
            auth: json!({"status":"unknown"}),
            message: Some(message.into()),
            listing: None,
        }
    }

    /// The manifest's current models that the installed CLI is too old to list, given `models`.
    pub(crate) fn update_required(&self, models: &Value) -> Vec<Value> {
        if self
            .listing
            .as_ref()
            .is_some_and(|listing| listing.subscription.is_some())
        {
            return Vec::new();
        }
        codex_models::update_required(self.version.as_deref(), models)
    }

    /// The `models`, `skills` and `slashCommands` of an entry whose pending `models` are
    /// `custom_rows`; `None` when the probe failed, and the entry keeps its pending lists.
    pub(crate) fn listing(&self, custom_rows: &Value) -> Option<(Value, Value, Value)> {
        let listing = self.listing.as_ref()?;
        let native = codex_models::listed(&listing.models, custom_rows, &listing.options);
        let mut slash_commands = codex_models::slash_commands();
        let models = match &listing.subscription {
            Some(catalog) => {
                slash_commands
                    .as_array_mut()
                    .unwrap()
                    .retain(|command| command["name"] != "feedback");
                catalog.listed(&native)
            }
            None => native,
        };
        Some((models.into(), listing.skills.clone().into(), slash_commands))
    }

    /// `makePendingCodexProvider`: what an instance reports until a probe has answered.
    pub(crate) fn pending(enabled: bool) -> Self {
        Self::new(
            false,
            "warning",
            if enabled {
                "Codex provider status has not been checked in this session yet."
            } else {
                "Codex is disabled in Appz Studio settings."
            },
        )
    }

    /// The fields of a catalog entry; Node's `buildServerProvider` reports a disabled instance
    /// as `disabled` whatever the probe said.
    pub(crate) fn fields(&self, enabled: bool, checked_at: &str) -> Value {
        let mut fields = json!({
            "installed":self.installed,"version":self.version,
            "status":if enabled { self.state } else { "disabled" },
            "auth":self.auth,"checkedAt":checked_at,
        });
        if let Some(message) = &self.message {
            fields["message"] = message.as_str().into();
        }
        if self.auth["subscriptionSharing"] == true {
            fields["usageLimits"] = json!({
                "checkedAt": checked_at, "windows": [],
                "unavailable": {"reason":"unsupported",
                    "message":"ChatGPT tracks subscription usage across connected apps. Open Usage settings with the account you connected to Codex."},
                "externalUsage": {"label":"ChatGPT usage", "url":"https://chatgpt.com/#settings/Usage"},
            });
        }
        fields
    }
}

/// `checkCodexProviderStatus` after the probe: `binary` is the configured executable and `home`
/// the configured, expanded `homePath`. `cli_version` is `<binary> --version`, run only when the
/// probe failed.
pub(super) fn status(
    binary: &str,
    home: Option<&str>,
    outcome: Result<Probe, Failure>,
    cli_version: impl FnOnce() -> Option<String>,
) -> Status {
    match outcome {
        Err(Failure::Spawn) => Status::new(
            false,
            "error",
            format!(
                "Could not start Codex CLI (`{binary}`). Check Settings → Providers → Codex → Binary path on the server.{}",
                if binary == "codex" {
                    " Installing ChatGPT or Codex desktop may not add codex to PATH."
                } else {
                    " Make sure the configured executable exists and can be run."
                }
            ),
        ),
        Err(Failure::TimedOut) => Status::new(
            true,
            "error",
            "Timed out while checking Codex app-server provider status.",
        ),
        Err(Failure::Other(error)) => Status {
            version: cli_version(),
            ..Status::new(
                true,
                "error",
                format!("Codex app-server provider probe failed: {error}."),
            )
        },
        Ok(probe) => {
            let (state, mut auth, message) = account_status(&probe, home);
            if let Some(endpoint) = &probe.endpoint {
                auth["endpoint"] = endpoint.as_str().into();
            }
            let (state, message) = match (&probe.models, message) {
                (_, Some(message)) => (
                    if probe.models.is_none() {
                        "warning"
                    } else {
                        state
                    },
                    Some(message),
                ),
                (None, None) => (
                    "warning",
                    Some("Codex did not return its model catalog in time.".to_owned()),
                ),
                (Some(_), None) => (state, None),
            };
            Status {
                installed: true,
                version: probe.version,
                state,
                auth,
                message,
                listing: Some(Listing {
                    models: probe.models.unwrap_or_default(),
                    skills: probe.skills,
                    options: probe.options,
                    subscription: None,
                }),
            }
        }
    }
}

/// `accountProbeStatus`.
fn account_status(probe: &Probe, home: Option<&str>) -> (&'static str, Value, Option<String>) {
    let response = &probe.account;
    let account = &response["account"];
    let kind = account["type"].as_str().filter(|kind| !kind.is_empty());
    let email = account["email"]
        .as_str()
        .filter(|email| kind == Some("chatgpt") && !email.is_empty());
    let workspace = probe
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let mut auth = json!({"status":if account.is_object() { "authenticated" } else { "unknown" }});
    for (key, value) in [
        ("type", kind),
        ("label", auth_label(account, probe.plan_type.as_deref())),
        ("email", email),
        ("workspaceId", workspace),
    ] {
        if let Some(value) = value {
            auth[key] = value.into();
        }
    }
    if !account.is_object() && response["requiresOpenaiAuth"] == true {
        let message = match home {
            Some(home) => format!(
                "Codex CLI is not authenticated. Run `codex login` with CODEX_HOME set to {} and try again.",
                json!(home)
            ),
            None => "Codex CLI is not authenticated. Run `codex login` and try again.".into(),
        };
        return ("error", json!({"status":"unauthenticated"}), Some(message));
    }
    ("ready", auth, None)
}

/// `codexAccountAuthLabel`. The cached login token gives the plan `account/read` reports; the
/// usage read asks the backend, so its plan wins unless it is `unknown`.
fn auth_label(account: &Value, usage_plan: Option<&str>) -> Option<&'static str> {
    match account["type"].as_str()? {
        "apiKey" => Some("OpenAI API Key"),
        "amazonBedrock" => Some("Amazon Bedrock"),
        "chatgpt" => usage_plan
            .filter(|plan| *plan != "unknown")
            .and_then(plan_label)
            .or_else(|| plan_label(account["planType"].as_str()?)),
        _ => None,
    }
}

/// `codexPlanLabel`.
fn plan_label(plan: &str) -> Option<&'static str> {
    Some(match plan {
        "free" => "ChatGPT Free Subscription",
        "go" => "ChatGPT Go Subscription",
        "plus" => "ChatGPT Plus Subscription",
        "pro" => "ChatGPT Pro 200 Subscription",
        "prolite" => "ChatGPT Pro 100 Subscription",
        "promax" => "ChatGPT Pro 500 Subscription",
        "self_serve_business_prolite" => "ChatGPT Business Premium Subscription",
        "team" | "self_serve_business_usage_based" | "business" => "ChatGPT Business Subscription",
        "ent26" | "enterprise_cbp_automation" | "enterprise_cbp_usage_based" | "enterprise" => {
            "ChatGPT Enterprise Subscription"
        }
        "edu" | "edu_plus" | "edu_pro" => "ChatGPT Edu Subscription",
        "unknown" => "ChatGPT Subscription",
        _ => return None,
    })
}

/// `codexRouteBaseUrl`: `Some(None)` is Codex's auth-dependent OpenAI default and `None` a route
/// that cannot be read, including a config that does not have the shape Node decodes.
fn route_base_url(config: &Value) -> Option<Option<&str>> {
    fn text(value: &Value) -> Option<Option<&str>> {
        match value {
            Value::Null => Some(None),
            Value::String(text) => Some(Some(text)),
            _ => None,
        }
    }
    if !config.is_object() {
        return None;
    }
    let routes = match config.get("model_providers") {
        None => None,
        Some(Value::Object(routes)) => Some(routes),
        Some(_) => return None,
    };
    if routes.is_some_and(|routes| {
        routes
            .values()
            .any(|route| !route.is_object() || text(&route["base_url"]).is_none())
    }) {
        return None;
    }
    let provider = text(&config["model_provider"])?.unwrap_or("openai");
    let openai = text(&config["openai_base_url"])?;
    if provider == "openai" {
        return Some(openai.filter(|url| !url.is_empty()));
    }
    text(&routes?.get(provider)?["base_url"])
}

/// `routesToNativeOpenai`.
fn routes_to_native_openai(config: &Value) -> bool {
    match route_base_url(config) {
        None => false,
        Some(None) => true,
        Some(Some(url)) => url::Url::parse(url).is_ok_and(|url| {
            url.scheme() == "https"
                && matches!(url.host_str(), Some("api.openai.com" | "chatgpt.com"))
        }),
    }
}

/// `codexCustomEndpoint`: the origin Codex sends model requests to, if it is not OpenAI's.
fn custom_endpoint(config: &Value) -> Option<String> {
    let url = url::Url::parse(route_base_url(config)??).ok()?;
    (matches!(url.scheme(), "http" | "https") && !routes_to_native_openai(config))
        .then(|| url.origin().ascii_serialization())
}

fn timeout(default: u64) -> Duration {
    super::probe_timeout("CODEX", default)
}

/// `initialize.userAgent` is `<product>/<version> ...`.
fn user_agent_version(user_agent: &str) -> Option<String> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/(\S+)").unwrap());
    VERSION
        .captures(user_agent)
        .map(|found| found[1].to_owned())
}

/// `CODEX_CLI_VERSION_PATTERN`: `codex-cli 0.159.0`, `codex-cli 0.160.0-alpha.1` or a bare version.
fn cli_version_in(output: &str) -> Option<String> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|\s)v?([0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?)(?:\s|$)").unwrap()
    });
    VERSION.captures(output).map(|found| found[1].to_owned())
}

/// `probeCodexCliVersion`: old CLIs can exit before `initialize` reports their version.
fn cli_version(binary: &str, environment: &[(String, String)]) -> Option<String> {
    match run_cli(
        binary,
        &["--version"],
        timeout(VERSION_TIMEOUT_MS),
        environment,
    ) {
        Ran::Exited {
            code: 0,
            stdout,
            stderr,
        } => cli_version_in(&format!("{stdout}\n{stderr}")),
        _ => None,
    }
}

/// An optional request: its reply, or `None` when `deadline` passed first.
type Optional<'a> = dyn FnMut(Value, u64, Instant) -> Result<Option<Value>, String> + 'a;

/// `requestAllCodexModels`: every page of `model/list`, or `None` when `deadline` passed first.
fn all_models(
    optional: &mut Optional,
    id: &mut u64,
    deadline: Instant,
) -> Result<Option<Vec<Value>>, String> {
    let mut models = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        *id += 1;
        let params = cursor.map_or_else(|| json!({}), |cursor| json!({"cursor":cursor}));
        let message = json!({"id":*id,"method":"model/list","params":params});
        let Some(page) = optional(message, *id, deadline)? else {
            return Ok(None);
        };
        models.extend(codex_models::parse_models(&page));
        cursor = page["nextCursor"]
            .as_str()
            .filter(|cursor| !cursor.is_empty())
            .map(str::to_owned);
        if cursor.is_none() {
            return Ok(Some(models));
        }
    }
}

/// When Codex last wrote its shared `models_cache.json`, in milliseconds since the epoch.
fn catalog_fetched_at(codex_home: &str) -> Option<i64> {
    let text = std::fs::read_to_string(Path::new(codex_home).join("models_cache.json")).ok()?;
    let stamp: Value = serde_json::from_str(&text).ok()?;
    chrono::DateTime::parse_from_rfc3339(stamp["fetched_at"].as_str()?)
        .ok()
        .map(|at| at.timestamp_millis())
}

/// `requestCodexChatGptModels`: every Codex client on the machine shares the model cache, and
/// the backend tailors the catalog to each client's originator. App-server refreshes the catalog
/// at startup, so list, wait for a write newer than the spawn, then list again.
fn chatgpt_models(
    optional: &mut Optional,
    id: &mut u64,
    deadline: Instant,
    codex_home: Option<&str>,
    spawned_ms: i64,
) -> Result<Option<Vec<Value>>, String> {
    let Some(models) = all_models(optional, id, deadline)? else {
        return Ok(None);
    };
    let wait_until = deadline.min(Instant::now() + CATALOG_REFRESH_TIMEOUT);
    let refreshed = loop {
        let now = Instant::now();
        if now >= wait_until {
            break false;
        }
        if codex_home
            .and_then(catalog_fetched_at)
            .is_some_and(|at| at >= spawned_ms)
        {
            break true;
        }
        thread::sleep(CATALOG_REFRESH_POLL.min(wait_until - now));
    };
    // Node logs "Codex did not refresh its model catalog in time" and keeps the cached catalog.
    if !refreshed {
        return Ok(Some(models));
    }
    Ok(Some(all_models(optional, id, deadline)?.unwrap_or(models)))
}

/// Starts `codex app-server` as `binary`, with Node's identity and environment, and asks it who
/// is signed in, then for its config, usage plan, skills and models. A timed-out optional request
/// only costs the data it carried; a skills or models request Codex refuses fails the probe.
fn ask(
    binary: &Path,
    environment: &[(String, String)],
    launch_args: &[String],
    managed: bool,
) -> Result<Probe, Failure> {
    let mut command = Command::new(provider_run::binary(binary).map_err(|_| Failure::Spawn)?);
    crate::codex_managed::apply_environment(&mut command, environment, launch_args);
    // The CLI and desktop apps share Codex's model cache; the originator keeps ours apart.
    if environment_value(environment, "CODEX_INTERNAL_ORIGINATOR_OVERRIDE").is_none() {
        command.env("CODEX_INTERNAL_ORIGINATOR_OVERRIDE", "Appz Studio");
    }
    command
        .env("MISE_OFFLINE", "1")
        .arg("app-server")
        .args(launch_args);
    let client = json!({"clientInfo":{"name":"Appz Studio","title":"Appz Studio","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true}});
    let timeout = timeout(PROBE_TIMEOUT_MS);
    let spawned_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64);
    // Optional discovery must finish before the probe's timeout can discard the account.
    let deadline = Instant::now() + timeout.saturating_sub(DISCOVERY_MARGIN);
    // The deadline of the optional request in flight, if any.
    let request_deadline = Cell::new(None::<Instant>);
    let cwd = env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    run_initialized(
        command,
        timeout,
        client,
        || {
            request_deadline
                .get()
                .is_none_or(|end| Instant::now() < end)
        },
        |initialized, request| {
            let account = if managed {
                Value::Null
            } else {
                request(json!({"id":1,"method":"account/read","params":{}}), Some(1))?
            };
            let mut probe = Probe {
                version: initialized["userAgent"]
                    .as_str()
                    .and_then(user_agent_version),
                account,
                ..Probe::default()
            };
            if !probe.account["account"].is_object() && probe.account["requiresOpenaiAuth"] == true
            {
                probe.models = Some(Vec::new());
                return Ok(probe);
            }
            let optional =
                &mut |message: Value, id: u64, end: Instant| -> Result<Option<Value>, String> {
                    if Instant::now() >= end {
                        return Ok(None);
                    }
                    request_deadline.set(Some(end));
                    let reply = request(message, Some(id));
                    request_deadline.set(None);
                    match reply {
                        Err(error) if error == APP_SERVER_TIMED_OUT => Ok(None),
                        reply => reply.map(Some),
                    }
                };
            let config = optional(
                json!({"id":2,"method":"config/read","params":{"includeLayers":false}}),
                2,
                deadline.min(Instant::now() + CONFIG_TIMEOUT),
            )
            .ok()
            .flatten();
            let config = config.as_ref().map(|reply| &reply["config"]);
            let api_key = probe.account["account"]["type"] == "apiKey";
            if let Some(config) = config {
                probe.endpoint = custom_endpoint(config);
                probe.options.service_tier = config["service_tier"].as_str().map(str::to_owned);
                probe.options.daybreak = Some(matches!(
                    codex_models::cyber_access(config),
                    Some((Some(true), _))
                ));
                // Only a confirmed native route may read the login's quota: a stored login does
                // not mean this provider's traffic spends it.
                if probe.account["requiresOpenaiAuth"] == true
                    && !api_key
                    && routes_to_native_openai(config)
                    && let Ok(Some(limits)) = optional(
                        json!({"id":3,"method":"account/rateLimits/read","params":null}),
                        3,
                        deadline,
                    )
                {
                    probe.plan_type = limits["rateLimits"]["planType"].as_str().map(str::to_owned);
                    probe.account_id = limits["accountId"].as_str().map(str::to_owned);
                }
            }
            // An unread config cannot rule out an API key with the programs turned off.
            probe.options.cyber_unavailable = api_key
                && config.is_none_or(|config| {
                    matches!(codex_models::cyber_access(config), Some((_, Some(false))))
                });
            let skills = optional(
                json!({"id":4,"method":"skills/list","params":{"cwds":[cwd]}}),
                4,
                deadline,
            )?;
            probe.skills = skills
                .map(|reply| codex_models::parse_skills(&reply, &cwd))
                .unwrap_or_default();
            let mut id = 4;
            probe.models = if probe.account["account"]["type"] == "chatgpt" {
                let home = initialized["codexHome"].as_str();
                chatgpt_models(optional, &mut id, deadline, home, spawned_ms)?
            } else {
                all_models(optional, &mut id, deadline)?
            };
            Ok(probe)
        },
    )
    .map_err(|error| {
        if error == APP_SERVER_TIMED_OUT {
            Failure::TimedOut
        } else {
            Failure::Other(error)
        }
    })
}

/// Probes one configured Codex instance.
pub(super) fn probe(
    binary: &str,
    environment: &[(String, String)],
    launch_args: &[String],
) -> Status {
    let home = environment_value(environment, "CODEX_HOME");
    status(
        binary,
        home.as_deref().filter(|home| !home.trim().is_empty()),
        ask(Path::new(binary), environment, launch_args, false),
        || cli_version(binary, environment),
    )
}

pub(super) fn probe_managed(
    dir: &Path,
    id: &str,
    instance: &Value,
    environment: Vec<(String, String)>,
) -> Status {
    use crate::codex_managed;
    let empty_listing = || Listing {
        subscription: Some(subscription::Catalog::default()),
        ..Listing::default()
    };
    let (_, version) = match codex_managed::installed(dir) {
        Ok(installed) => installed,
        Err(error) => {
            return Status {
                listing: Some(empty_listing()),
                ..Status::new(false, "error", error)
            };
        }
    };
    let unavailable = |message: String| Status {
        version: Some(version.clone()),
        auth: json!({"status":"unauthenticated"}),
        listing: Some(empty_listing()),
        ..Status::new(true, "warning", message)
    };
    let (_, profile) = match codex_managed::auth(dir, id) {
        Ok(auth) => auth,
        Err(error) => return unavailable(error.into()),
    };
    let broker = codex_managed::Broker::default();
    let launch = match broker.prepare(dir, id, instance, environment) {
        Ok(launch) => launch,
        Err(error) => return unavailable(error),
    };
    let outcome = ask(
        &launch.executable,
        &launch.environment,
        &launch.launch_args,
        true,
    )
    .map_err(|error| match error {
        Failure::Other(_) => Failure::Other("Could not query managed Codex".into()),
        error => error,
    });
    let catalog = (launch.profile == profile)
        .then(|| codex_managed::access_token(dir, id, &profile).ok())
        .flatten()
        .and_then(|token| subscription::Catalog::fetch(subscription::URL, &token));
    let Ok((auth, current)) = codex_managed::auth(dir, id) else {
        return unavailable("The ChatGPT connection changed while checking Codex. Retry.".into());
    };
    if current != launch.profile || current != profile {
        return unavailable("The ChatGPT connection changed while checking Codex. Retry.".into());
    }
    let mut status = match catalog {
        Some(catalog) => {
            let mut status = status("codex", None, outcome, || None);
            status
                .listing
                .get_or_insert_with(Listing::default)
                .subscription = Some(catalog);
            status
        }
        None => {
            let mut status = unavailable(
                "Could not check Codex right now. Retry, or reconnect in provider settings.".into(),
            );
            status.auth = auth;
            return status;
        }
    };
    status.auth = auth;
    status.version.get_or_insert(version);
    status
}

/// A ready API-key status listing one model, for the overlay test.
#[cfg(test)]
pub(super) fn ready_for_tests() -> Status {
    let models = codex_models::parse_models(
        &json!({"data":[{"model":"gpt-5.6-sol","displayName":"gpt-5.6-sol"}]}),
    );
    let probe = Probe {
        version: Some("1.2.3".into()),
        account: json!({"account":{"type":"apiKey"},"requiresOpenaiAuth":false}),
        models: Some(models),
        ..Probe::default()
    };
    status("codex", None, Ok(probe), || None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_catalog_is_a_warning_unless_sign_in_is_the_problem() {
        let account = json!({"account":{"type":"apiKey"},"requiresOpenaiAuth":false});
        let late = Probe {
            account: account.clone(),
            ..Probe::default()
        };
        let status = status("codex", None, Ok(late), || None);
        let fields = status.fields(true, "now");
        assert_eq!(fields["status"], "warning");
        assert_eq!(
            fields["message"],
            "Codex did not return its model catalog in time."
        );
        assert_eq!(fields["auth"]["label"], "OpenAI API Key");
        // An answered probe still lists the commands and custom models.
        let (models, skills, commands) = status
            .listing(&json!([{"slug":"c","name":"c","isCustom":true,"capabilities":null}]))
            .unwrap();
        assert_eq!(models[0]["slug"], "c");
        assert_eq!(skills, json!([]));
        assert_eq!(commands.as_array().unwrap().len(), 3);
        // A failed probe lists nothing new: the entry keeps its pending lists.
        assert!(
            super::status("codex", None, Err(Failure::TimedOut), || None)
                .listing(&json!([]))
                .is_none()
        );
    }

    fn signed_in(account: Value, plan: Option<&str>) -> Probe {
        Probe {
            version: Some("0.150.0".into()),
            account,
            plan_type: plan.map(str::to_owned),
            models: Some(Vec::new()),
            ..Probe::default()
        }
    }

    fn fields(binary: &str, home: Option<&str>, outcome: Result<Probe, Failure>) -> Value {
        status(binary, home, outcome, || Some("0.149.0".into())).fields(true, "now")
    }

    #[test]
    fn pending_snapshots_wait_for_a_probe_or_say_disabled() {
        assert_eq!(
            Status::pending(true).fields(true, "now"),
            json!({"installed":false,"version":null,"status":"warning","auth":{"status":"unknown"},
                "checkedAt":"now","message":"Codex provider status has not been checked in this session yet."})
        );
        let disabled = Status::pending(false).fields(false, "now");
        assert_eq!(disabled["status"], "disabled");
        assert_eq!(
            disabled["message"],
            "Codex is disabled in Appz Studio settings."
        );
        assert_eq!(disabled["installed"], false);
    }

    #[test]
    fn spawn_failures_name_the_binary_and_the_path_advice() {
        let missing = fields("/opt/codex", None, Err(Failure::Spawn));
        assert_eq!(missing["installed"], false);
        assert_eq!(missing["status"], "error");
        assert_eq!(
            missing["message"],
            "Could not start Codex CLI (`/opt/codex`). Check Settings → Providers → Codex → Binary path on the server. Make sure the configured executable exists and can be run."
        );
        let default = fields("codex", None, Err(Failure::Spawn));
        assert!(default["message"].as_str().unwrap().ends_with(
            "Binary path on the server. Installing ChatGPT or Codex desktop may not add codex to PATH."
        ));
    }

    #[test]
    fn failed_and_timed_out_probes_are_installed_errors() {
        let failed = fields("codex", None, Err(Failure::Other("fixture failure".into())));
        assert_eq!(failed["installed"], true);
        assert_eq!(failed["version"], "0.149.0");
        assert_eq!(failed["status"], "error");
        assert_eq!(failed["auth"], json!({"status":"unknown"}));
        assert_eq!(
            failed["message"],
            "Codex app-server provider probe failed: fixture failure."
        );
        let timed_out = fields("codex", None, Err(Failure::TimedOut));
        assert_eq!(timed_out["installed"], true);
        assert_eq!(timed_out["version"], Value::Null);
        assert_eq!(
            timed_out["message"],
            "Timed out while checking Codex app-server provider status."
        );
        // The version fallback only runs for a failed probe.
        let never = status("codex", None, Err(Failure::TimedOut), || {
            panic!("ran --version")
        });
        assert_eq!(never.version, None);
    }

    #[test]
    fn signed_out_guidance_quotes_the_expanded_home() {
        let signed_out = || signed_in(json!({"account":null,"requiresOpenaiAuth":true}), None);
        let plain = fields("codex", None, Ok(signed_out()));
        assert_eq!(plain["status"], "error");
        assert_eq!(plain["auth"], json!({"status":"unauthenticated"}));
        assert_eq!(
            plain["message"],
            "Codex CLI is not authenticated. Run `codex login` and try again."
        );
        let homed = fields("codex", Some(r"C:\Users\me\.codex"), Ok(signed_out()));
        assert_eq!(
            homed["message"],
            r#"Codex CLI is not authenticated. Run `codex login` with CODEX_HOME set to "C:\\Users\\me\\.codex" and try again."#
        );
    }

    #[test]
    fn signed_in_accounts_report_their_type_label_email_and_workspace() {
        let account = json!({"account":{"type":"chatgpt","planType":"plus","email":"me@example.test"},"requiresOpenaiAuth":true});
        let mut probe = signed_in(account.clone(), Some("pro"));
        probe.account_id = Some(" workspace ".into());
        probe.endpoint = Some("https://llm.example.test".into());
        let ready = fields("codex", None, Ok(probe));
        assert_eq!(ready["installed"], true);
        assert_eq!(ready["version"], "0.150.0");
        assert_eq!(ready["status"], "ready");
        assert!(ready.get("message").is_none());
        assert_eq!(
            ready["auth"],
            json!({"status":"authenticated","type":"chatgpt","label":"ChatGPT Pro 200 Subscription",
                "email":"me@example.test","workspaceId":"workspace","endpoint":"https://llm.example.test"})
        );
        // The login's cached plan stands in when the usage read has none or does not know.
        for usage in [None, Some("unknown"), Some("surprise")] {
            let ready = fields("codex", None, Ok(signed_in(account.clone(), usage)));
            assert_eq!(
                ready["auth"]["label"], "ChatGPT Plus Subscription",
                "{usage:?}"
            );
        }
        let api_key = json!({"account":{"type":"apiKey","email":"ignored@example.test"},"requiresOpenaiAuth":false});
        assert_eq!(
            fields("codex", None, Ok(signed_in(api_key, Some("pro"))))["auth"],
            json!({"status":"authenticated","type":"apiKey","label":"OpenAI API Key"})
        );
        let bedrock = json!({"account":{"type":"amazonBedrock"}});
        assert_eq!(
            fields("codex", None, Ok(signed_in(bedrock, None)))["auth"]["label"],
            "Amazon Bedrock"
        );
        // Codex needing no OpenAI login and reporting no account is still ready.
        let none = fields(
            "codex",
            None,
            Ok(signed_in(
                json!({"account":null,"requiresOpenaiAuth":false}),
                None,
            )),
        );
        assert_eq!(none["status"], "ready");
        assert_eq!(none["auth"], json!({"status":"unknown"}));
    }

    #[test]
    fn plan_labels_follow_node() {
        for (plan, label) in [
            ("free", "ChatGPT Free Subscription"),
            ("prolite", "ChatGPT Pro 100 Subscription"),
            (
                "self_serve_business_prolite",
                "ChatGPT Business Premium Subscription",
            ),
            ("team", "ChatGPT Business Subscription"),
            ("enterprise", "ChatGPT Enterprise Subscription"),
            ("edu_pro", "ChatGPT Edu Subscription"),
            ("unknown", "ChatGPT Subscription"),
        ] {
            assert_eq!(plan_label(plan), Some(label));
        }
        assert_eq!(plan_label("other"), None);
    }

    #[test]
    fn routes_decide_the_custom_endpoint_and_native_quota() {
        let custom = json!({"model_provider":"custom","model_providers":{"custom":{"base_url":"https://llm.example.test:8443/v1"}}});
        assert_eq!(
            custom_endpoint(&custom).as_deref(),
            Some("https://llm.example.test:8443")
        );
        assert!(!routes_to_native_openai(&custom));
        for native in [
            json!({}),
            json!({"model_provider":null,"openai_base_url":""}),
            json!({"openai_base_url":"https://api.openai.com/v1"}),
            json!({"model_provider":"p","model_providers":{"p":{"base_url":"https://chatgpt.com/backend-api/codex"}}}),
            json!({"model_provider":"p","model_providers":{"p":{}}}),
        ] {
            assert!(routes_to_native_openai(&native), "{native}");
            assert_eq!(custom_endpoint(&native), None, "{native}");
        }
        // A route that cannot be read is not native, and has no endpoint to show.
        for unreadable in [
            json!(null),
            json!({"model_provider":"missing"}),
            json!({"model_provider":"missing","model_providers":{}}),
            json!({"model_provider":7}),
            json!({"model_providers":{"p":"url"}}),
            json!({"model_providers":null}),
            json!({"openai_base_url":"not a url"}),
        ] {
            assert!(!routes_to_native_openai(&unreadable), "{unreadable}");
            assert_eq!(custom_endpoint(&unreadable), None, "{unreadable}");
        }
        let plain_http = json!({"openai_base_url":"http://localhost:1234/v1"});
        assert_eq!(
            custom_endpoint(&plain_http).as_deref(),
            Some("http://localhost:1234")
        );
        assert_eq!(
            custom_endpoint(&json!({"openai_base_url":"ftp://x.test"})),
            None
        );
    }

    #[test]
    fn versions_come_from_the_user_agent_and_the_cli_output() {
        assert_eq!(
            user_agent_version("codex-cli/0.150.0 (Windows 11)").as_deref(),
            Some("0.150.0")
        );
        assert_eq!(user_agent_version("a / b/c d").as_deref(), Some("c"));
        assert_eq!(user_agent_version("no slash"), None);
        for (output, version) in [
            ("codex-cli 0.159.0\n", Some("0.159.0")),
            ("codex-cli 0.160.0-alpha.1", Some("0.160.0-alpha.1")),
            ("0.1.4161006\n", Some("0.1.4161006")),
            ("codex v1.2.3 ", Some("1.2.3")),
            ("codex-cli 1.2", None),
            ("codex-cli 1.2.3.4", None),
            ("x1.2.3", None),
        ] {
            assert_eq!(cli_version_in(output).as_deref(), version, "{output}");
        }
    }

    /// A real probe of the `status_codex` fixture, as the parity scenario runs it.
    #[test]
    fn probes_a_fake_codex() {
        let dir = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/status_codex.rs");
        let exe = dir
            .path()
            .join(format!("codex-fixture{}", env::consts::EXE_SUFFIX));
        let built = Command::new("rustc")
            .args(["--edition", "2024"])
            .arg(source)
            .arg("-o")
            .arg(&exe)
            .status()
            .unwrap();
        assert!(built.success());
        let home = dir.path().join("codex-profile");
        let settings = json!({"providerInstances":{"fixture":{
            "driver":"codex", "config":{"binaryPath":"codex-fixture","homePath":home,
                "launchArgs":"--enable fixture"},
            "environment":[
                {"name":"PATH","value":dir.path()},
                {"name":"T3CODE_CODEX_LAUNCH_ARGS","value":""},
                {"name":"T3_TEST_CODEX_PROBE","value":"fixture-env"}
            ]
        }}});
        std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
        std::fs::write(
            exe.with_extension("txt"),
            "--version\t0.150.0\ninitialize\tERROR\tfixture failure\n",
        )
        .unwrap();
        crate::provider_status::refresh(dir.path(), Some("fixture"));
        let expected = format!("{}\nfixture-env", home.display());
        for mode in ["app-server", "version"] {
            assert_eq!(
                std::fs::read_to_string(exe.with_extension(mode)).unwrap(),
                expected
            );
        }
        assert_eq!(
            std::fs::read_to_string(exe.with_extension("arguments")).unwrap(),
            "app-server\n--enable\nfixture"
        );
        let listed = |table: &str| {
            std::fs::write(exe.with_extension("txt"), table).unwrap();
            let status = probe(exe.to_str().unwrap(), &[], &[]);
            (status.fields(true, "now"), status.listing(&json!([])))
        };
        let run = |table: &str| listed(table).0;
        let initialize = "initialize\t{\"codexHome\":\"/x\",\"platformFamily\":\"unix\",\"platformOs\":\"linux\",\"userAgent\":\"codex-cli/0.150.0\"}\n";
        let chatgpt = run(&format!(
            "{initialize}account/read\t{{\"requiresOpenaiAuth\":true,\"account\":{{\"type\":\"chatgpt\",\"planType\":\"plus\",\"email\":\"me@example.test\"}}}}\n\
             config/read\t{{\"config\":{{\"model_provider\":\"p\",\"model_providers\":{{\"p\":{{\"base_url\":\"https://llm.example.test/v1\"}}}}}}}}\n"
        ));
        assert_eq!(chatgpt["status"], "ready");
        assert_eq!(chatgpt["version"], "0.150.0");
        assert_eq!(chatgpt["auth"]["label"], "ChatGPT Plus Subscription");
        assert_eq!(chatgpt["auth"]["endpoint"], "https://llm.example.test");
        let native = run(&format!(
            "{initialize}account/read\t{{\"requiresOpenaiAuth\":true,\"account\":{{\"type\":\"chatgpt\",\"planType\":\"plus\"}}}}\n\
             config/read\t{{\"config\":{{}}}}\n\
             account/rateLimits/read\t{{\"accountId\":\" ws \",\"rateLimits\":{{\"planType\":\"pro\"}}}}\n"
        ));
        assert_eq!(native["auth"]["label"], "ChatGPT Pro 200 Subscription");
        assert_eq!(native["auth"]["workspaceId"], "ws");
        let signed_out = run(&format!(
            "{initialize}account/read\t{{\"requiresOpenaiAuth\":true,\"account\":null}}\n"
        ));
        assert_eq!(signed_out["auth"]["status"], "unauthenticated");
        // An API key lists Codex's models and the skills of every directory but this one.
        let (api_key, listing) = listed(&format!(
            "{initialize}account/read\t{{\"requiresOpenaiAuth\":false,\"account\":{{\"type\":\"apiKey\"}}}}\n\
             model/list\t{{\"data\":[{{\"model\":\"gpt-5.6-sol\",\"displayName\":\"gpt-5.6-sol\",\"isDefault\":true,\
             \"supportedReasoningEfforts\":[{{\"reasoningEffort\":\"high\"}}],\"defaultReasoningEffort\":\"high\"}}],\"nextCursor\":null}}\n\
             skills/list\t{{\"data\":[{{\"cwd\":\"/elsewhere\",\"skills\":[{{\"name\":\"s\",\"path\":\"/s\",\"enabled\":true}}]}}]}}\n"
        ));
        assert_eq!(api_key["status"], "ready");
        let (models, skills, _) = listing.unwrap();
        assert_eq!(models[0]["name"], "GPT-5.6-Sol");
        assert_eq!(models[0]["isDefault"], true);
        assert_eq!(
            models[0]["capabilities"]["optionDescriptors"][0]["currentValue"],
            "high"
        );
        assert_eq!(skills, json!([{"name":"s","path":"/s","enabled":true}]));
        // A models request Codex refuses fails the probe, as in Node.
        let refused = run(&format!(
            "{initialize}account/read\t{{\"requiresOpenaiAuth\":false,\"account\":{{\"type\":\"apiKey\"}}}}\n\
             model/list\tERROR\tno models\n"
        ));
        assert_eq!(
            refused["message"],
            "Codex app-server provider probe failed: no models."
        );
        let failed = run(&format!(
            "{initialize}account/read\tERROR\tfixture failure\n--version\tcodex-cli 0.149.1\n"
        ));
        assert_eq!(
            failed["message"],
            "Codex app-server provider probe failed: fixture failure."
        );
        assert_eq!(failed["version"], "0.149.1");
        assert_eq!(
            probe("missing-codex-for-status-test", &[], &[]).fields(true, "now")["installed"],
            false
        );
    }
}
