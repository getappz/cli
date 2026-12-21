use appz_vault::{
    VaultBody, VaultError, VaultResult, create_vault, get_secret_value, list_secret_names,
    merge_vault_secrets_into, open_vault, open_vault_with_dek, read_vault_body,
    remove_secret_value, set_secret_value, update_vault_body,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use zeroize::Zeroizing;

const APP: &str = "t3code";
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum Request {
    Status,
    Create {
        passphrase: Zeroizing<String>,
    },
    Unlock {
        passphrase: Zeroizing<String>,
    },
    Set {
        name: String,
        value: Zeroizing<String>,
    },
    Remove {
        name: String,
    },
    Read {
        names: Vec<String>,
    },
    MergeFrom {
        source_path: String,
    },
}

pub fn run(path: &Path) -> ExitCode {
    let mut raw = Zeroizing::new(Vec::new());
    let response = io::stdin()
        .lock()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()
        .filter(|len| (*len as u64) <= MAX_REQUEST_BYTES)
        .and_then(|_| serde_json::from_slice::<Request>(&raw).ok())
        .map_or_else(
            || json!({"status": "error", "message": "Invalid vault request."}),
            |request| {
                execute(path, request).unwrap_or_else(|error| {
                    let message = match error {
                        VaultError::WrongPassphrase => {
                            "The passphrase is incorrect or the vault is damaged."
                        }
                        VaultError::Keyring(_) => {
                            "The host OS keyring is unavailable. Unlock it and try again."
                        }
                        VaultError::AlreadyInitialized(_) => "The vault already exists.",
                        VaultError::Other(_) => {
                            "Invalid vault request or unsupported vault format."
                        }
                        _ => "The vault could not be read or updated.",
                    };
                    json!({"status": "error", "message": message})
                })
            },
        );
    let stdout = io::stdout();
    let mut output = stdout.lock();
    match serde_json::to_writer(&mut output, &response)
        .and_then(|()| output.flush().map_err(serde_json::Error::io))
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn execute(path: &Path, request: Request) -> VaultResult<Value> {
    if let Request::MergeFrom { source_path } = &request {
        if source_path.len() > 4096 || source_path.is_empty() {
            return Err(VaultError::Other("invalid merge source path".into()));
        }
        let source = Path::new(source_path);
        let merged = merge_vault_secrets_into(path, source)?;
        return Ok(json!({"status": if merged { "merged" } else { "skipped" }}));
    }

    if let Request::Create { passphrase } = &request {
        if passphrase.chars().count() < 12
            || passphrase.len() > 4096
            || passphrase.trim().is_empty()
        {
            return Err(VaultError::Other("invalid passphrase length".into()));
        }
        create_vault(path, passphrase)?;
    }

    if !path.try_exists()? {
        return Ok(json!({"status": "missing"}));
    }
    let path = &path.canonicalize()?;
    let key = match request {
        Request::Create { ref passphrase } | Request::Unlock { ref passphrase } => {
            let key = open_vault(path, passphrase)?;
            if !appz_vault::session::store_session(APP, path, &key.dek) {
                return Err(VaultError::Keyring("could not cache vault key".into()));
            }
            key
        }
        _ => match open_vault_with_dek(path, APP) {
            Ok(key) => key,
            Err(VaultError::Locked) => return Ok(json!({"status": "locked"})),
            Err(error) => return Err(error),
        },
    };

    match request {
        Request::Set { name, value } => write_secret(path, &key.dek, &name, &value)?,
        Request::Remove { name } => {
            check_name(&name)?;
            update_vault_body(path, |body| remove_secret_value(body, &name))?;
        }
        Request::Read { names } => {
            let body = read_vault_body(path)?;
            let values: Vec<_> = names
                .iter()
                .map(|name| read_secret(&body, &key.dek, name))
                .collect();
            return Ok(
                json!({"values": values.iter().map(|value| value.as_deref().map(String::as_str)).collect::<Vec<_>>()}),
            );
        }
        Request::Status | Request::Create { .. } | Request::Unlock { .. } => {}
    }
    Ok(json!({"status": "ready", "names": list_secret_names(&read_vault_body(path)?)}))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn check_name(name: &str) -> VaultResult<()> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(VaultError::Other("invalid secret name".into()))
    }
}

fn write_secret(path: &Path, key: &[u8; 32], name: &str, value: &str) -> VaultResult<()> {
    check_name(name)?;
    if value.trim().is_empty() || value.len() > 65536 {
        return Err(VaultError::Other("invalid secret length".into()));
    }
    update_vault_body(path, |body| set_secret_value(body, key, name, value))
}

fn read_secret(body: &VaultBody, key: &[u8; 32], name: &str) -> Option<Zeroizing<String>> {
    check_name(name).ok()?;
    get_secret_value(body, key, name).ok().flatten()
}

#[cfg(test)]
mod tests;
