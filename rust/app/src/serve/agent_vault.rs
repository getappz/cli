//! Local agent vault: launch sessions, access bundles, orchestrator env denylist, audit log.
//! No forward proxy — resolution stays at provider spawn.

use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// T3 home (`~/.appz` or `T3CODE_HOME`), parent of `userdata` / `dev` state dirs.
pub(crate) fn vault_home(state_dir: &Path) -> PathBuf {
    state_dir
        .parent()
        .filter(|parent| *parent != state_dir)
        .unwrap_or(state_dir)
        .to_path_buf()
}

/// Moves `{state_dir}/vault.json` to `{vault_home}/vault.json` once, when the global file is missing.
pub(crate) fn migrate_legacy_vault_on_startup(state_dir: &Path) -> Result<(), String> {
    if std::env::var_os("T3CODE_VAULT_FILE").is_some() {
        return Ok(());
    }
    let home = vault_home(state_dir);
    let global = home.join("vault.json");
    let legacy = state_dir.join("vault.json");
    if global.exists() || !legacy.is_file() {
        return Ok(());
    }
    fs::create_dir_all(&home).map_err(|e| e.to_string())?;
    let tmp = home.join("vault.json.migrate.tmp");
    fs::copy(&legacy, &tmp).map_err(|e| format!("copy {} to {}: {e}", legacy.display(), tmp.display()))?;
    fs::rename(&tmp, &global).map_err(|e| format!("install {}: {e}", global.display()))?;
    let archived = legacy.with_extension("json.migrated");
    match fs::rename(&legacy, &archived) {
        Ok(()) => {}
        Err(error) => {
            eprintln!(
                "Vault migrated to {} but could not archive {}: {error}",
                global.display(),
                legacy.display()
            );
        }
    }
    Ok(())
}

/// `userdata` and `dev` state vaults, then the active `state_dir` if it differs.
pub(crate) fn migrate_all_legacy_vaults_on_startup(state_dir: &Path) -> Result<(), String> {
    let home = vault_home(state_dir);
    appz_vault::migrate_legacy_t3_state_vaults_to_global(&home).map_err(|e| e.to_string())?;
    migrate_legacy_vault_on_startup(state_dir)
}

/// One vault file per T3 home so unlock in the OS keyring is not per environment folder.
pub(crate) fn vault_file_path(state_dir: &Path) -> PathBuf {
    if let Some(path) = std::env::var_os("T3CODE_VAULT_FILE") {
        return PathBuf::from(path);
    }
    let home = vault_home(state_dir);
    let global = home.join("vault.json");
    let legacy = state_dir.join("vault.json");
    if global.exists() || !legacy.exists() {
        global
    } else {
        legacy
    }
}

fn sessions_dir(state_dir: &Path) -> PathBuf {
    vault_home(state_dir).join("agent-vault").join("sessions")
}

fn now_rfc3339() -> String {
  let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339())
        .unwrap_or_else(|| ms.to_string())
}

/// Secrets the provider instance may resolve during this launch (its access bundle).
pub(crate) fn bundle_from_instance(instance: &Value) -> HashSet<(String, String)> {
    super::provider_secret_reference::launch_bundle(instance)
        .into_iter()
        .collect()
}

/// Env vars that must never reach a provider child (orchestrator / vault unlock).
pub(crate) fn is_orchestrator_env(key: &str) -> bool {
    const DENIED: &[&str] = &[
        "APPZ_VAULT_PASSPHRASE",
        "AGENTFLARE_VAULT_PASSPHRASE",
        "APPZ_VAULT_KEYRING",
        "T3CODE_VAULT_FILE",
        "T3CODE_VAULT_PATH",
    ];
    DENIED.iter().any(|name| key.eq_ignore_ascii_case(name))
}

pub(crate) fn strip_orchestrator_env(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if is_orchestrator_env(&key.to_string_lossy()) {
            command.env_remove(key);
        }
    }
}

#[derive(Clone)]
struct ResolutionContext {
    bundle: HashSet<(String, String)>,
    session_run_id: Option<String>,
    sessions_dir: PathBuf,
}

thread_local! {
    static RESOLUTION: RefCell<Option<ResolutionContext>> = const { RefCell::new(None) };
}

pub(crate) struct ResolutionGuard;

impl Drop for ResolutionGuard {
    fn drop(&mut self) {
        RESOLUTION.with(|cell| *cell.borrow_mut() = None);
    }
}

pub(crate) struct LaunchSessionGuard {
    sessions_dir: PathBuf,
    run_id: String,
}

impl LaunchSessionGuard {
    pub(crate) fn begin(
        state_dir: &Path,
        thread_id: &str,
        run_id: &str,
        provider_instance_id: &str,
        bundle: &HashSet<(String, String)>,
    ) -> Result<(Self, ResolutionGuard), String> {
        let sessions_dir = sessions_dir(state_dir);
        fs::create_dir_all(&sessions_dir).map_err(|e| e.to_string())?;
        let vault_path = vault_file_path(state_dir);
        let meta = json!({
            "status": "active",
            "threadId": thread_id,
            "runId": run_id,
            "providerInstanceId": provider_instance_id,
            "vaultPath": vault_path.to_string_lossy(),
            "bundle": bundle.iter().map(|(p, r)| json!({"provider": p, "reference": r})).collect::<Vec<_>>(),
            "startedAt": now_rfc3339(),
        });
        let meta_path = sessions_dir.join(format!("{run_id}.json"));
        fs::write(
            &meta_path,
            serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        audit_line(&sessions_dir, run_id, json!({"event": "session.begin", "threadId": thread_id, "providerInstanceId": provider_instance_id}))?;
        RESOLUTION.with(|cell| {
            *cell.borrow_mut() = Some(ResolutionContext {
                bundle: bundle.clone(),
                session_run_id: Some(run_id.to_owned()),
                sessions_dir: sessions_dir.clone(),
            });
        });
        Ok((
            LaunchSessionGuard {
                sessions_dir,
                run_id: run_id.to_owned(),
            },
            ResolutionGuard,
        ))
    }
}

impl Drop for LaunchSessionGuard {
    fn drop(&mut self) {
        let _ = audit_line(
            &self.sessions_dir,
            &self.run_id,
            json!({"event": "session.end"}),
        );
        let meta_path = self.sessions_dir.join(format!("{}.json", self.run_id));
        if let Ok(bytes) = fs::read_to_string(&meta_path)
            && let Ok(mut meta) = serde_json::from_str::<Value>(&bytes)
        {
            meta["status"] = json!("ended");
            meta["endedAt"] = json!(now_rfc3339());
            let _ = fs::write(&meta_path, serde_json::to_string_pretty(&meta).unwrap_or(bytes));
        }
    }
}

pub(crate) fn assert_bundle_allows(provider: &str, reference: &str) -> Result<(), String> {
    let Some(ctx) = RESOLUTION.with(|cell| cell.borrow().clone()) else {
        return Ok(());
    };
    if ctx.bundle.contains(&(provider.to_owned(), reference.to_owned())) {
        Ok(())
    } else {
        Err(format!(
            "secret \"{reference}\" is outside this launch access bundle"
        ))
    }
}

pub(crate) fn audit_secret_resolved(provider: &str, reference: &str, env_name: Option<&str>) {
    let Some(ctx) = RESOLUTION.with(|cell| cell.borrow().clone()) else {
        return;
    };
    let Some(run_id) = &ctx.session_run_id else {
        return;
    };
    let mut line = json!({
        "event": "secret.resolved",
        "provider": provider,
        "reference": reference,
    });
    if let Some(name) = env_name.filter(|n| !n.is_empty()) {
        line["envName"] = json!(name);
    }
    let _ = audit_line(&ctx.sessions_dir, run_id, line);
}

fn audit_line(sessions_dir: &Path, run_id: &str, value: Value) -> Result<(), String> {
    let mut line = value;
    line["at"] = json!(now_rfc3339());
    let path = sessions_dir.join(format!("{run_id}.jsonl"));
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut file, &line).map_err(|e| e.to_string())?;
    file.write_all(b"\n").map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_file_prefers_global_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let userdata = dir.path().join("userdata");
        fs::create_dir_all(&userdata).unwrap();
        let global = dir.path().join("vault.json");
        fs::write(&global, b"{}").unwrap();
        fs::write(userdata.join("vault.json"), b"legacy").unwrap();
        assert_eq!(vault_file_path(&userdata), global);
    }

    #[test]
    fn vault_file_falls_back_to_legacy_state_vault() {
        let dir = tempfile::tempdir().unwrap();
        let userdata = dir.path().join("userdata");
        fs::create_dir_all(&userdata).unwrap();
        let legacy = userdata.join("vault.json");
        fs::write(&legacy, b"legacy").unwrap();
        assert_eq!(vault_file_path(&userdata), legacy);
    }

    #[test]
    fn migrate_legacy_vault_copies_to_global_and_archives_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let userdata = dir.path().join("userdata");
        fs::create_dir_all(&userdata).unwrap();
        let legacy = userdata.join("vault.json");
        fs::write(&legacy, b"{\"version\":1}").unwrap();
        migrate_legacy_vault_on_startup(&userdata).unwrap();
        let global = dir.path().join("vault.json");
        assert!(global.is_file());
        assert_eq!(fs::read_to_string(&global).unwrap(), "{\"version\":1}");
        assert!(!legacy.exists());
        assert!(userdata.join("vault.json.migrated").is_file());
        migrate_legacy_vault_on_startup(&userdata).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn migrate_all_prefers_userdata_then_dev() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        for sub in ["userdata", "dev"] {
            let state = home.join(sub);
            fs::create_dir_all(&state).unwrap();
            fs::write(state.join("vault.json"), format!("from-{sub}")).unwrap();
        }
        migrate_all_legacy_vaults_on_startup(&home.join("userdata")).unwrap();
        assert_eq!(
            fs::read_to_string(home.join("vault.json")).unwrap(),
            "from-userdata"
        );
        assert!(home.join("dev").join("vault.json").is_file());
    }

    #[test]
    fn migrate_all_migrates_dev_when_userdata_has_no_vault() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::create_dir_all(home.join("userdata")).unwrap();
        let dev = home.join("dev");
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("vault.json"), b"from-dev").unwrap();
        migrate_all_legacy_vaults_on_startup(&dev).unwrap();
        assert_eq!(
            fs::read_to_string(home.join("vault.json")).unwrap(),
            "from-dev"
        );
    }

    #[test]
    fn migrate_skips_when_global_already_exists() {
        let dir = tempfile::tempdir().unwrap();
        let userdata = dir.path().join("userdata");
        fs::create_dir_all(&userdata).unwrap();
        fs::write(dir.path().join("vault.json"), b"global").unwrap();
        fs::write(userdata.join("vault.json"), b"legacy").unwrap();
        migrate_legacy_vault_on_startup(&userdata).unwrap();
        assert_eq!(fs::read_to_string(userdata.join("vault.json")).unwrap(), "legacy");
    }

    #[test]
    fn orchestrator_env_matches_vault_keys() {
        assert!(is_orchestrator_env("APPZ_VAULT_PASSPHRASE"));
        assert!(is_orchestrator_env("appz_vault_keyring"));
        assert!(!is_orchestrator_env("ANTHROPIC_API_KEY"));
    }
}