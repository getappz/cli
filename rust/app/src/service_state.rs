use crate::service_version::{compare, is_exact};
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};

pub(crate) const LAUNCHER_ENV: &str = "T3CODE_NATIVE_SERVICE_LAUNCHER";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub version: String,
    pub update_identity: Option<(String, String)>,
    pub pending: Option<PendingUpdate>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingUpdate {
    pub id: String,
    pub database: PathBuf,
    pub from_version: String,
    pub target_version: String,
}

impl PendingUpdate {
    pub(crate) fn backup_dir(&self, base: &Path) -> PathBuf {
        base.join("runtime/db-backup").join(&self.id)
    }

    pub(crate) fn restore_pending(&self, base: &Path) -> Result<bool, String> {
        let marker = self.backup_dir(base).join(".restore-pending");
        marker
            .try_exists()
            .map_err(|error| format!("{}: {error}", marker.display()))
    }

    pub(crate) fn check_restore_marker(&self, base: &Path) -> Result<(), String> {
        if self.restore_pending(base)? {
            return Err(format!(
                "The staged database restore for update {} must finish before the service can start.",
                self.id,
            ));
        }
        Ok(())
    }
}

fn parse(text: &str) -> Result<Selection, String> {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|state| decode(&state))
        .ok_or_else(|| "Service state is invalid or unsupported.".into())
}

pub(crate) fn read_selection(base: &Path) -> Result<Option<Selection>, String> {
    crate::service_cli::read(&base.join("runtime/service-state.json"))?
        .as_deref()
        .map(parse)
        .transpose()
}

pub(crate) fn read_update_outcome(base: &Path, version: &str) -> Option<Value> {
    let text = crate::service_cli::read(&base.join("runtime/service-state.json")).ok()??;
    let state: Value = serde_json::from_str(&text).ok()?;
    let selection = decode(&state)?;
    if selection.version != version || selection.pending.is_some() {
        return None;
    }
    let (id, status) = selection.update_identity?;
    let update = &state["update"];
    let mut outcome = json!({
        "id": id,
        "fromVersion": update["fromVersion"],
        "targetVersion": update["targetVersion"],
        "status": status,
    });
    if let Some(reason) = update.get("reason") {
        outcome["reason"] = reason.clone();
    }
    Some(outcome)
}

pub(crate) fn guard_database(base: &Path) -> Result<(), String> {
    let Some(text) = crate::service_cli::read(&base.join("runtime/service-state.json"))? else {
        return Ok(());
    };
    let Ok(state) = serde_json::from_str::<Value>(&text) else {
        return Ok(());
    };
    if state.pointer("/update/status").and_then(Value::as_str) != Some("pending") {
        return Ok(());
    }
    if let Some(pending) = decode(&state).and_then(|state| state.pending) {
        pending.check_restore_marker(base)?;
    }
    Err("A service update is pending.".into())
}

fn decode(state: &Value) -> Option<Selection> {
    let state = state.as_object()?;
    let version = state
        .get("activeVersion")?
        .as_str()
        .filter(|version| is_exact(version))?;
    let mut selection = Selection {
        version: version.to_owned(),
        update_identity: None,
        pending: None,
    };
    match state.get("protocol")?.as_f64()? {
        2.0 if state.len() == 2 => return Some(selection),
        3.0 | 4.0 => {}
        _ => return None,
    }
    if let Some(update) = state.get("update") {
        let id = update["id"].as_str().filter(|id| !id.trim().is_empty())?;
        let from = update["fromVersion"]
            .as_str()
            .filter(|version| is_exact(version))?;
        let to = update["targetVersion"]
            .as_str()
            .filter(|version| is_exact(version))?;
        if !compare(to, from).is_gt() {
            return None;
        }
        let status = update["status"].as_str()?;
        match status {
            "pending" if from == version => {
                // Pending IDs become directory names under runtime/db-backup.
                if id.contains(['/', '\\', ':', '\0'])
                    || !matches!(
                        Path::new(id).components().next(),
                        Some(Component::Normal(_))
                    )
                {
                    return None;
                }
                let database = update["dbPath"]
                    .as_str()
                    .filter(|path| !path.trim().is_empty())?;
                selection.pending = Some(PendingUpdate {
                    id: id.to_owned(),
                    database: database.into(),
                    from_version: from.to_owned(),
                    target_version: to.to_owned(),
                });
            }
            "committed" if to == version && valid_reason(update) => {}
            "rolled-back" | "failed" if from == version && valid_reason(update) => {}
            _ => return None,
        }
        selection.update_identity = Some((id.to_owned(), status.to_owned()));
    }
    Some(selection)
}

fn valid_reason(update: &Value) -> bool {
    update.get("reason").is_none_or(|reason| {
        reason
            .as_str()
            .is_some_and(|reason| !reason.trim().is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reports_only_terminal_updates_for_the_running_version() {
        let base = tempfile::tempdir().unwrap();
        let runtime = base.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        for status in ["pending", "rolled-back", "failed"] {
            let update = json!({
                "id": "fixture", "fromVersion": "1.0.0", "targetVersion": "2.0.0",
                "status": status, "reason": "candidate-exited",
            });
            let mut state = json!({"protocol": 4, "activeVersion": "1.0.0", "update": update});
            state["update"]["dbPath"] = "private.sqlite".into();
            std::fs::write(runtime.join("service-state.json"), state.to_string()).unwrap();
            let expected = (status != "pending").then_some(update);
            assert_eq!(read_update_outcome(base.path(), "1.0.0"), expected);
            assert_eq!(read_update_outcome(base.path(), "2.0.0"), None);
        }
    }

    #[test]
    fn reads_pending_database_from_supported_protocols() {
        for protocol in [3, 4] {
            let selection = decode(&json!({
                "protocol": protocol,
                "activeVersion": "0.1.13-preview.20261205.3",
                "update": {
                    "status": "pending", "id": "test-update", "dbPath": "database.sqlite",
                    "fromVersion": "0.1.13-preview.20261205.3", "targetVersion": "0.1.13",
                },
            }))
            .unwrap();
            assert_eq!(selection.version, "0.1.13-preview.20261205.3");
            assert_eq!(
                selection.pending,
                Some(PendingUpdate {
                    id: "test-update".into(),
                    database: "database.sqlite".into(),
                    from_version: "0.1.13-preview.20261205.3".into(),
                    target_version: "0.1.13".into(),
                }),
            );
        }
        assert!(decode(&json!({"protocol": 2, "activeVersion": "0.1.13"})).is_some());
        assert!(
            decode(&json!({"protocol": 2, "activeVersion": "0.1.13", "extra": true})).is_none()
        );
        assert!(decode(&json!({"protocol": 5, "activeVersion": "0.1.13"})).is_none());
    }

    #[test]
    fn rejects_invalid_pending_and_inconsistent_terminal_records() {
        let state = |status, active, target, id, db| {
            json!({
                "protocol": 4, "activeVersion": active,
                "update": {"status": status, "id": id, "dbPath": db,
                           "fromVersion": "0.1.13", "targetVersion": target},
            })
        };
        assert!(decode(&state("pending", "0.1.14", "0.1.14", "update", "db")).is_none());
        assert!(decode(&state("pending", "0.1.13", "0.1.13+build", "update", "db")).is_none());
        assert!(decode(&state("pending", "0.1.13", "0.1.14", "../update", "db")).is_none());
        assert!(decode(&state("pending", "0.1.13", "0.1.14", "update", "  ")).is_none());
        assert!(decode(&state("committed", "0.1.13", "0.1.14", "update", "db")).is_none());
        for status in ["rolled-back", "failed"] {
            assert!(decode(&state(status, "0.1.14", "0.1.14", "update", "db")).is_none());
            assert!(decode(&state(status, "0.1.13", "0.1.14", "update", "db")).is_some());
        }
        assert!(decode(&state("committed", "0.1.14", "0.1.14", "update", "db")).is_some());
    }
}
