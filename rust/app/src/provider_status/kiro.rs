//! The status of a Kiro instance: a port of `buildInitialKiroProviderSnapshot` and
//! `checkKiroProviderStatus` (packages/provider-kiro/src/server/status.ts), adapted from Ferrum's
//! `provider_status/kiro.rs` (MIT, Portions Copyright T3 Tools Inc.).
//!
//! `kiro-cli --version`, then `kiro-cli whoami --format json`; once signed in,
//! `kiro-cli chat --list-models --format json` alongside an ACP agent that only initializes and
//! reads `_kiro/config/template`, the agent picker.
//!
//! Not ported: the version and compatibility advisories, which Rust reports for no driver yet.
use super::{Ran, cli_version, probe_timeout, run_cli};
use crate::provider_run::acp::{Connection, Incoming, initialize_params};
use serde_json::{Map, Value, json};
use std::{
    process::Command,
    thread,
    time::{Duration, Instant},
};

const VERSION_TIMEOUT_MS: u64 = 10_000;
/// `AUTH_PROBE_TIMEOUT_MS`.
const AUTH_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_MODEL_SLUG: &str = "default";
const FALLBACK_DEFAULT_MODEL: &str = "auto";
/// `KIRO_AGENT_CONFIG_ID`: Kiro's agents are the choices of its `mode` option.
pub(crate) const AGENT_CONFIG_ID: &str = "mode";
/// `KIRO_ACP_ARGS`: Kiro's V3 engine, signed in by the CLI.
pub(crate) const ACP_ARGS: [&str; 3] = ["acp", "--agent-engine=v3", "--auth-method=cli"];
/// `KIRO_SUPPORTED_RUNTIME_MODES`.
pub(crate) const RUNTIME_MODES: [&str; 2] = ["approval-required", "full-access"];

fn empty_capabilities() -> Value {
    json!({"optionDescriptors":[]})
}

/// What a probe found, or what an instance reports before one.
#[derive(Clone)]
pub(crate) struct Status {
    installed: bool,
    version: Option<String>,
    state: &'static str,
    auth: Value,
    message: Option<String>,
    /// The account's models, when Kiro listed them.
    listed: Option<Vec<Value>>,
    /// The agent picker, when Kiro offered more than one agent.
    agents: Option<Value>,
}

impl Status {
    fn new(installed: bool, version: Option<String>, state: &'static str, auth: Value) -> Self {
        Self {
            installed,
            version,
            state,
            auth,
            message: None,
            listed: None,
            agents: None,
        }
    }

    fn message(mut self, message: &str) -> Self {
        self.message = Some(message.to_owned());
        self
    }

    /// `buildInitialKiroProviderSnapshot`.
    pub(crate) fn pending(enabled: bool) -> Self {
        Self::new(enabled, None, "warning", json!({"status":"unknown"})).message(if enabled {
            "Checking Kiro CLI availability..."
        } else {
            "Kiro is disabled in Appz Studio settings."
        })
    }

    /// The fields of a catalog entry (`buildServerProvider`).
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

    /// `kiroModels`: the listed or built-in models with the custom ones, each carrying the agent
    /// picker.
    pub(crate) fn models(&self, custom: &Value) -> Vec<Value> {
        let listed = self.listed.clone().unwrap_or_else(|| {
            vec![
                json!({"slug":DEFAULT_MODEL_SLUG,"name":"Kiro default","isCustom":false,
                "capabilities":empty_capabilities()}),
            ]
        });
        let models =
            crate::provider_jobs::with_custom_models(listed, custom, &empty_capabilities());
        let Some(agents) = &self.agents else {
            return models;
        };
        models
            .into_iter()
            .map(|mut model| {
                let descriptors = model["capabilities"]["optionDescriptors"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if !descriptors.iter().any(|d| d["id"] == agents["id"]) {
                    let mut descriptors = descriptors;
                    descriptors.push(agents.clone());
                    model["capabilities"] = json!({"optionDescriptors":descriptors});
                }
                model
            })
            .collect()
    }
}

/// `compact`, Kiro's only slash command (`_kiro/session/compact`).
pub(crate) fn slash_commands() -> Value {
    json!([{"name":"compact","description":"Summarize the conversation and reduce context usage"}])
}

/// `kiroAuthFromWhoami`: `{"account":null}` with a failed exit means signed out. Only the first
/// line is read, since an Identity Center login follows it with a plain-text profile.
fn auth_from_whoami(output: Option<(i32, &str)>, api_key: bool) -> Value {
    let Some((code, stdout)) = output else {
        return json!({"status":"unknown"});
    };
    if code != 0 {
        return if stdout.contains("\"account\":null") {
            json!({"status":"unauthenticated"})
        } else {
            json!({"status":"unknown"})
        };
    }
    let first = stdout.trim_start().split('\n').next().unwrap_or("").trim();
    // `KiroWhoami`: `accountType` and `email` are optional strings or null.
    let account = serde_json::from_str::<Value>(first).ok().filter(|value| {
        value.is_object()
            && ["accountType", "email"]
                .iter()
                .all(|key| matches!(value.get(*key), None | Some(Value::Null | Value::String(_))))
    });
    let account = account.as_ref();
    if account.is_some_and(|a| a["accountType"] == "ApiKey") || api_key {
        return json!({"status":"authenticated","type":"api_key","label":"Kiro API key"});
    }
    let mut auth = json!({"status":"authenticated","label":"Kiro account"});
    if let Some(email) = account
        .and_then(|a| a["email"].as_str())
        .filter(|email| !email.is_empty())
    {
        auth["email"] = email.into();
    }
    auth
}

/// `KIRO_MODEL_EFFORT`: the reasoning levels per Kiro model and the default one, as Kiro 2.32.0
/// advertises them.
fn model_effort(model: &str) -> Option<(&'static [&'static str], &'static str)> {
    const CLAUDE: &[&str] = &["low", "medium", "high", "xhigh", "max"];
    const CLAUDE_4_6: &[&str] = &["low", "medium", "high", "max"];
    const GPT_5_6: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];
    const KIMI_K3: &[&str] = &["low", "high", "max"];
    Some(match model {
        "claude-fable-5.1" | "claude-opus-5" | "claude-opus-4.8" | "claude-sonnet-5.5"
        | "claude-sonnet-5" => (CLAUDE, "high"),
        "claude-opus-5.5" => (CLAUDE, "medium"),
        "claude-opus-4.7" => (CLAUDE, "xhigh"),
        "claude-opus-4.6" | "claude-sonnet-4.6" => (CLAUDE_4_6, "high"),
        "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" => (GPT_5_6, "high"),
        "kimi-k3" => (KIMI_K3, "max"),
        _ => return None,
    })
}

/// `kiroModelCapabilities`: a `reasoningEffort` select (`buildSelectOptionDescriptor`).
fn model_capabilities(model: &str) -> Value {
    let Some((levels, default)) = model_effort(model) else {
        return empty_capabilities();
    };
    let label = |level: &str| match level {
        "none" => "None",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra High",
        _ => "Max",
    };
    let options: Vec<Value> = levels
        .iter()
        .map(|level| {
            let mut option = json!({"id":level,"label":label(level)});
            if *level == default {
                option["isDefault"] = true.into();
            }
            option
        })
        .collect();
    json!({"optionDescriptors":[{"id":"reasoningEffort","label":"Reasoning","type":"select",
        "options":options,"currentValue":default}]})
}

/// `kiroModelsFromList`: the account's models, the default one under the "default" slug with
/// Kiro's id as its alias. Anything unreadable keeps the built-in list.
fn models_from_list(output: Option<(i32, &str)>) -> Option<Vec<Value>> {
    let (0, stdout) = output? else { return None };
    let list: Value = serde_json::from_str(stdout.trim()).ok()?;
    let mut parsed = Vec::new();
    for entry in list["models"].as_array()? {
        let id = entry["model_id"].as_str()?.to_owned();
        let name = match entry.get("model_name") {
            None => None,
            Some(Value::String(name)) => Some(name.clone()),
            Some(_) => return None,
        };
        parsed.push((id, name));
    }
    let default_id = match list.get("default_model") {
        None => FALLBACK_DEFAULT_MODEL.to_owned(),
        Some(Value::String(id)) => id.clone(),
        Some(_) => return None,
    };
    if parsed.is_empty() {
        return None;
    }
    let listed_default = parsed.iter().position(|(id, _)| *id == default_id);
    // A new session on Kiro's default gets no model write, so it offers no effort.
    let default_model = json!({
        "slug":DEFAULT_MODEL_SLUG,
        "name":listed_default.map_or_else(
            || "Kiro default".to_owned(),
            |index| parsed[index].1.clone().unwrap_or_else(|| parsed[index].0.clone()),
        ),
        "aliases":[default_id],"isCustom":false,"isDefault":true,
        "capabilities":empty_capabilities(),
    });
    let mut models: Vec<Value> = parsed
        .iter()
        .enumerate()
        .map(|(index, (id, name))| {
            if Some(index) == listed_default {
                default_model.clone()
            } else {
                json!({"slug":id,"name":name.as_deref().unwrap_or(id),"isCustom":false,
                    "capabilities":model_capabilities(id)})
            }
        })
        .collect();
    // New threads select "default", so it is listed even when Kiro's list leaves it out.
    if listed_default.is_none() {
        models.insert(0, default_model);
    }
    Some(models)
}

/// `kiroAgentDescriptor`: the agent picker from `_kiro/config/template`, when it offers more
/// than one agent.
pub(crate) fn agent_descriptor(template: &Value) -> Option<Value> {
    // `KiroConfigTemplate` must decode as a whole.
    let options = template["configOptions"].as_array()?;
    for option in options {
        if !option["id"].is_string() || !option["type"].is_string() {
            return None;
        }
        if let Some(choices) = option.get("options") {
            for choice in choices.as_array()? {
                if !choice["value"].is_string()
                    || !choice["name"].is_string()
                    || !matches!(
                        choice.get("description"),
                        None | Some(Value::Null | Value::String(_))
                    )
                {
                    return None;
                }
            }
        }
    }
    let mode = options
        .iter()
        .find(|o| o["id"] == AGENT_CONFIG_ID && o["type"] == "select")?;
    let default_agent = mode["currentValue"].as_str();
    let choices: Vec<Value> = mode["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|choice| {
            let id = choice["value"].as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let name = choice["name"].as_str().unwrap_or("").trim();
            let mut entry = Map::new();
            entry.insert("id".into(), id.into());
            entry.insert(
                "label".into(),
                if name.is_empty() { id } else { name }.into(),
            );
            if let Some(description) = choice["description"]
                .as_str()
                .map(str::trim)
                .filter(|d| !d.is_empty())
            {
                entry.insert("description".into(), description.into());
            }
            if Some(id) == default_agent {
                entry.insert("isDefault".into(), true.into());
            }
            Some(Value::Object(entry))
        })
        .collect();
    // One agent is nothing to choose between.
    if choices.len() < 2 {
        return None;
    }
    let mut descriptor =
        json!({"id":AGENT_CONFIG_ID,"label":"Agent","type":"select","options":choices});
    if let Some(agent) = default_agent
        && choices.iter().any(|c| c["isDefault"] == true)
    {
        descriptor["currentValue"] = agent.into();
    }
    Some(descriptor)
}

/// The command for the Kiro ACP agent, without mise downloads (`providerProbeEnvironment`).
pub(crate) fn acp_command(binary: &std::path::Path) -> Command {
    let mut command = Command::new(binary);
    command.args(ACP_ARGS).env("MISE_OFFLINE", "1");
    command
}

/// `probeKiroAgents`: `initialize` and `_kiro/config/template` and nothing more, so no session
/// is stored and no MCP server starts. The agent runs in the server's working directory.
fn probe_agents(
    binary: &str,
    timeout: Duration,
    environment: &[(String, String)],
) -> Option<Value> {
    let path = crate::provider_run::binary(std::path::Path::new(binary)).ok()?;
    let mut command = acp_command(&path);
    crate::provider_run::apply_environment(&mut command, environment);
    command.env("MISE_OFFLINE", "1");
    let mut connection = Connection::start(&mut command).ok()?;
    let deadline = Instant::now() + timeout;
    let ignore = |connection: &mut Connection, incoming| match incoming {
        Incoming::Request { id, .. } => connection.decline(id),
        Incoming::Notification { .. } => Ok(()),
    };
    connection
        .request(
            "initialize",
            initialize_params("t3-code-provider-probe"),
            deadline,
            ignore,
        )
        .ok()?;
    let template = connection
        .request("_kiro/config/template", json!({}), deadline, ignore)
        .ok()?;
    agent_descriptor(&template)
}

/// `checkKiroProviderStatus` for an enabled instance.
pub(super) fn probe(binary: &str, environment: &[(String, String)]) -> Status {
    let unknown = || json!({"status":"unknown"});
    let ran = |args: &[&str], timeout_ms| {
        run_cli(binary, args, probe_timeout("KIRO", timeout_ms), environment)
    };
    let (code, output) = match ran(&["--version"], VERSION_TIMEOUT_MS) {
        Ran::Missing => {
            return Status::new(false, None, "error", unknown())
                .message("Kiro CLI (`kiro-cli`) is not installed or not on PATH.");
        }
        Ran::Failed | Ran::TimedOut => {
            return Status::new(true, None, "error", unknown())
                .message("Failed to run `kiro-cli --version`.");
        }
        Ran::Exited {
            code,
            stdout,
            stderr,
        } => (code, format!("{stdout}\n{stderr}")),
    };
    // `parseCliVersionResult`: a failed run reports no version.
    let version = (code == 0).then(|| cli_version(&output)).flatten();
    if code != 0 {
        return Status::new(true, version, "error", unknown())
            .message("Kiro CLI is installed but failed to run.");
    }
    let whoami = match ran(&["whoami", "--format", "json"], AUTH_TIMEOUT_MS) {
        Ran::Exited { code, stdout, .. } => Some((code, stdout)),
        _ => None,
    };
    let api_key = super::environment_value(environment, "KIRO_API_KEY")
        .is_some_and(|key| !key.trim().is_empty());
    let auth = auth_from_whoami(whoami.as_ref().map(|(c, s)| (*c, s.as_str())), api_key);
    if auth["status"] == "unauthenticated" {
        return Status::new(true, version, "error", auth)
            .message("Kiro CLI is installed but not signed in. Run `kiro-cli login`.");
    }
    if auth["status"] != "authenticated" {
        return Status::new(true, version, "warning", auth)
            .message("Could not confirm the Kiro sign-in. Run `kiro-cli whoami` to check.");
    }
    // Signed out, `--list-models` starts a browser login and the agent probe fails, so both wait
    // for `whoami` to confirm the account.
    let timeout = probe_timeout("KIRO", AUTH_TIMEOUT_MS);
    let (listed, agents) = thread::scope(|scope| {
        let agents = scope.spawn(|| probe_agents(binary, timeout, environment));
        let listed = match run_cli(
            binary,
            &["chat", "--list-models", "--format", "json"],
            timeout,
            environment,
        ) {
            Ran::Exited { code, stdout, .. } => models_from_list(Some((code, &stdout))),
            _ => None,
        };
        (listed, agents.join().ok().flatten())
    });
    let mut status = Status::new(true, version, "ready", auth);
    status.listed = listed;
    status.agents = agents;
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whoami_decides_the_sign_in() {
        assert_eq!(auth_from_whoami(None, false), json!({"status":"unknown"}));
        assert_eq!(
            auth_from_whoami(Some((1, "{\"account\":null}")), false),
            json!({"status":"unauthenticated"})
        );
        assert_eq!(
            auth_from_whoami(Some((2, "boom")), false),
            json!({"status":"unknown"})
        );
        assert_eq!(
            auth_from_whoami(
                Some((
                    0,
                    "{\"email\":\"a@b.c\",\"accountType\":\"BuilderId\"}\nProfile:\n x"
                )),
                false
            ),
            json!({"status":"authenticated","label":"Kiro account","email":"a@b.c"})
        );
        // An API key in the environment wins over the account.
        assert_eq!(
            auth_from_whoami(Some((0, "{\"email\":\"a@b.c\"}")), true)["type"],
            "api_key"
        );
        // A first line that is not the expected JSON still means signed in.
        assert_eq!(
            auth_from_whoami(Some((0, "{\"email\":3}")), false),
            json!({"status":"authenticated","label":"Kiro account"})
        );
    }

    #[test]
    fn the_model_list_names_the_default_and_its_effort() {
        let list = json!({"models":[{"model_id":"auto","model_name":"Auto"},
            {"model_id":"kimi-k3"}],"default_model":"auto"})
        .to_string();
        let models = models_from_list(Some((0, &list))).unwrap();
        assert_eq!(models[0]["slug"], "default");
        assert_eq!(models[0]["name"], "Auto");
        assert_eq!(models[0]["aliases"], json!(["auto"]));
        assert_eq!(
            models[1]["capabilities"]["optionDescriptors"][0]["currentValue"],
            "max"
        );
        // An unlisted default is still offered first; a bad entry keeps the built-in list.
        let hidden = json!({"models":[{"model_id":"x"}],"default_model":"hidden"}).to_string();
        let models = models_from_list(Some((0, &hidden))).unwrap();
        assert_eq!(
            (models[0]["name"].as_str(), models.len()),
            (Some("Kiro default"), 2)
        );
        assert!(models_from_list(Some((0, "{\"models\":[{\"model_id\":1}]}"))).is_none());
        assert!(models_from_list(Some((1, &list))).is_none());
    }

    #[test]
    fn the_agent_picker_needs_two_agents() {
        let template = |options: Value| json!({"configOptions":[{"id":"mode","type":"select","currentValue":"a","options":options}]});
        let picker = agent_descriptor(&template(json!([
            {"value":"a","name":"A","description":" first "},
            {"value":"b","name":" ","description":null},
            {"value":" ","name":"blank"},
        ])))
        .unwrap();
        assert_eq!(
            picker,
            json!({"id":"mode","label":"Agent","type":"select","currentValue":"a","options":[
                {"id":"a","label":"A","description":"first","isDefault":true},
                {"id":"b","label":"b"}]})
        );
        assert!(agent_descriptor(&template(json!([{"value":"a","name":"A"}]))).is_none());
        // A template that does not decode offers no picker.
        assert!(agent_descriptor(&template(json!([{"value":"a"}]))).is_none());
    }

    #[test]
    fn every_model_carries_the_agent_picker() {
        let mut status = Status::pending(true);
        status.agents = Some(json!({"id":"mode","options":[]}));
        let models = status.models(&json!(["mine"]));
        assert_eq!(models.len(), 2);
        assert!(
            models
                .iter()
                .all(|m| m["capabilities"]["optionDescriptors"][0]["id"] == "mode")
        );
        assert_eq!(
            Status::pending(false).fields(false, "now")["status"],
            "disabled"
        );
    }
}
