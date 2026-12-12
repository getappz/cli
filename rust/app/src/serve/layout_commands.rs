use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, time::Duration};

const COMMAND_MAX_LENGTH: usize = 4096;

fn task_folder_error(operation: &str, detail: impl Into<String>) -> Value {
    json!({"_tag":"TaskFolderError","operation":operation,"detail":detail.into()})
}

fn approvals_unreadable() -> Value {
    task_folder_error(
        "approve",
        "Could not read the worktree layout command approvals.",
    )
}

fn command_hash(command: &str) -> String {
    format!("{:x}", Sha256::digest(command.as_bytes()))
}

fn command(layout: &Value, key: &str) -> Result<Option<String>, ()> {
    match layout.get(key) {
        None => Ok(None),
        Some(Value::String(text))
            if text.encode_utf16().count() <= COMMAND_MAX_LENGTH && !text.trim().is_empty() =>
        {
            Ok(Some(text.trim().to_owned()))
        }
        Some(_) => Err(()),
    }
}

/// The project's `worktreeLayout` commands as its `t3.json` holds them now. A layout that does
/// not decode, as a whole, declares none, as in Node.
pub(crate) fn declared(root: &Path) -> Vec<(&'static str, String)> {
    let Some(file) = fs::read_to_string(root.join("t3.json"))
        .ok()
        .and_then(|source| crate::theme_cli::parse_settings(&source))
    else {
        return Vec::new();
    };
    let Some(layout) = file
        .get("worktreeLayout")
        .filter(|layout| layout.is_object())
    else {
        return Vec::new();
    };
    match (command(layout, "create"), command(layout, "remove")) {
        (Ok(Some(create)), Ok(remove)) => std::iter::once(("create", create))
            .chain(remove.map(|remove| ("remove", remove)))
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn approved(
    db: &Connection,
    project: &str,
    kind: &str,
    command: &str,
) -> rusqlite::Result<bool> {
    let stored: Option<String> = db
        .query_row(
            "SELECT command_hash FROM layout_command_approvals WHERE project_id=?1 AND kind=?2",
            params![project, kind],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored.is_some_and(|stored| stored == command_hash(command)))
}

/// Who asked for a worktree, as far as the project's own commands are concerned.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Asked {
    Permitted,
    RequestNotPermitted,
    AgentBelowFullAccess,
}

fn refusal(db: &Connection, project: &str, text: &str, asked: Asked, policy: &Value) -> String {
    let organization = policy["organization"].as_str().unwrap_or_default();
    match asked {
        Asked::RequestNotPermitted => return "which this request is not permitted to run.".into(),
        Asked::AgentBelowFullAccess => {
            let limit = policy["limits"]["maxRuntimeMode"]
                .as_str()
                .and_then(|mode| {
                    let labels = ["Supervised", "Auto-accept edits", "Auto", "Full access"];
                    let rank = crate::provider_jobs::rank(mode).ok()?;
                    (mode != "full-access")
                        .then(|| format!("{organization} limits threads to {}.", labels[rank]))
                });
            return format!(
                "which an agent can only have run from a thread in Full access. {}",
                match limit {
                    Some(limit) => format!("{limit} Start the worktree thread yourself."),
                    None => "Switch the calling thread to Full access, or start the worktree thread yourself.".into(),
                }
            );
        }
        Asked::Permitted => {}
    }
    if policy["limits"]["worktreeLayoutCommands"] == false {
        return format!(
            "and {organization}'s policy does not allow project worktree layout commands."
        );
    }
    if !approved(db, project, "create", text).unwrap_or(false) {
        return "which nobody has approved as it is written now. Review and approve it in the web or desktop app, under Worktree layout in the project's settings or when starting a worktree thread there.".into();
    }
    "which this server cannot run yet, even though it is approved. Start the thread in the project folder instead.".into()
}

/// Ok when the project declares no `create` command. Otherwise the launch is refused, with
/// Node's reasons for a command that may not run; a cleared one is refused as not yet run here.
pub(crate) fn guard_create(
    db: &Connection,
    project: &str,
    root: &Path,
    asked: Asked,
) -> Result<(), String> {
    let Some((_, text)) = declared(root)
        .into_iter()
        .find(|(kind, _)| *kind == "create")
    else {
        return Ok(());
    };
    let policy = match crate::policy_cli::installed_policy() {
        Ok(policy) => policy.map_or(Value::Null, |(_, document)| document),
        Err(_) => {
            json!({"organization":"The administrator","limits":{"worktreeLayoutCommands":false}})
        }
    };
    Err(format!(
        "This project lays out its worktrees with its own command (worktreeLayout in t3.json), {}",
        refusal(db, project, &text, asked, &policy)
    ))
}

pub(crate) fn list(db: &Connection, project: &str) -> Result<Value, Value> {
    let root: Option<String> = db
        .query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",
            [project],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| task_folder_error("read", "Could not read the project."))?;
    let root =
        root.ok_or_else(|| task_folder_error("read", format!("Project {project} was not found.")))?;
    let commands = declared(&std::path::absolute(&root).unwrap_or_else(|_| root.into()))
        .into_iter()
        .map(|(kind, command)| {
            let approved =
                approved(db, project, kind, &command).map_err(|_| approvals_unreadable())?;
            Ok(json!({"kind":kind,"command":command,"approved":approved}))
        })
        .collect::<Result<Vec<_>, Value>>()?;
    Ok(json!({"commands":commands}))
}

fn project_id(payload: &Value) -> Option<&str> {
    payload["projectId"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
}

pub(crate) fn read(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = project_id(payload).ok_or(Value::Null)?;
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| task_folder_error("read", "Could not read the project."))?;
    list(&db, project)
}

/// `command` is the text the person was shown; null withdraws the approval.
pub(crate) fn approve(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = project_id(payload).ok_or(Value::Null)?;
    let approvals = payload["approvals"]
        .as_array()
        .ok_or(Value::Null)?
        .iter()
        .map(|approval| {
            let kind = approval["kind"]
                .as_str()
                .filter(|kind| matches!(*kind, "create" | "remove"));
            let command = match &approval["command"] {
                Value::Null => Some(None),
                Value::String(text) if text.encode_utf16().count() <= COMMAND_MAX_LENGTH => {
                    Some(Some(text.as_str()))
                }
                _ => None,
            };
            kind.zip(command).ok_or(Value::Null)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut db = Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .map_err(|_| approvals_unreadable())?;
    db.busy_timeout(Duration::from_secs(10))
        .map_err(|_| approvals_unreadable())?;
    let write = || -> rusqlite::Result<()> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (kind, command) in approvals {
            match command {
                None => tx.execute(
                    "DELETE FROM layout_command_approvals WHERE project_id=?1 AND kind=?2",
                    params![project, kind],
                )?,
                Some(command) => tx.execute(
                    "INSERT INTO layout_command_approvals(project_id,kind,command_hash,approved_at)
                     VALUES (?1,?2,?3,?4)
                     ON CONFLICT(project_id,kind) DO UPDATE SET
                       command_hash=excluded.command_hash, approved_at=excluded.approved_at",
                    params![
                        project,
                        kind,
                        command_hash(command),
                        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                    ],
                )?,
            };
        }
        tx.commit()
    };
    write().map_err(|_| approvals_unreadable())?;
    list(&db, project)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHOWN: &str = "git worktree add \"$T3_WORKTREE_ROOT\"";

    fn state(layout: &str) -> (tempfile::TempDir, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("t3.json"), layout).unwrap();
        let db = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE projection_projects(project_id TEXT PRIMARY KEY, workspace_root TEXT NOT NULL, deleted_at TEXT);
             CREATE TABLE layout_command_approvals(project_id TEXT NOT NULL, kind TEXT NOT NULL, command_hash TEXT NOT NULL,
               approved_at TEXT NOT NULL, PRIMARY KEY(project_id, kind));",
        )
        .unwrap();
        db.execute(
            "INSERT INTO projection_projects(project_id,workspace_root) VALUES('p1',?1)",
            [root.path().to_str().unwrap()],
        )
        .unwrap();
        (dir, root)
    }

    fn layout(create: &str) -> String {
        json!({"worktreeLayout":{"create":create,"remove":"  rm -rf x  "}}).to_string()
    }

    #[test]
    fn lists_declared_commands_unapproved_and_trimmed() {
        let (dir, _root) = state(&layout(SHOWN));
        assert_eq!(
            read(dir.path(), &json!({"projectId":"p1"})).unwrap(),
            json!({"commands":[
                {"kind":"create","command":SHOWN,"approved":false},
                {"kind":"remove","command":"rm -rf x","approved":false},
            ]})
        );
    }

    #[test]
    fn approval_holds_for_the_exact_text_only() {
        let (dir, root) = state(&layout(SHOWN));
        let approved = approve(
            dir.path(),
            &json!({"projectId":"p1","approvals":[{"kind":"create","command":SHOWN}]}),
        )
        .unwrap();
        assert_eq!(approved["commands"][0]["approved"], true);
        assert_eq!(approved["commands"][1]["approved"], false);
        fs::write(
            root.path().join("t3.json"),
            layout(&format!("{SHOWN} --force")),
        )
        .unwrap();
        let changed = read(dir.path(), &json!({"projectId":"p1"})).unwrap();
        assert_eq!(changed["commands"][0]["approved"], false);
    }

    #[test]
    fn launches_with_a_create_command_are_refused_with_the_reason() {
        let (dir, root) = state(&layout(SHOWN));
        let db = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        let refusal = |asked| guard_create(&db, "p1", root.path(), asked).unwrap_err();
        assert!(refusal(Asked::Permitted).ends_with("which nobody has approved as it is written now. Review and approve it in the web or desktop app, under Worktree layout in the project's settings or when starting a worktree thread there."));
        assert!(
            refusal(Asked::RequestNotPermitted)
                .ends_with("which this request is not permitted to run.")
        );
        approve(
            dir.path(),
            &json!({"projectId":"p1","approvals":[{"kind":"create","command":SHOWN}]}),
        )
        .unwrap();
        assert!(refusal(Asked::Permitted).contains("which this server cannot run yet"));
        fs::write(root.path().join("t3.json"), "{}").unwrap();
        assert!(guard_create(&db, "p1", root.path(), Asked::AgentBelowFullAccess).is_ok());
    }

    #[test]
    fn approving_what_was_not_shown_approves_nothing_and_null_withdraws() {
        let (dir, _root) = state(&layout(SHOWN));
        let unseen = approve(
            dir.path(),
            &json!({"projectId":"p1","approvals":[{"kind":"create","command":"something else"}]}),
        )
        .unwrap();
        assert_eq!(unseen["commands"][0]["approved"], false);
        approve(
            dir.path(),
            &json!({"projectId":"p1","approvals":[{"kind":"create","command":SHOWN}]}),
        )
        .unwrap();
        let withdrawn = approve(
            dir.path(),
            &json!({"projectId":"p1","approvals":[{"kind":"create","command":null}]}),
        )
        .unwrap();
        assert_eq!(withdrawn["commands"][0]["approved"], false);
    }

    #[test]
    fn a_layout_that_does_not_decode_declares_nothing() {
        for source in [
            "{}",
            "not json",
            r#"{"worktreeLayout":{"remove":"x"}}"#,
            r#"{"worktreeLayout":{"create":"  "}}"#,
            r#"{"worktreeLayout":{"create":"a","remove":3}}"#,
            r#"{"worktreeLayout":null}"#,
        ] {
            let (dir, _root) = state(source);
            assert_eq!(
                read(dir.path(), &json!({"projectId":"p1"})).unwrap(),
                json!({"commands":[]}),
                "{source}"
            );
        }
    }

    #[test]
    fn unknown_projects_fail_and_malformed_payloads_are_unavailable() {
        let (dir, _root) = state("{}");
        assert_eq!(
            read(dir.path(), &json!({"projectId":"missing"})).unwrap_err(),
            task_folder_error("read", "Project missing was not found.")
        );
        for payload in [
            json!({"projectId":"p1","approvals":[{"kind":"other","command":null}]}),
            json!({"projectId":"p1","approvals":[{"kind":"create","command":"x".repeat(4097)}]}),
            json!({"projectId":" ","approvals":[]}),
            json!({"projectId":"p1"}),
        ] {
            assert_eq!(
                approve(dir.path(), &payload).unwrap_err(),
                Value::Null,
                "{payload}"
            );
        }
    }
}
