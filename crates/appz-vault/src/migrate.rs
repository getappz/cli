//! Move T3 / Appz Studio state vaults into one global `vault.json` per home.

use std::fs;
use std::path::{Path, PathBuf};

use crate::VaultResult;
use crate::error::VaultError;
use crate::vault::manager::{
    get_secret_value, open_vault, open_vault_with_dek, read_vault_body, set_secret_expiry,
    set_secret_value, update_vault_body, VaultDek,
};

const LEGACY_STATE_DIRS: &[&str] = &["userdata", "dev"];
/// Keyring namespaces that may already hold an unlock for these vault files.
const MERGE_KEYRING_APPS: &[&str] = &["appz", "t3code"];

fn vault_file_override() -> Option<PathBuf> {
    std::env::var_os("T3CODE_VAULT_FILE").map(PathBuf::from)
}

fn archive_legacy_vault(legacy: &Path) {
    let archived = legacy.with_file_name("vault.json.migrated");
    if let Err(error) = fs::rename(legacy, &archived) {
        eprintln!(
            "Vault migrated but could not archive {}: {error}",
            legacy.display()
        );
    }
}

fn migrate_one_legacy_to_global(home: &Path, legacy: &Path) -> VaultResult<()> {
    let global = home.join("vault.json");
    if global.exists() || !legacy.is_file() {
        return Ok(());
    }
    fs::create_dir_all(home).map_err(VaultError::Io)?;
    let tmp = home.join("vault.json.migrate.tmp");
    fs::copy(legacy, &tmp).map_err(VaultError::Io)?;
    fs::rename(&tmp, &global).map_err(VaultError::Io)?;
    archive_legacy_vault(legacy);
    Ok(())
}

fn unlock_vault(path: &Path) -> Option<VaultDek> {
    for app in MERGE_KEYRING_APPS {
        if let Ok(dek) = open_vault_with_dek(path, app) {
            return Some(dek);
        }
    }
    if let Ok(passphrase) = std::env::var(crate::PASSPHRASE_ENV) {
        if !passphrase.is_empty() {
            return open_vault(path, &passphrase).ok();
        }
    }
    None
}

/// Adds secrets present only in `source` into `global`. Existing names in
/// `global` are left unchanged. Needs an unlock (keyring or [`PASSPHRASE_ENV`]).
pub fn merge_vault_secrets_into(global: &Path, source: &Path) -> VaultResult<bool> {
    if !global.is_file() || !source.is_file() {
        return Ok(false);
    }
    let Some(source_dek) = unlock_vault(source) else {
        eprintln!(
            "Skipping merge of {} into {}: source vault is locked",
            source.display(),
            global.display()
        );
        return Ok(false);
    };
    let Some(global_dek) = unlock_vault(global) else {
        eprintln!(
            "Skipping merge of {} into {}: global vault is locked",
            source.display(),
            global.display()
        );
        return Ok(false);
    };

    let source_body = read_vault_body(source)?;
    let mut added = 0usize;
    update_vault_body(global, |global_body| {
        for (name, entry) in source_body.iter() {
            if global_body.contains_key(name) {
                continue;
            }
            let Some(value) = get_secret_value(&source_body, &source_dek.dek, name)? else {
                continue;
            };
            set_secret_value(global_body, &global_dek.dek, name, value.as_str())?;
            if entry.expires_at.is_some() {
                set_secret_expiry(global_body, name, entry.expires_at)?;
            }
            added += 1;
        }
        Ok(())
    })?;
    let _ = added;
    Ok(!source_body.is_empty())
}

/// After `global` exists, merge `dev/vault.json` secrets into it and archive dev.
pub fn merge_legacy_dev_vault_into_global(home: &Path) -> VaultResult<()> {
    if vault_file_override().is_some() {
        return Ok(());
    }
    let global = home.join("vault.json");
    let dev = home.join("dev").join("vault.json");
    if !global.is_file() || !dev.is_file() {
        return Ok(());
    }
    if merge_vault_secrets_into(&global, &dev)? {
        archive_legacy_vault(&dev);
    }
    Ok(())
}

/// Copies `userdata` (then `dev` if needed) into global, then merges dev secrets.
pub fn migrate_legacy_t3_state_vaults_to_global(home: &Path) -> VaultResult<()> {
    if vault_file_override().is_some() {
        return Ok(());
    }
    let userdata = home.join("userdata").join("vault.json");
    let dev = home.join("dev").join("vault.json");

    migrate_one_legacy_to_global(home, &userdata)?;

    let global = home.join("vault.json");
    if !global.is_file() {
        migrate_one_legacy_to_global(home, &dev)?;
        return Ok(());
    }

    if dev.is_file() {
        if merge_vault_secrets_into(&global, &dev)? {
            archive_legacy_vault(&dev);
        }
    }
    Ok(())
}

/// Deprecated name; use [`migrate_legacy_t3_state_vaults_to_global`].
pub fn migrate_legacy_t3_userdata_vault(home: &Path) -> VaultResult<()> {
    migrate_legacy_t3_state_vaults_to_global(home)
}

impl crate::vault::manager::VaultPaths {
    /// Global path after migrating a legacy state `vault.json` when needed.
    pub fn prepare_global_vault_path(&self) -> VaultResult<PathBuf> {
        migrate_legacy_t3_state_vaults_to_global(&self.global_dir)?;
        Ok(self.global_vault_path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::test_support::with_temp_home;
    use crate::vault::manager::{
        create_vault, get_secret_value, open_vault, read_vault_body, set_secret_value,
        update_vault_body,
    };

    fn vault_with_secret(path: &Path, name: &str, value: &str, passphrase: &str) {
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent).unwrap();
        if !path.exists() {
            create_vault(path, passphrase).unwrap();
        }
        let dek = open_vault(path, passphrase).unwrap();
        update_vault_body(path, |body| set_secret_value(body, &dek.dek, name, value)).unwrap();
    }

    fn with_test_passphrase<T>(f: impl FnOnce() -> T) -> T {
        crate::session::with_keyring_disabled(|| {
            // SAFETY: tests run single-threaded under with_keyring_disabled.
            unsafe {
                std::env::set_var(crate::PASSPHRASE_ENV, "test-passphrase12");
            }
            let out = f();
            unsafe {
                std::env::remove_var(crate::PASSPHRASE_ENV);
            }
            out
        })
    }

    #[test]
    fn migrates_userdata_vault_to_global() {
        with_temp_home(|| {
            let home = crate::paths::home_dir();
            let userdata = home.join("userdata");
            fs::create_dir_all(&userdata).unwrap();
            fs::write(userdata.join("vault.json"), b"{\"version\":1}").unwrap();
            migrate_legacy_t3_state_vaults_to_global(&home).unwrap();
            assert!(home.join("vault.json").is_file());
            assert!(!userdata.join("vault.json").exists());
        });
    }

    #[test]
    fn merges_dev_only_keys_when_both_exist() {
        with_temp_home(|| with_test_passphrase(|| {
            let home = crate::paths::home_dir();
            let pw = "test-passphrase12";
            vault_with_secret(
                &home.join("userdata").join("vault.json"),
                "FROM_USER",
                "u",
                pw,
            );
            vault_with_secret(&home.join("dev").join("vault.json"), "FROM_DEV", "d", pw);
            migrate_legacy_t3_state_vaults_to_global(&home).unwrap();
            let global = home.join("vault.json");
            let dek = open_vault(&global, pw).unwrap();
            let body = read_vault_body(&global).unwrap();
            assert_eq!(
                get_secret_value(&body, &dek.dek, "FROM_USER")
                    .unwrap()
                    .unwrap()
                    .as_str(),
                "u"
            );
            assert_eq!(
                get_secret_value(&body, &dek.dek, "FROM_DEV")
                    .unwrap()
                    .unwrap()
                    .as_str(),
                "d"
            );
            assert!(!home.join("dev").join("vault.json").exists());
        }));
    }

    #[test]
    fn userdata_wins_on_name_collision() {
        with_temp_home(|| with_test_passphrase(|| {
            let home = crate::paths::home_dir();
            let pw = "test-passphrase12";
            vault_with_secret(
                &home.join("userdata").join("vault.json"),
                "SHARED",
                "from-user",
                pw,
            );
            vault_with_secret(
                &home.join("dev").join("vault.json"),
                "SHARED",
                "from-dev",
                pw,
            );
            migrate_legacy_t3_state_vaults_to_global(&home).unwrap();
            let global = home.join("vault.json");
            let dek = open_vault(&global, pw).unwrap();
            let body = read_vault_body(&global).unwrap();
            assert_eq!(
                get_secret_value(&body, &dek.dek, "SHARED")
                    .unwrap()
                    .unwrap()
                    .as_str(),
                "from-user"
            );
        }));
    }

    #[test]
    fn migrates_dev_vault_when_userdata_is_absent() {
        with_temp_home(|| {
            let home = crate::paths::home_dir();
            let dev = home.join("dev");
            fs::create_dir_all(&dev).unwrap();
            fs::write(dev.join("vault.json"), b"{\"version\":2}").unwrap();
            migrate_legacy_t3_state_vaults_to_global(&home).unwrap();
            assert!(home.join("vault.json").is_file());
        });
    }

    #[test]
    fn skips_when_global_exists() {
        with_temp_home(|| {
            let home = crate::paths::home_dir();
            fs::write(home.join("vault.json"), b"global").unwrap();
            let userdata = home.join("userdata");
            fs::create_dir_all(&userdata).unwrap();
            fs::write(userdata.join("vault.json"), b"legacy").unwrap();
            migrate_legacy_t3_state_vaults_to_global(&home).unwrap();
            assert_eq!(
                fs::read_to_string(userdata.join("vault.json")).unwrap(),
                "legacy"
            );
        });
    }
}