//! Node's ACP Registry status probe: `probeAcpRegistryConfiguration` starts the instance's agent,
//! initializes it and opens a test session, and `buildCheckedAcpRegistrySnapshot` reads sign-in
//! and session management from what it answered. Model, mode and command discovery are not
//! ported; the entry keeps its pending models.
use crate::{
    provider_run::{AcpAgent, acp::Failure},
    serve::acp_registry::{AUTHENTICATION, bounded_text, opaque},
};
use serde_json::{Value, json};
use std::path::Path;

const MAX_AUTH_METHODS: usize = 32;
const MAX_ID_LENGTH: usize = 128;
const MAX_NAME_LENGTH: usize = 160;

/// The entry's fields once `instance`'s agent answered, or `None` when it could not be launched,
/// which its pending entry already reports.
pub(super) fn probe(dir: &Path, instance: &str, config: &Value) -> Option<Value> {
    let (executable, environment, options) =
        crate::provider_jobs::acp_launch(dir, instance).ok()?;
    let options = options.with_url_auth(dir, instance);
    let cwd = std::env::current_dir().unwrap_or_else(|_| dir.to_owned());
    let active = || true;
    let mut agent = match AcpAgent::start(&options, &executable, &environment, &cwd, &active) {
        Ok(agent) => agent,
        Err(failure) => return Some(failed(config, failure, &[])),
    };
    let methods = auth_methods(&agent.initialized);
    Some(
        match agent.call("session/new", json!({"cwd":cwd,"mcpServers":[]}), &active) {
            Ok(session) => {
                // Agents that persist sessions would otherwise keep one empty session per probe.
                if agent.supports("/sessionCapabilities/delete")
                    && let Some(id) = session["sessionId"].as_str()
                {
                    let _ = agent.call("session/delete", json!({"sessionId":id}), &active);
                }
                ready(config, &agent.initialized, &methods)
            }
            Err(failure) => failed(config, failure, &methods),
        },
    )
}

/// `normalizeAcpRegistryAuthMethods`, without the terminal command Node only shows.
fn auth_methods(initialized: &Value) -> Vec<Value> {
    let methods = initialized["authMethods"].as_array().into_iter().flatten();
    methods
        .filter_map(|method| {
            let id = opaque(&method["id"], MAX_ID_LENGTH)?;
            let kind = method["type"].as_str().unwrap_or("agent");
            let names: Vec<&str> = match method["vars"].as_array() {
                Some(vars) if kind == "env_var" => vars
                    .iter()
                    .filter_map(|var| opaque(&var["name"], MAX_ID_LENGTH))
                    .take(16)
                    .collect(),
                _ => Vec::new(),
            };
            let name = bounded_text(&method["name"], MAX_NAME_LENGTH);
            Some(
                json!({"id":id,"name":if name.is_null() { id.into() } else { name },
                "type":kind,"envVarNames":names}),
            )
        })
        .take(MAX_AUTH_METHODS)
        .collect()
}

fn ready(config: &Value, initialized: &Value, methods: &[Value]) -> Value {
    let capabilities = &initialized["agentCapabilities"];
    let has = |pointer: &str| capabilities.pointer(pointer).is_some_and(|v| !v.is_null());
    let mut fields = json!({
        "installed":true,"status":"ready",
        // Discovery sessions and an empty auth-method list do not prove sign-in.
        "auth":{"status":"unknown","canLogout":has("/auth/logout")},
        "setup":{"canInstall":false,"canAuthenticate":!methods.is_empty()},
        "nativeSessions":{
            "canList":has("/sessionCapabilities/list"),
            "canLoad":capabilities["loadSession"] == true,
            "canResume":has("/sessionCapabilities/resume"),
            "canDelete":has("/sessionCapabilities/delete"),
        },
        "configurableProviders":has("/providers"),
    });
    let version = bounded_text(&initialized["agentInfo"]["version"], MAX_ID_LENGTH);
    if config["source"] == "local" && !version.is_null() {
        fields["version"] = version;
    }
    fields
}

/// `acpRegistryProbeFailure` read as `buildCheckedAcpRegistrySnapshot` does: failed discovery is a
/// warning, since an installed agent may still run real turns.
fn failed(config: &Value, failure: Failure, methods: &[Value]) -> Value {
    let detail = match &failure {
        Failure::Error(error) if error["code"] == -32000 => None,
        Failure::Error(error) => Some(error["message"].as_str().unwrap_or_default().to_owned()),
        Failure::TimedOut => {
            return warning(config, methods, json!({"status":"unknown"}), concat!(
                "The ACP agent did not create a test session within 60 seconds. Agent startup may be ",
                "slow; this check retries on the next provider refresh."
            ).into());
        }
        Failure::Closed => Some("The ACP agent closed its connection.".to_owned()),
        Failure::Stopped(reason) => Some(reason.clone()),
    };
    if detail.is_some_and(|detail| !AUTHENTICATION.is_match(&detail)) {
        let message = "The ACP agent could not create a test session.".into();
        return warning(config, methods, json!({"status":"unknown"}), message);
    }
    let method = methods
        .iter()
        .find(|method| method["id"] == config["authMethodId"])
        .or(methods.first());
    let Some(method) = method else {
        let message = "The ACP agent could not complete authentication.".into();
        return warning(
            config,
            methods,
            json!({"status":"unauthenticated"}),
            message,
        );
    };
    let name = method["name"].as_str().unwrap_or_default();
    let names: Vec<&str> = method["envVarNames"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let message = match method["type"].as_str() {
        Some("terminal") => format!(
            "Sign in in provider settings using \"{name}\". The login terminal runs on this environment."
        ),
        Some("env_var") if !names.is_empty() => format!(
            "Set {} under this instance's environment variables in provider settings. T3 Code will detect it on the next provider refresh.",
            names.join(", ")
        ),
        _ => format!("Sign in in provider settings using \"{name}\"."),
    };
    let auth = json!({"status":"unauthenticated","type":method["type"],"label":name});
    warning(config, methods, auth, message)
}

fn warning(config: &Value, methods: &[Value], mut auth: Value, message: String) -> Value {
    auth["canLogout"] = false.into();
    let can_authenticate = if config["source"] == "local" {
        !methods.is_empty()
    } else {
        config["agentId"].as_str().is_some_and(|id| !id.is_empty())
    };
    json!({
        "installed":true,"status":"warning","auth":auth,"message":message,
        "setup":{"canInstall":false,"canAuthenticate":can_authenticate},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE_AGENT: &str = r#"
const mode = process.argv[2];
let opening;
const send = (message) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
require("readline").createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params, result: answer } = JSON.parse(line);
  if (id === "sign-in") {
    return send(answer.action === "accept" ? { id: opening, result: { sessionId: "probe" } }
      : { id: opening, error: { code: -32000, message: "Authentication required" } });
  }
  if (id === undefined) return;
  if (method === "initialize" && mode === "url" && !params.clientCapabilities.elicitation?.url) {
    return send({ id, error: { code: -1, message: "no url elicitation" } });
  }
  if (method === "session/new" && mode === "url") {
    opening = id;
    return send({ id: "sign-in", method: "elicitation/create", params: { mode: "url",
      elicitationId: "login-1", url: "https://login.test/device", message: "Open the link" } });
  }
  const results = {
    initialize: { protocolVersion: 1,
      agentInfo: { name: "fake", version: " 2.1.0 " },
      agentCapabilities: { loadSession: true, auth: { logout: {} },
        sessionCapabilities: { list: {}, delete: {} } },
      authMethods: [
        { id: "browser", name: "Browser", type: "terminal" },
        { id: "key", name: "API key", type: "env_var", vars: [{ name: "FAKE_KEY" }] },
        { id: " bad" } ] },
    "session/new": mode === "ready" ? { sessionId: "probe" } : undefined,
    "session/delete": {},
  };
  const error = mode === "signed-out" ? { code: -32000, message: "Authentication required" }
    : { code: -1, message: "boom" };
  const result = results[method];
  process.stdout.write(JSON.stringify(result === undefined
    ? { jsonrpc: "2.0", id, error } : { jsonrpc: "2.0", id, result }) + "\n");
});
"#;

    fn probed(mode: &str, auth_method: Option<&str>) -> Value {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("userdata");
        std::fs::create_dir_all(&state).unwrap();
        let script = dir.path().join("agent.cjs");
        std::fs::write(&script, FAKE_AGENT).unwrap();
        let config = json!({"source":"local","commandPath":"node","authMethodId":auth_method,
            "commandArgs":[script.to_str().unwrap(), mode]});
        std::fs::write(
            state.join("settings.json"),
            json!({"providerInstances":{"fake":{"driver":"acpRegistry","config":config}}})
                .to_string(),
        )
        .unwrap();
        let accepting = (mode == "url").then(|| {
            std::thread::spawn({
                let state = state.clone();
                move || loop {
                    if let Some(action) = super::super::url_auth::current(&state, "fake") {
                        let payload =
                            json!({"instanceId":"fake","elicitationId":action["elicitationId"]});
                        return (
                            action,
                            super::super::accept_url_auth(&state, &payload).unwrap(),
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            })
        });
        let probed = probe(&state, "fake", &config).unwrap();
        if let Some(accepting) = accepting {
            let (action, accepted) = accepting.join().unwrap();
            assert_eq!(action["url"], "https://login.test/device");
            assert_eq!(action["message"], "Open the link");
            assert_eq!(accepted, json!({"accepted":true}));
            assert!(super::super::url_auth::current(&state, "fake").is_none());
        }
        probed
    }

    #[test]
    fn an_accepted_url_sign_in_lets_the_probe_open_its_session() {
        assert_eq!(probed("url", None)["status"], "ready");
    }

    #[test]
    fn a_ready_agent_reports_session_management_like_node() {
        assert_eq!(
            probed("ready", None),
            json!({"installed":true,"status":"ready","version":"2.1.0",
                "auth":{"status":"unknown","canLogout":true},
                "setup":{"canInstall":false,"canAuthenticate":true},
                "nativeSessions":{"canList":true,"canLoad":true,"canResume":false,"canDelete":true},
                "configurableProviders":false})
        );
    }

    #[test]
    fn a_signed_out_agent_names_its_sign_in_method() {
        let terminal = probed("signed-out", None);
        assert_eq!(terminal["status"], "warning");
        assert_eq!(
            terminal["auth"],
            json!({"status":"unauthenticated","type":"terminal","label":"Browser","canLogout":false})
        );
        assert_eq!(
            terminal["message"],
            "Sign in in provider settings using \"Browser\". The login terminal runs on this environment."
        );
        let key = probed("signed-out", Some("key"));
        assert_eq!(
            key["message"],
            "Set FAKE_KEY under this instance's environment variables in provider settings. T3 Code will detect it on the next provider refresh."
        );
        let failed = probed("broken", None);
        assert_eq!(
            failed["auth"],
            json!({"status":"unknown","canLogout":false})
        );
        assert_eq!(
            failed["message"],
            "The ACP agent could not create a test session."
        );
    }
}
