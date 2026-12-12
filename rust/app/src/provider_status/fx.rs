//! The status of an fx instance: a port of `buildInitialFxProviderSnapshot`,
//! `checkFxProviderStatus` and `readFxDefaultChoice` (packages/provider-fx/src/server/status.ts),
//! adapted from Ferrum's `provider_status/fx.rs` (MIT, Portions Copyright T3 Tools Inc.).
//!
//! `fx --version`, `fx status --json` (the default backend and model) and, for every backend (the
//! built-in gateway, Codex and Grok ones and the endpoints in fx's profile settings), its sign-in
//! and `fx models --json`. None of them opens an ACP session, which fx would save.
//!
//! Not ported: the version advisory and update capabilities, which Rust reports for no driver yet.
use super::{Ran, cli_version, probe_timeout, run_cli, run_cli_in};
use serde_json::{Map, Value, json};
use std::{path::Path, thread, time::Duration};

const VERSION_TIMEOUT_MS: u64 = 10_000;
/// `AUTH_PROBE_TIMEOUT_MS`.
const AUTH_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_MODEL_SLUG: &str = "default";
/// fx 0.0.14+'s ACP mode that `fx status` lists when fx offers Full access.
const FULL_ACCESS_MODE_ID: &str = "full-access";
/// `FX_SUPPORTED_RUNTIME_MODES`; Full access is added where `fx status` lists it.
const RUNTIME_MODES: [&str; 2] = ["approval-required", "auto"];
/// fx's built-in backends, in the order its `provider` option lists them: id, name and the
/// command that signs in to it.
const BUILT_IN_BACKENDS: [(&str, &str, &str); 3] = [
    ("gateway", "Vercel AI Gateway", "fx login"),
    ("codex", "Codex subscription", "fx login codex"),
    ("grok", "Grok subscription", "fx login grok"),
];

/// `FX_EFFORT_OPTION_DESCRIPTOR`, which every fx model carries.
fn capabilities() -> Value {
    let options: Vec<Value> = [
        ("auto", "Auto"),
        ("low", "Low"),
        ("medium", "Medium"),
        ("high", "High"),
        ("xhigh", "Extra High"),
        ("max", "Max"),
    ]
    .iter()
    .map(|(id, label)| {
        let mut option = json!({"id":id,"label":label});
        if *id == "medium" {
            option["isDefault"] = true.into();
        }
        option
    })
    .collect();
    json!({"optionDescriptors":[{"id":"effort","label":"Effort","type":"select","options":options}]})
}

/// What `fx status` and `fx models` report for one backend (`FxBackendProbe`).
#[derive(Clone)]
struct Backend {
    id: String,
    name: String,
    /// `None` when its status could not be read.
    signed_in: Option<bool>,
    sign_in_hint: String,
    models: Option<Vec<String>>,
}

/// What a probe found, or what an instance reports before one.
#[derive(Clone)]
pub(crate) struct Status {
    installed: bool,
    version: Option<String>,
    state: &'static str,
    auth: Value,
    message: Option<String>,
    /// The model `fx status` reports, which "Default" names.
    default_model: Option<String>,
    backends: Vec<Backend>,
    full_access: bool,
}

impl Status {
    fn new(installed: bool, version: Option<String>, state: &'static str, auth: Value) -> Self {
        Self {
            installed,
            version,
            state,
            auth,
            message: None,
            default_model: None,
            backends: Vec::new(),
            full_access: false,
        }
    }

    fn message(mut self, message: &str) -> Self {
        self.message = Some(message.to_owned());
        self
    }

    /// `buildInitialFxProviderSnapshot`.
    pub(crate) fn pending(enabled: bool) -> Self {
        Self::new(enabled, None, "warning", json!({"status":"unknown"})).message(if enabled {
            "Checking fx CLI availability..."
        } else {
            "fx is disabled in Appz Studio settings."
        })
    }

    /// The fields of a catalog entry (`buildServerProvider` and `snapshot`).
    pub(crate) fn fields(&self, enabled: bool, checked_at: &str) -> Value {
        let mut modes = RUNTIME_MODES.to_vec();
        if self.full_access {
            modes.push(FULL_ACCESS_MODE_ID);
        }
        let mut fields = json!({
            "installed":self.installed,"version":self.version,
            "status":if enabled { self.state } else { "disabled" },
            "auth":self.auth,"checkedAt":checked_at,
            "showInteractionModeToggle":false,"supportedRuntimeModes":modes,
            // Every `fx acp` session is saved under `~/.fx` and ACP has no session delete.
            "supportsTextGeneration":false,
        });
        if let Some(message) = &self.message {
            fields["message"] = message.as_str().into();
        }
        if !self.backends.is_empty() {
            fields["subProviders"] = self.sub_providers();
        }
        fields
    }

    /// `fxSubProviders`: each backend, with why a signed-out one cannot run. A failed listing
    /// does not stop a backend's models from running.
    fn sub_providers(&self) -> Value {
        self.backends
            .iter()
            .map(|backend| {
                let mut entry = Map::new();
                entry.insert("name".into(), backend.name.as_str().into());
                if backend.signed_in == Some(false) {
                    entry.insert(
                        "unavailableReason".into(),
                        backend.sign_in_hint.as_str().into(),
                    );
                }
                Value::Object(entry)
            })
            .collect()
    }

    /// `fxModels`: "Default" (named after the model `fx status` reports), the models of every
    /// backend that may be signed in with the backend in the slug, then the custom models.
    pub(crate) fn models(&self, custom: &Value) -> Vec<Value> {
        let mut models = vec![json!({
            "slug":DEFAULT_MODEL_SLUG,
            "name":match &self.default_model {
                Some(model) => format!("Default ({model})"),
                None => "Default".to_owned(),
            },
            "isCustom":false,"isDefault":true,"capabilities":capabilities(),
        })];
        for backend in self.backends.iter().filter(|b| b.signed_in != Some(false)) {
            let mut seen: Vec<&String> = Vec::new();
            for id in backend.models.iter().flatten() {
                if seen.contains(&id) {
                    continue;
                }
                seen.push(id);
                models.push(json!({
                    "slug":format!("{}:{id}", backend.id),"name":id,
                    "subProvider":backend.name,"isCustom":false,"capabilities":capabilities(),
                }));
            }
        }
        crate::provider_jobs::with_custom_models(models, custom, &capabilities())
    }
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// `FxStatus`: an object whose `auth`, `auth_help`, `model` and `model_source`, when present, are
/// strings, and whose `modes` is a list of `{id}`.
#[derive(Default)]
struct Reported {
    auth: Option<String>,
    auth_help: Option<String>,
    model: Option<String>,
    model_source: Option<String>,
    modes: Option<Vec<String>>,
}

fn decode_status(stdout: &str) -> Option<Reported> {
    let value: Value = serde_json::from_str(stdout).ok()?;
    let object = value.as_object()?;
    let field = |key: &str| match object.get(key) {
        None => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        Some(_) => None,
    };
    let modes = match object.get("modes") {
        None => None,
        Some(Value::Array(modes)) => Some(
            modes
                .iter()
                .map(|mode| mode.as_object()?.get("id")?.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()?,
        ),
        Some(_) => return None,
    };
    Some(Reported {
        auth: field("auth")?,
        auth_help: field("auth_help")?,
        model: field("model")?,
        model_source: field("model_source")?,
        modes,
    })
}

/// `FxModels`: `{"ids": [string, ...]}`.
fn decode_models(stdout: &str) -> Option<Vec<String>> {
    let value: Value = serde_json::from_str(stdout).ok()?;
    value["ids"]
        .as_array()?
        .iter()
        .map(|id| id.as_str().map(str::to_owned))
        .collect()
}

/// `fxAuth`: the login method `fx status` names, `missing` when signed out.
fn auth_of(auth: Option<&str>) -> Value {
    match non_empty(auth) {
        None => json!({"status":"unknown"}),
        Some(method) if method == "missing" => json!({"status":"unauthenticated"}),
        Some(method) => json!({"status":"authenticated","label":method}),
    }
}

/// `fxStatusBackend`: the backend `model_source` names, by its label for a built-in one and its
/// id for a configured endpoint; the gateway otherwise.
fn status_backend(model_source: Option<&str>) -> String {
    match non_empty(model_source) {
        None => "gateway".into(),
        Some(source) => BUILT_IN_BACKENDS
            .iter()
            .find(|(_, name, _)| *name == source)
            .map_or(source, |(id, _, _)| (*id).to_owned()),
    }
}

/// `readFxDefaultChoice`: the backend and model fx starts a new session on in `cwd`, which can
/// come from fx's settings for that folder. None when `fx status --json` fails there or names no
/// model.
pub(crate) fn default_choice(binary: &str, cwd: &Path) -> Option<(String, String)> {
    let timeout = probe_timeout("FX", AUTH_TIMEOUT_MS);
    let stdout = read(binary, &["status", "--json"], timeout, Some(cwd), &[], &[])?;
    let status = decode_status(&stdout)?;
    let model = non_empty(status.model.as_deref())?;
    Some((status_backend(status.model_source.as_deref()), model))
}

/// `readFxCli`: stdout of a successful run, or none.
fn read(
    binary: &str,
    args: &[&str],
    timeout: Duration,
    cwd: Option<&Path>,
    environment: &[(String, String)],
    overrides: &[(&str, &str)],
) -> Option<String> {
    match run_cli_in(binary, args, timeout, cwd, environment, overrides) {
        Ran::Exited {
            code: 0, stdout, ..
        } => Some(stdout),
        _ => None,
    }
}

/// `readFxConfiguredBackends`: the `providers` keys of fx's profile settings (`$FX_HOME`, else
/// `$HOME/.fx`) that fx accepts as ids and that are not built-in names.
fn configured_backends(environment: &[(String, String)]) -> Vec<String> {
    let trimmed = |name: &str| {
        super::environment_value(environment, name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let profile = match (trimmed("FX_HOME"), trimmed("HOME")) {
        (Some(fx_home), _) => std::path::PathBuf::from(fx_home),
        (None, Some(home)) => Path::new(&home).join(".fx"),
        _ => return Vec::new(),
    };
    let Ok(text) = std::fs::read_to_string(profile.join("settings.json")) else {
        return Vec::new();
    };
    let Ok(Value::Object(settings)) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(Value::Object(providers)) = settings.get("providers") else {
        return Vec::new();
    };
    providers
        .keys()
        .filter(|id| {
            valid_backend_id(id)
                && !BUILT_IN_BACKENDS
                    .iter()
                    .any(|(built_in, _, _)| *built_in == id.to_lowercase())
        })
        .cloned()
        .collect()
}

/// fx's own id rule, `^[A-Za-z][\w-]*$`.
fn valid_backend_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
}

/// `probeFxBackend`: `FX_PROVIDER` points `fx status` and `fx models` at one backend. fx refuses
/// a backend without a saved model unless `FX_MODEL` names one; any value does, since neither
/// command uses it.
fn probe_backend(
    binary: &str,
    id: &str,
    name: &str,
    login: Option<&str>,
    environment: &[(String, String)],
) -> Backend {
    let timeout = probe_timeout("FX", AUTH_TIMEOUT_MS);
    let env = [
        ("MISE_OFFLINE", "1"),
        ("FX_PROVIDER", id),
        ("FX_MODEL", DEFAULT_MODEL_SLUG),
    ];
    let status = read(
        binary,
        &["status", "--json"],
        timeout,
        None,
        environment,
        &env,
    )
    .and_then(|stdout| decode_status(&stdout));
    let signed_in =
        match auth_of(status.as_ref().and_then(|s| s.auth.as_deref()))["status"].as_str() {
            Some("authenticated") => Some(true),
            Some("unauthenticated") => Some(false),
            _ => None,
        };
    let models = if signed_in == Some(false) {
        None
    } else {
        read(
            binary,
            &["models", "--json"],
            timeout,
            None,
            environment,
            &env,
        )
        .and_then(|stdout| decode_models(&stdout))
        .map(|ids| ids.iter().filter_map(|id| non_empty(Some(id))).collect())
    };
    let sign_in_hint = match login {
        Some(login) => format!("Signed out. Run `{login}` on this machine."),
        None => non_empty(status.as_ref().and_then(|s| s.auth_help.as_deref()))
            .unwrap_or_else(|| "fx has no credential for this backend.".into()),
    };
    Backend {
        id: id.to_owned(),
        name: name.to_owned(),
        signed_in,
        sign_in_hint,
        models,
    }
}

/// `checkFxProviderStatus` for an enabled instance.
pub(super) fn probe(binary: &str, environment: &[(String, String)]) -> Status {
    let unknown = || json!({"status":"unknown"});
    let version = match run_cli(
        binary,
        &["--version"],
        probe_timeout("FX", VERSION_TIMEOUT_MS),
        environment,
    ) {
        Ran::Missing => {
            return Status::new(false, None, "error", unknown())
                .message("fx is not installed or not on PATH.");
        }
        Ran::Failed | Ran::TimedOut => {
            return Status::new(true, None, "error", unknown())
                .message("Failed to run `fx --version`.");
        }
        Ran::Exited {
            code: 0,
            stdout,
            stderr,
        } => cli_version(&format!("{stdout}\n{stderr}")),
        // `parseCliVersionResult`: a failed run reports no version.
        Ran::Exited { .. } => {
            return Status::new(true, None, "error", unknown())
                .message("fx is installed but failed to run.");
        }
    };
    let timeout = probe_timeout("FX", AUTH_TIMEOUT_MS);
    let status = read(
        binary,
        &["status", "--json"],
        timeout,
        None,
        environment,
        &[("MISE_OFFLINE", "1")],
    )
    .and_then(|stdout| decode_status(&stdout))
    .unwrap_or_default();
    let mut targets: Vec<(String, String, Option<&str>)> = BUILT_IN_BACKENDS
        .iter()
        .map(|(id, name, login)| ((*id).to_owned(), (*name).to_owned(), Some(*login)))
        .collect();
    targets.extend(
        configured_backends(environment)
            .into_iter()
            .map(|id| (id.clone(), id, None)),
    );
    // Every backend at once, as Node does.
    let backends: Vec<Backend> = thread::scope(|scope| {
        let probes: Vec<_> = targets
            .iter()
            .map(|(id, name, login)| {
                scope.spawn(|| probe_backend(binary, id, name, *login, environment))
            })
            .collect();
        probes
            .into_iter()
            .zip(&targets)
            .map(|(probe, (id, name, login))| {
                probe.join().unwrap_or_else(|_| Backend {
                    id: id.clone(),
                    name: name.clone(),
                    signed_in: None,
                    sign_in_hint: login.map_or_else(String::new, str::to_owned),
                    models: None,
                })
            })
            .collect()
    });
    let default_model = non_empty(status.model.as_deref());
    let default_backend_id = status_backend(status.model_source.as_deref());
    let default_backend = backends.iter().find(|b| b.id == default_backend_id);
    // A ready snapshot replaces the model list, so every backend that may be signed in must have
    // listed.
    let listed: Vec<&Backend> = backends
        .iter()
        .filter(|b| b.signed_in != Some(false))
        .collect();
    let listing_failed = listed.is_empty() || listed.iter().any(|b| b.models.is_none());
    let status_auth = auth_of(status.auth.as_deref());
    let auth = match backends.iter().find(|b| b.signed_in == Some(true)) {
        Some(signed_in) if status_auth["status"] != "authenticated" => {
            json!({"status":"authenticated","label":signed_in.name})
        }
        _ => status_auth,
    };
    let (state, message) = match auth["status"].as_str() {
        Some("unauthenticated") => ("error", Some("Run `fx login` to sign in.".to_owned())),
        Some("unknown") => (
            "warning",
            Some("fx is installed but login state could not be determined.".to_owned()),
        ),
        _ if default_backend.is_some_and(|b| b.signed_in == Some(false)) => (
            "warning",
            Some(format!(
                "fx's default backend, {}, is signed out. Pick a model on another backend or sign in.",
                default_backend.map_or("", |b| b.name.as_str())
            )),
        ),
        _ if listing_failed => (
            "warning",
            Some(
                "fx is installed but model listing failed. Model options may be incomplete."
                    .to_owned(),
            ),
        ),
        _ => ("ready", None),
    };
    let mut result = Status::new(true, version, state, auth);
    result.message = message;
    result.default_model = default_model;
    result.backends = backends;
    result.full_access = status
        .modes
        .is_some_and(|modes| modes.iter().any(|mode| mode == FULL_ACCESS_MODE_ID));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend(id: &str, signed_in: Option<bool>, models: Option<&[&str]>) -> Backend {
        Backend {
            id: id.into(),
            name: id.to_uppercase(),
            signed_in,
            sign_in_hint: format!("sign in to {id}"),
            models: models.map(|ids| ids.iter().map(|id| (*id).to_owned()).collect()),
        }
    }

    #[test]
    fn the_status_names_its_login_default_model_and_modes() {
        let status = decode_status(
            r#"{"auth":"oauth","model":"m","model_source":"Codex subscription","modes":[{"id":"ask"},{"id":"full-access"}],"extra":1}"#,
        )
        .unwrap();
        assert_eq!(status.auth.as_deref(), Some("oauth"));
        assert_eq!(status_backend(status.model_source.as_deref()), "codex");
        assert_eq!(status.modes.unwrap(), ["ask", "full-access"]);
        // A field of the wrong type, or no object, is no status.
        assert!(decode_status(r#"{"auth":null}"#).is_none());
        assert!(decode_status(r#"{"modes":[{"name":"x"}]}"#).is_none());
        assert!(decode_status("not json").is_none());
        assert_eq!(status_backend(None), "gateway");
        assert_eq!(status_backend(Some(" local ")), "local");
        assert_eq!(
            auth_of(Some("missing")),
            json!({"status":"unauthenticated"})
        );
        assert_eq!(auth_of(Some(" ")), json!({"status":"unknown"}));
        assert_eq!(
            auth_of(Some("oauth ")),
            json!({"status":"authenticated","label":"oauth"})
        );
    }

    #[test]
    fn a_backend_id_follows_fxs_rule() {
        for (id, valid) in [
            ("local", true),
            ("a-b_c1", true),
            ("1a", false),
            ("a b", false),
            ("", false),
        ] {
            assert_eq!(valid_backend_id(id), valid, "{id}");
        }
    }

    #[test]
    fn models_list_each_signed_in_backend_once_with_the_default_first() {
        let mut status = Status::pending(true);
        status.default_model = Some("big".into());
        status.backends = vec![
            backend("gateway", Some(true), Some(&["a", "a", "b"])),
            backend("codex", Some(false), Some(&["hidden"])),
            backend("grok", None, None),
        ];
        let models = status.models(&json!(["mine"]));
        let slugs: Vec<_> = models.iter().map(|m| m["slug"].as_str().unwrap()).collect();
        assert_eq!(slugs, ["default", "gateway:a", "gateway:b", "mine"]);
        assert_eq!(models[0]["name"], "Default (big)");
        assert_eq!(models[1]["subProvider"], "GATEWAY");
        assert_eq!(models[3]["capabilities"], capabilities());
        let fields = status.fields(true, "now");
        assert_eq!(
            fields["subProviders"],
            json!([{"name":"GATEWAY"},{"name":"CODEX","unavailableReason":"sign in to codex"},{"name":"GROK"}])
        );
        assert_eq!(
            fields["supportedRuntimeModes"],
            json!(["approval-required", "auto"])
        );
        status.full_access = true;
        assert_eq!(
            status.fields(true, "now")["supportedRuntimeModes"],
            json!(["approval-required", "auto", "full-access"])
        );
        assert_eq!(status.fields(false, "now")["status"], "disabled");
        assert!(
            Status::pending(true)
                .fields(true, "now")
                .get("subProviders")
                .is_none()
        );
    }
}
