use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{LazyLock, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

type ReadCache = HashMap<(PathBuf, String, String, String), Option<String>>;
static CACHE: LazyLock<Mutex<ReadCache>> = LazyLock::new(Default::default);
static OP_REFERENCE: LazyLock<regex::Regex> = LazyLock::new(|| {
    let name = r"[A-Za-z0-9._-](?:[A-Za-z0-9 ._-]*[A-Za-z0-9._-])?";
    regex::Regex::new(&format!(
        r"\Aop://{name}(?:/{name}){{2,3}}(?:\?[a-z-]+=[A-Za-z0-9_-]+)?\z"
    ))
    .unwrap()
});

fn account(config: &Value) -> Option<&str> {
    config["account"].as_str().filter(|account| {
        account.len() <= 253
            && account
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && account
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    })
}

fn public_config(value: &Value) -> Option<Value> {
    let label = value["label"].as_str()?.trim();
    if label.is_empty() || value["kind"] != "one_password" {
        return None;
    }
    Some(
        json!({"kind":"one_password","label":label,"config":{"account":account(&value["config"])?}}),
    )
}

pub(super) fn project(settings: &Value) -> Value {
    Value::Object(
        settings["secretProviders"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(id, provider)| Some((id.clone(), public_config(provider)?)))
            .collect(),
    )
}

pub(super) fn patch(settings: &mut Value, patch: &Value) -> Option<()> {
    let providers = settings
        .as_object_mut()?
        .entry("secretProviders")
        .or_insert_with(|| json!({}))
        .as_object_mut()?;
    for (id, entry) in patch.as_object()? {
        if id == "T3CodeBuiltInVault"
            || id.len() > 64
            || !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        {
            return None;
        }
        if entry.is_null() {
            providers.remove(id);
        } else {
            providers.insert(id.clone(), public_config(entry)?);
        }
    }
    Some(())
}

pub(super) fn remove_provider_references(settings: &mut Value, removed: &Value) {
    let references_removed = |secret: &Value| {
        secret["provider"]
            .as_str()
            .is_some_and(|id| removed.get(id).is_some_and(Value::is_null))
    };
    if let Some(instances) = settings
        .get_mut("providerInstances")
        .and_then(Value::as_object_mut)
    {
        for instance in instances.values_mut() {
            if let Some(environment) = instance
                .get_mut("environment")
                .and_then(Value::as_array_mut)
            {
                environment.retain(|row| !references_removed(&row["secret"]));
            }
            for field in ["apiKey", "serverPassword"] {
                if instance
                    .get("config")
                    .is_some_and(|config| references_removed(&config[field]))
                {
                    instance["config"][field] = "".into();
                }
            }
        }
    }
}

fn saved_settings(dir: &Path) -> Value {
    fs::read(dir.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or_default()
}

/// Reads a secret once per server life, including a failed read, so rebuilds never re-prompt
/// an unlock. [`invalidate`] and [`read_fresh`] are the only ways to read again.
pub(super) fn read(dir: &Path, secret: &Value) -> Option<String> {
    let (key, plan) = plan(dir, secret)?;
    CACHE
        .lock()
        .ok()?
        .entry(key)
        .or_insert_with(|| plan.read_value())
        .clone()
}

/// Node's `SecretResolver.read(..., {fresh: true})`: asks the provider again and returns its
/// answer. An unreadable answer does not replace a value that is already held.
pub(super) fn read_fresh(dir: &Path, secret: &Value) -> Option<String> {
    let (key, plan) = plan(dir, secret)?;
    let mut cache = CACHE.lock().ok()?;
    let value = plan.read_value();
    if value.is_some() || !cache.contains_key(&key) {
        cache.insert(key, value.clone());
    }
    value
}

/// Forgets the given `(provider, reference)` pairs, or every reference of `dir`, so the next read
/// asks the provider again.
pub(crate) fn invalidate(dir: &Path, references: Option<&[(String, String)]>) {
    if let Ok(mut cache) = CACHE.lock() {
        cache.retain(|(cached, provider, reference, _), _| {
            cached != dir
                || references.is_some_and(|references| {
                    !references
                        .iter()
                        .any(|(id, name)| id == provider && name == reference)
                })
        });
    }
}

/// The name the user gave a secret provider, or its id when it has none or is gone.
pub(super) fn label(dir: &Path, provider: &str) -> String {
    let saved = saved_settings(dir);
    saved["secretProviders"][provider]["label"]
        .as_str()
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if provider == VAULT_PROVIDER && vault_executable().is_some() {
                VAULT_LABEL.into()
            } else {
                provider.into()
            }
        })
}

pub(crate) const VAULT_PROVIDER: &str = "T3CodeBuiltInVault";
const VAULT_LABEL: &str = "Appz Studio Vault";
const VAULT_PREFIX: &str = "vault://";

fn vault_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// Node's `manageVault`: one `VaultOperation` for the native vault, answered with a
/// `VaultStatus`. Anything the vault does not answer in that shape is `unavailable`. `Err` is an
/// invalid operation.
pub(super) fn manage_vault(dir: &Path, operation: &Value) -> Result<Value, String> {
    manage_vault_with(vault_executable(), dir.join("vault.json"), operation)
}

fn manage_vault_with(
    executable: Option<PathBuf>,
    file: PathBuf,
    operation: &Value,
) -> Result<Value, String> {
    let text = |key: &str, max: usize| {
        operation[key]
            .as_str()
            .filter(|value| !value.is_empty() && value.chars().count() <= max)
    };
    let name = || text("name", 128).filter(|name| vault_name(name));
    let fields: &[&str] = match operation["action"].as_str() {
        Some("status") => &[],
        Some("create" | "unlock") if text("passphrase", 1024).is_some() => &["passphrase"],
        Some("set") if name().is_some() && text("value", 16_384).is_some() => &["name", "value"],
        Some("remove") if name().is_some() => &["name"],
        _ => return Err("Invalid vault operation".into()),
    };
    let mut request = json!({"action":operation["action"]});
    for field in fields {
        request[*field] = operation[*field].clone();
    }
    let Some(executable) = executable else {
        return Ok(json!({"status":"unavailable"}));
    };
    let response = std::thread::spawn(move || call_vault(executable, file, request.to_string()))
        .join()
        .ok()
        .flatten();
    Ok(response
        .filter(vault_status)
        .unwrap_or_else(|| json!({"status":"unavailable"})))
}

/// Node's `VaultStatus` schema.
fn vault_status(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    match value["status"].as_str() {
        Some("missing" | "locked" | "unavailable") => object.len() == 1,
        Some("ready") => {
            object.len() == 2
                && value["names"].as_array().is_some_and(|names| {
                    names
                        .iter()
                        .all(|name| name.as_str().is_some_and(vault_name))
                })
        }
        Some("error") => object.len() == 2 && value["message"].is_string(),
        _ => false,
    }
}

/// The references `manageVault` changed: the named one for `set` and `remove`, else every name
/// the vault reports.
pub(super) fn vault_references(operation: &Value, status: &Value) -> Vec<(String, String)> {
    if status["status"] != "ready" || operation["action"] == "status" {
        return Vec::new();
    }
    let names: Vec<&str> = if matches!(operation["action"].as_str(), Some("set" | "remove")) {
        operation["name"].as_str().into_iter().collect()
    } else {
        status["names"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    };
    names
        .into_iter()
        .map(|name| (VAULT_PROVIDER.to_owned(), format!("{VAULT_PREFIX}{name}")))
        .collect()
}

fn pair(secret: &Value) -> Option<(String, String)> {
    Some((
        secret["provider"].as_str()?.to_owned(),
        secret["reference"].as_str()?.to_owned(),
    ))
}

/// The secret references an instance's settings read: environment rows and the secret config
/// fields, as `remove_provider_references` clears them.
fn instance_references(instance: &Value) -> Vec<(String, String)> {
    let rows = instance["environment"].as_array().into_iter().flatten();
    rows.filter_map(|row| pair(&row["secret"]))
        .chain(
            ["apiKey", "serverPassword"]
                .into_iter()
                .filter_map(|field| pair(&instance["config"][field])),
        )
        .collect()
}

/// `(instance, its references)` for enabled instances, or only `selected`, that read any secret.
fn referencing_instances(
    dir: &Path,
    selected: Option<&str>,
) -> Vec<(String, Vec<(String, String)>)> {
    let enabled: std::collections::HashSet<_> = crate::provider_jobs::instances(dir)
        .into_iter()
        .filter(|instance| instance.enabled)
        .map(|instance| instance.id)
        .collect();
    let saved = super::rpc_config::effective_saved_settings(dir);
    saved["providerInstances"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(id, _)| enabled.contains(*id) && selected.is_none_or(|selected| selected == *id))
        .map(|(id, instance)| (id.clone(), instance_references(instance)))
        .filter(|(_, references)| !references.is_empty())
        .collect()
}

/// Node's `reloadSecrets`: forgets the secrets of enabled instances, or only `selected`, so the
/// refresh that follows reads them again.
pub(super) fn reload(dir: &Path, selected: Option<&str>) {
    let references: Vec<_> = referencing_instances(dir, selected)
        .into_iter()
        .flat_map(|(_, references)| references)
        .collect();
    if !references.is_empty() {
        invalidate(dir, Some(&references));
    }
}

/// Node's `applySecretAndRefresh`: re-checks the enabled instances that read any of `changed`.
/// With `forget`, the held values are dropped first so the re-check reads them again.
fn refresh_using(dir: &Path, changed: &[(String, String)], forget: bool) {
    if changed.is_empty() {
        return;
    }
    if forget {
        invalidate(dir, Some(changed));
    }
    for (id, references) in referencing_instances(dir, None) {
        if references
            .iter()
            .any(|reference| changed.contains(reference))
        {
            crate::provider_status::refresh(dir, Some(&id));
        }
    }
}

/// `server.manageVault`: the vault's status after the operation. A changed store re-checks the
/// instances that read the names it changed.
pub(super) fn manage_vault_and_refresh(dir: &Path, operation: &Value) -> Result<Value, String> {
    let status = manage_vault(dir, operation)?;
    refresh_using(dir, &vault_references(operation, &status), true);
    Ok(status)
}

/// `server.checkSecretSource`: reads one secret fresh and never returns the value. A readable
/// secret re-checks the instances that read it.
pub(super) fn check_source(dir: &Path, source: &Value) -> Value {
    if read_fresh(dir, source).is_none() {
        let provider = source["provider"].as_str().unwrap_or_default();
        return json!({"_tag":"Failed","detail":format!(
            "Could not read this secret from \"{}\". Check the provider's settings and that its store is unlocked.",
            label(dir, provider),
        )});
    }
    if let Some(reference) = pair(source) {
        refresh_using(dir, &[reference], false);
    }
    json!({"_tag":"Resolved"})
}

fn call_vault(executable: PathBuf, file: PathBuf, input: String) -> Option<Value> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let mut command = Command::new(executable);
    command.arg(file.as_os_str());
    let bytes = runtime.block_on(output(command, Some(input), 30))?;
    serde_json::from_slice(&bytes).ok()
}

type CacheKey = (PathBuf, String, String, String);

fn plan(dir: &Path, secret: &Value) -> Option<(CacheKey, Plan)> {
    let provider = secret["provider"].as_str()?;
    let reference = secret["reference"]
        .as_str()
        .filter(|value| value.len() <= 1024)?;
    let saved = saved_settings(dir);
    let configured = &saved["secretProviders"][provider];
    let plan = if configured["kind"] == "one_password" && OP_REFERENCE.is_match(reference) {
        let account = account(&configured["config"])?;
        let executable = crate::provider_run::binary(Path::new("op")).ok()?;
        Plan::OnePassword(executable, account.to_owned(), reference.to_owned())
    } else if provider == VAULT_PROVIDER
        && (configured.is_null() || configured["kind"] == "t3_vault")
    {
        let name = reference
            .strip_prefix(VAULT_PREFIX)
            .filter(|name| vault_name(name))?;
        Plan::Vault(vault_executable()?, dir.join("vault.json"), name.to_owned())
    } else {
        return None;
    };
    let key = (
        dir.to_owned(),
        provider.to_owned(),
        reference.to_owned(),
        configured["config"].to_string(),
    );
    Some((key, plan))
}

fn vault_executable() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "t3-vault.exe"
    } else {
        "t3-vault"
    };
    let executable = std::env::current_exe().ok()?;
    let root = executable.parent()?;
    std::env::var_os("T3CODE_VAULT_PATH")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
        .or_else(|| {
            [
                root.join(name),
                root.join("resources/vault").join(name),
                root.join("../Resources/vault").join(name),
            ]
            .into_iter()
            .find(|path| path.is_file())
        })
}

enum Plan {
    OnePassword(PathBuf, String, String),
    Vault(PathBuf, PathBuf, String),
}

impl Plan {
    /// A usable value, read on its own thread because the catalog and turn worker can call this
    /// from different runtime contexts.
    fn read_value(self) -> Option<String> {
        std::thread::spawn(move || self.read())
            .join()
            .ok()
            .flatten()
            .filter(|value| !value.trim().is_empty() && !value.contains('\0'))
    }

    fn read(self) -> Option<String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        match self {
            Self::OnePassword(executable, account, reference) => {
                let mut command = Command::new(executable);
                command.args([
                    "--cache=false",
                    "read",
                    &format!("--account={account}"),
                    "--no-newline",
                    &reference,
                ]);
                Some(
                    String::from_utf8_lossy(&runtime.block_on(output(command, None, 15))?)
                        .into_owned(),
                )
            }
            Self::Vault(executable, file, name) => {
                let mut command = Command::new(executable);
                command.arg(file.as_os_str());
                let input = json!({"action":"read","names":[name]}).to_string();
                let bytes = runtime.block_on(output(command, Some(input), 30))?;
                let response = serde_json::from_slice::<Value>(&bytes).ok()?;
                let [value] = response["values"].as_array()?.as_slice() else {
                    return None;
                };
                value.as_str().map(str::to_owned)
            }
        }
    }
}

async fn output(mut command: Command, input: Option<String>, seconds: u64) -> Option<Vec<u8>> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?.take(LIMIT + 1);
    let mut bytes = Vec::new();
    let stdin = child.stdin.take();
    let send = async move {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            stdin.write_all(input.as_bytes()).await?;
        }
        Ok(())
    };
    let (status, _, _) = tokio::time::timeout(Duration::from_secs(seconds), async {
        tokio::try_join!(child.wait(), stdout.read_to_end(&mut bytes), send)
    })
    .await
    .ok()?
    .ok()?;
    (status.success() && bytes.len() as u64 <= LIMIT).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removing_external_provider_clears_its_provider_references() {
        let reference = json!({"provider":"fixture","reference":"op://vault/item/password"});
        let mut settings = json!({
            "providerInstances":{"open":{"driver":"opencode","config":{"serverPassword":reference},
              "environment":[{"name":"TOKEN","value":"","sensitive":true,"secret":reference}]}},
        });
        patch(&mut settings, &json!({"fixture":{
            "kind":"one_password","label":"Fixture","config":{"account":"work.example","other":"private"}
        }})).unwrap();
        assert_eq!(
            project(&settings)["fixture"]["config"],
            json!({"account":"work.example"})
        );
        let remove = json!({"fixture":null});
        patch(&mut settings, &remove).unwrap();
        remove_provider_references(&mut settings, &remove);
        assert_eq!(project(&settings), json!({}));
        assert_eq!(
            settings["providerInstances"]["open"]["config"]["serverPassword"],
            ""
        );
        assert_eq!(
            settings["providerInstances"]["open"]["environment"],
            json!([])
        );
    }

    #[test]
    fn vault_reads_over_private_stdin() {
        let node =
            crate::provider_run::binary(Path::new("node")).expect("Node test fixture launcher");
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("vault.cjs");
        fs::write(
            &script,
            r#"
const assert = require("node:assert/strict");
const fs = require("node:fs");
assert.deepEqual(JSON.parse(fs.readFileSync(0)), {action: "read", names: ["fixture"]});
process.stdout.write(JSON.stringify({values: ["fixture secret"]}));
"#,
        )
        .unwrap();
        assert_eq!(
            Plan::Vault(node, script, "fixture".into())
                .read()
                .as_deref(),
            Some("fixture secret")
        );
    }

    #[test]
    fn vault_operations_validate_forward_and_decode_like_node() {
        let node =
            crate::provider_run::binary(Path::new("node")).expect("Node test fixture launcher");
        let dir = tempfile::tempdir().unwrap();
        let vault = |name: &str, body: &str| {
            let script = dir.path().join(name);
            fs::write(&script, body).unwrap();
            script
        };
        let manage = |script: &Path, operation: Value| {
            manage_vault_with(Some(node.clone()), script.to_owned(), &operation)
        };
        // Only the operation's own fields reach the vault, over standard input.
        let set = vault(
            "set.cjs",
            r#"
const assert = require("node:assert/strict");
const input = JSON.parse(require("node:fs").readFileSync(0));
assert.deepEqual(input, {action: "set", name: "fixture.key", value: "secret"});
process.stdout.write(JSON.stringify({status: "ready", names: ["fixture.key", "other"]}));
"#,
        );
        let operation = json!({"action":"set","name":"fixture.key","value":"secret","extra":1});
        let status = manage(&set, operation.clone()).unwrap();
        assert_eq!(
            status,
            json!({"status":"ready","names":["fixture.key","other"]})
        );
        assert_eq!(
            vault_references(&operation, &status),
            [(VAULT_PROVIDER.to_owned(), "vault://fixture.key".to_owned())]
        );
        let unlock = json!({"action":"unlock","passphrase":"p"});
        assert_eq!(vault_references(&unlock, &status).len(), 2);
        assert!(vault_references(&json!({"action":"status"}), &status).is_empty());
        assert!(vault_references(&unlock, &json!({"status":"locked"})).is_empty());

        for operation in [
            json!({"action":"set","name":"bad name","value":"v"}),
            json!({"action":"set","name":"ok","value":""}),
            json!({"action":"create","passphrase":""}),
            json!({"action":"unlock"}),
            json!({"action":"read","names":["ok"]}),
            json!({"action":"remove","name":"x".repeat(129)}),
        ] {
            assert!(manage(&set, operation.clone()).is_err(), "{operation}");
        }
        let status = json!({"action":"status"});
        assert_eq!(
            manage_vault_with(None, dir.path().join("vault.json"), &status).unwrap(),
            json!({"status":"unavailable"})
        );
        for answer in [
            r#"{"status":"ready","names":["bad name"]}"#,
            r#"{"status":"locked","extra":true}"#,
            r#"{"status":"error"}"#,
            "not json",
        ] {
            let script = vault("answer.cjs", &format!("process.stdout.write({answer:?});"));
            assert_eq!(
                manage(&script, status.clone()).unwrap(),
                json!({"status":"unavailable"}),
                "{answer}"
            );
        }
        let failed = vault(
            "failed.cjs",
            r#"process.stdout.write('{"status":"missing"}'); process.exit(1);"#,
        );
        assert_eq!(
            manage(&failed, status.clone()).unwrap(),
            json!({"status":"unavailable"})
        );
        let error = vault(
            "error.cjs",
            r#"process.stdout.write('{"status":"error","message":"wrong passphrase"}');"#,
        );
        assert_eq!(
            manage(&error, status).unwrap()["message"],
            "wrong passphrase"
        );
    }

    #[test]
    fn invalidate_forgets_only_the_named_references_of_one_state_directory() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let key = |dir: &Path, reference: &str| {
            (
                dir.to_owned(),
                VAULT_PROVIDER.to_owned(),
                reference.to_owned(),
                "null".to_owned(),
            )
        };
        {
            let mut cache = CACHE.lock().unwrap();
            for reference in ["vault://a", "vault://b"] {
                cache.insert(key(dir.path(), reference), None);
                cache.insert(key(other.path(), reference), None);
            }
        }
        invalidate(
            dir.path(),
            Some(&[(VAULT_PROVIDER.to_owned(), "vault://a".to_owned())]),
        );
        let held = |dir: &Path, reference| CACHE.lock().unwrap().contains_key(&key(dir, reference));
        assert!(!held(dir.path(), "vault://a"));
        assert!(held(dir.path(), "vault://b"));
        assert!(held(other.path(), "vault://a"));
        invalidate(dir.path(), None);
        assert!(!held(dir.path(), "vault://b"));
        assert!(held(other.path(), "vault://b"));
        invalidate(other.path(), None);
    }

    #[test]
    fn instance_references_cover_environment_and_secret_fields() {
        let reference =
            |name: &str| json!({"provider":VAULT_PROVIDER,"reference":format!("vault://{name}")});
        let instance = json!({
            "environment":[{"name":"A","secret":reference("env")},{"name":"B","value":"plain"}],
            "config":{"apiKey":reference("key"),"serverPassword":"literal"},
        });
        let names: Vec<_> = instance_references(&instance)
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        assert_eq!(names, ["vault://env", "vault://key"]);
    }

    #[test]
    fn only_node_one_password_reference_syntax_is_accepted() {
        assert!(OP_REFERENCE.is_match("op://Work Vault/Item/field?attribute=value"));
        for reference in [
            "--help",
            "op://vault/item",
            "op://vault/{{item}}/field",
            "op://vault/item/field\n",
        ] {
            assert!(!OP_REFERENCE.is_match(reference));
        }
    }
}
