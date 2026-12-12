//! Node's `issue/IssueTrackerConnections.ts`. This server has no standalone tracker adapter, so
//! nothing can be connected or bound; bindings saved by another server are listed and removable.
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Map, Value, json};
use std::path::Path;

pub(crate) fn writes(tag: &str) -> bool {
    matches!(tag, "issueTrackers.connect" | "issueTrackers.bindProject")
}

fn error(tracker: &Value, reason: &str, detail: &str) -> Value {
    json!({"_tag":"IssueTrackerConnectionError",
        "tracker":tracker.as_str().unwrap_or("none"),"reason":reason,"detail":detail})
}

fn open(dir: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(dir.join("statev2.sqlite"), flags)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(db)
}

fn list(dir: &Path) -> rusqlite::Result<Value> {
    let db = open(dir, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = db.prepare(
        "SELECT project_id,tracker,account_id,scope,additional_scopes FROM issue_tracker_bindings",
    )?;
    let mut bindings = Map::new();
    let mut accounts = Map::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let mut binding = json!({"tracker":row.get::<_, String>(1)?,
            "scope":row.get::<_, String>(3)?});
        let additional: Value =
            serde_json::from_str(&row.get::<_, String>(4)?).unwrap_or_default();
        if additional.as_array().is_some_and(|all| !all.is_empty()) {
            binding["additionalScopes"] = additional;
        }
        let project: String = row.get(0)?;
        match row.get::<_, Option<String>>(2)? {
            Some(account) => {
                binding["accountId"] = account.into();
                accounts.insert(project, binding);
            }
            None => {
                bindings.insert(project, binding);
            }
        }
    }
    Ok(json!({"trackers":[],"accounts":[],"bindings":bindings,"accountBindings":accounts}))
}

/// An unbind that does not name the binding's account leaves it alone.
fn unbind(dir: &Path, project: &str, account: Option<&str>) -> rusqlite::Result<()> {
    let db = open(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let bound: Option<Option<String>> = db
        .query_row(
            "SELECT account_id FROM issue_tracker_bindings WHERE project_id=?1",
            [project],
            |row| row.get(0),
        )
        .optional()?;
    if bound.is_some_and(|bound| bound.as_deref() == account) {
        db.execute(
            "DELETE FROM issue_tracker_bindings WHERE project_id=?1",
            [project],
        )?;
    }
    Ok(())
}

pub(crate) fn handle(dir: &Path, tag: &str, payload: &Value) -> Result<Value, Value> {
    let none = Value::Null;
    let unknown = |tracker: &Value| {
        error(
            tracker,
            "unknown-tracker",
            "This server has no such issue tracker.",
        )
    };
    match tag {
        "issueTrackers.list" => list(dir)
            .map_err(|_| error(&none, "failed", "The project bindings could not be read.")),
        "issueTrackers.connect" => Err(unknown(&payload["tracker"])),
        _ if !payload["binding"].is_null() => Err(unknown(&payload["binding"]["tracker"])),
        _ => {
            let project = payload["projectId"].as_str().unwrap_or_default();
            unbind(dir, project, payload["accountId"].as_str())
                .map(|()| Value::Null)
                .map_err(|_| error(&none, "failed", "The project binding could not be saved."))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_bindings_are_listed_and_removed_only_by_their_account() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let db = Connection::open(dir.join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "INSERT INTO issue_tracker_bindings
               (project_id,tracker,account_id,scope,additional_scopes,updated_at)
             VALUES('a','linear',NULL,'ENG','[]','t'),('b','jira','2','OPS','[\"SRE\"]','t')",
        )
        .unwrap();
        let listed = || handle(dir, "issueTrackers.list", &json!({})).unwrap();
        assert_eq!(
            listed(),
            json!({"trackers":[],"accounts":[],
                "bindings":{"a":{"tracker":"linear","scope":"ENG"}},
                "accountBindings":{"b":{"tracker":"jira","scope":"OPS","accountId":"2",
                    "additionalScopes":["SRE"]}}})
        );
        let unbind = |input| handle(dir, "issueTrackers.bindProject", &input).unwrap();
        unbind(json!({"projectId":"b","binding":null}));
        assert_eq!(listed()["accountBindings"]["b"]["scope"], "OPS");
        unbind(json!({"projectId":"b","binding":null,"accountId":"2"}));
        unbind(json!({"projectId":"a","binding":null}));
        assert_eq!(listed()["bindings"], json!({}));
        assert_eq!(listed()["accountBindings"], json!({}));
    }

    #[test]
    fn no_tracker_can_be_connected_or_bound() {
        let dir = Path::new("unused");
        for (tag, payload) in [
            (
                "issueTrackers.connect",
                json!({"tracker":"linear","token":"x"}),
            ),
            (
                "issueTrackers.bindProject",
                json!({"projectId":"a","binding":{"tracker":"linear","scope":"ENG"}}),
            ),
        ] {
            assert!(writes(tag));
            let refused = handle(dir, tag, &payload).unwrap_err();
            assert_eq!(refused["reason"], "unknown-tracker");
            assert_eq!(refused["tracker"], "linear");
        }
    }
}
