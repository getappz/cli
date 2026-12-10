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

pub(super) fn read(dir: &Path, secret: &Value) -> Option<String> {
    let provider = secret["provider"].as_str()?;
    let reference = secret["reference"]
        .as_str()
        .filter(|value| value.len() <= 1024)?;
    let saved = fs::read(dir.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or_default();
    let configured = &saved["secretProviders"][provider];
    let plan = if configured["kind"] == "one_password" && OP_REFERENCE.is_match(reference) {
        let account = account(&configured["config"])?;
        let executable = crate::provider_run::binary(Path::new("op")).ok()?;
        Plan::OnePassword(executable, account.to_owned(), reference.to_owned())
    } else if provider == "T3CodeBuiltInVault"
        && (configured.is_null() || configured["kind"] == "t3_vault")
    {
        let name = reference.strip_prefix("vault://").filter(|name| {
            !name.is_empty()
                && name.len() <= 128
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        })?;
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
    CACHE
        .lock()
        .ok()?
        .entry(key)
        .or_insert_with(|| {
            // The catalog and turn worker can call this from different runtime contexts.
            std::thread::spawn(move || plan.read())
                .join()
                .ok()
                .flatten()
                .filter(|value| !value.trim().is_empty() && !value.contains('\0'))
        })
        .clone()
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
