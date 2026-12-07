use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct CredentialCleanup(PathBuf);

impl Drop for CredentialCleanup {
    fn drop(&mut self) {
        if let Ok(path) = self.0.canonicalize() {
            appz_vault::session::clear_session("t3code", &path);
        }
    }
}

fn vault(path: &Path, input: Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_t3-vault"))
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    serde_json::to_writer(child.stdin.as_mut().unwrap(), &input).unwrap();
    child.stdin.take().unwrap().flush().unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
#[ignore = "requires an unlocked host OS keyring"]
fn reopens_vault_in_a_fresh_process() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vault.json");
    let _cleanup = CredentialCleanup(path.clone());
    assert_eq!(
        vault(&path, json!({"action":"status"}))["status"],
        "missing"
    );
    let created = vault(
        &path,
        json!({"action":"create","passphrase":"test-only recovery passphrase"}),
    );
    assert_eq!(created["status"], "ready", "create result: {created}");
    let stored = vault(
        &path,
        json!({"action":"set","name":"token","value":" sample token\n"}),
    );
    assert_eq!(stored, json!({"status":"ready","names":["token"]}));
    assert_eq!(
        vault(&path, json!({"action":"read","names":["absent","token"]})),
        json!({"values":[null," sample token\n"]})
    );
    appz_vault::session::clear_session("t3code", &path.canonicalize().unwrap());
    assert_eq!(vault(&path, json!({"action":"status"}))["status"], "locked");
    assert_eq!(
        vault(
            &path,
            json!({"action":"unlock","passphrase":"test-only recovery passphrase"})
        ),
        json!({"status":"ready","names":["token"]})
    );
    assert_eq!(
        vault(&path, json!({"action":"remove","name":"token"})),
        json!({"status":"ready","names":[]})
    );
}
