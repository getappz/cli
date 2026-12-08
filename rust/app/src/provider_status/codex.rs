//! The status of a Codex instance: a port of `makePendingCodexProvider`, `checkCodexProviderStatus`
//! and `probeCodexAppServerProvider` (apps/server/src/provider/CodexProvider.ts).
//!
//! Not ported, because the Rust catalog still lists models from `models_cache.json` and offers no
//! skills or slash commands: the model, skills and usage-limits requests of the probe, and so
//! Node's "Codex did not return its model catalog in time." warning. A probe also launches
//! `app-server` without Node's `-c thread_unload_delay_secs=0`, as every Rust app-server does.
use crate::{
    provider_run::{self, APP_SERVER_TIMED_OUT, run_initialized},
    serve::editors::{Ran, run},
};
use regex::Regex;
use serde_json::{Value, json};
use std::{env, path::Path, process::Command, sync::LazyLock, time::Duration};

const PROBE_TIMEOUT_MS: u64 = 20_000;
const VERSION_TIMEOUT_MS: u64 = 4_000;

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
}

/// The provider fields a probe decides: Node's `ProviderProbeResult` without usage limits.
pub(crate) struct Status {
    installed: bool,
    version: Option<String>,
    state: &'static str,
    auth: Value,
    message: Option<String>,
}

impl Status {
    fn new(installed: bool, state: &'static str, message: impl Into<String>) -> Self {
        Self {
            installed,
            version: None,
            state,
            auth: json!({"status":"unknown"}),
            message: Some(message.into()),
        }
    }

    /// `makePendingCodexProvider`: what an instance reports until a probe has answered.
    pub(crate) fn pending(enabled: bool) -> Self {
        Self::new(
            false,
            "warning",
            if enabled {
                "Codex provider status has not been checked in this session yet."
            } else {
                "Codex is disabled in T3 Code settings."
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
            Status {
                installed: true,
                version: probe.version,
                state,
                auth,
                message,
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

/// `resolveProviderProbeTimeoutMs`: an override only extends the default, as JavaScript's `Number`
/// reads it and within a signed 32-bit timer delay.
fn probe_timeout_ms(default: u64, raw: Option<&str>) -> u64 {
    let number = match raw.map(str::trim) {
        None | Some("") => Some(0.0),
        Some(text) => {
            let radix = [
                ("0x", 16),
                ("0X", 16),
                ("0o", 8),
                ("0O", 8),
                ("0b", 2),
                ("0B", 2),
            ]
            .into_iter()
            .find_map(|(prefix, radix)| Some((text.strip_prefix(prefix)?, radix)));
            match radix {
                Some((digits, radix)) => u64::from_str_radix(digits, radix).ok().map(|n| n as f64),
                None => text.parse().ok(),
            }
        }
    };
    number
        .filter(|n| n.fract() == 0.0 && *n > default as f64 && *n <= 2_147_483_647.0)
        .map_or(default, |n| n as u64)
}

fn timeout(default: u64) -> Duration {
    let raw = env::var("T3CODE_CODEX_PROBE_TIMEOUT_MS").ok();
    Duration::from_millis(probe_timeout_ms(default, raw.as_deref()))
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
fn cli_version(binary: &Path) -> Option<String> {
    let binary = provider_run::binary(binary).ok()?;
    match run(
        binary.to_str()?,
        &["--version"],
        timeout(VERSION_TIMEOUT_MS),
    ) {
        Ran::Done(true, output) => cli_version_in(&output),
        _ => None,
    }
}

/// Starts `codex app-server` as `binary`, with Node's identity and environment, and asks it who
/// is signed in. A timed-out optional request only costs the data it carried.
fn ask(binary: &Path) -> Result<Probe, Failure> {
    let mut command = Command::new(provider_run::binary(binary).map_err(|_| Failure::Spawn)?);
    // The CLI and desktop apps share Codex's model cache; the originator keeps ours apart.
    if env::var_os("CODEX_INTERNAL_ORIGINATOR_OVERRIDE").is_none() {
        command.env("CODEX_INTERNAL_ORIGINATOR_OVERRIDE", "T3 Code");
    }
    command.env("MISE_OFFLINE", "1");
    let client = json!({"clientInfo":{"name":"T3 Code","title":"T3 Code","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true}});
    run_initialized(
        command,
        timeout(PROBE_TIMEOUT_MS),
        client,
        || true,
        |initialized, request| {
            let account = request(json!({"id":1,"method":"account/read","params":{}}), Some(1))?;
            let mut probe = Probe {
                version: initialized["userAgent"]
                    .as_str()
                    .and_then(user_agent_version),
                account,
                ..Probe::default()
            };
            if !probe.account["account"].is_object() && probe.account["requiresOpenaiAuth"] == true
            {
                return Ok(probe);
            }
            let config = request(
                json!({"id":2,"method":"config/read","params":{"includeLayers":false}}),
                Some(2),
            )
            .ok();
            let Some(config) = config.as_ref().map(|reply| &reply["config"]) else {
                return Ok(probe);
            };
            probe.endpoint = custom_endpoint(config);
            // Only a confirmed native route may read the login's quota: a stored login does not
            // mean this provider's traffic spends it.
            if probe.account["requiresOpenaiAuth"] == true
                && probe.account["account"]["type"] != "apiKey"
                && routes_to_native_openai(config)
                && let Ok(limits) = request(
                    json!({"id":3,"method":"account/rateLimits/read","params":null}),
                    Some(3),
                )
            {
                probe.plan_type = limits["rateLimits"]["planType"].as_str().map(str::to_owned);
                probe.account_id = limits["accountId"].as_str().map(str::to_owned);
            }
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

/// Probes one configured Codex instance. `driver` refuses a `homePath`, so a listed instance
/// always runs with the default home and its sign-in message has no `CODEX_HOME`.
pub(crate) fn probe(binary: &str) -> Status {
    let path = Path::new(binary);
    status(binary, None, ask(path), || cli_version(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signed_in(account: Value, plan: Option<&str>) -> Probe {
        Probe {
            version: Some("0.150.0".into()),
            account,
            plan_type: plan.map(str::to_owned),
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
            "Codex is disabled in T3 Code settings."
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

    #[test]
    fn probe_timeouts_only_extend_the_default() {
        for (raw, expected) in [
            (None, 20_000),
            (Some(""), 20_000),
            (Some("abc"), 20_000),
            (Some("20000"), 20_000),
            (Some("19999"), 20_000),
            (Some("30000.5"), 20_000),
            (Some(" 30000 "), 30_000),
            (Some("3e4"), 30_000),
            (Some("0x7530"), 30_000),
            (Some("0b111010100110000"), 30_000),
            (Some("2147483647"), 2_147_483_647),
            (Some("2147483648"), 20_000),
            (Some("Infinity"), 20_000),
            (Some("-30000"), 20_000),
        ] {
            assert_eq!(probe_timeout_ms(20_000, raw), expected, "{raw:?}");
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
        let run = |table: &str| {
            std::fs::write(exe.with_extension("txt"), table).unwrap();
            probe(exe.to_str().unwrap()).fields(true, "now")
        };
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
        let failed = run(&format!(
            "{initialize}account/read\tERROR\tfixture failure\n--version\tcodex-cli 0.149.1\n"
        ));
        assert_eq!(
            failed["message"],
            "Codex app-server provider probe failed: fixture failure."
        );
        assert_eq!(failed["version"], "0.149.1");
        assert_eq!(
            probe("missing-codex-for-status-test").fields(true, "now")["installed"],
            false
        );
    }
}
