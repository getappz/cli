//! Node's `issue/IssueTrackerConnections.ts`: one credential per standalone tracker account in the
//! secret store, and the per-project binding to one of its scopes. Linear is the only adapter.
use super::linear;
use crate::connect_cli::Secrets;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Account checks, credential writes, and removals run one at a time, so a removal cannot land
/// between a check and the write that relied on it.
static ACCOUNTS: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    ACCOUNTS.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn writes(tag: &str) -> bool {
    matches!(tag, "issueTrackers.connect" | "issueTrackers.bindProject")
}

fn error(tracker: &Value, reason: &str, detail: &str) -> Value {
    json!({"_tag":"IssueTrackerConnectionError",
        "tracker":tracker.as_str().unwrap_or("none"),"reason":reason,"detail":detail})
}

fn refused(reason: &str, detail: &str) -> Value {
    error(&linear::TRACKER.into(), reason, detail)
}

fn require_tracker(tracker: &Value) -> Result<(), Value> {
    if tracker == linear::TRACKER {
        Ok(())
    } else {
        Err(error(
            tracker,
            "unknown-tracker",
            "This server has no such issue tracker.",
        ))
    }
}

/// One entry of `IssueTrackerConnectionList`.
fn connection(account: Option<&str>, connected: bool) -> Value {
    let mut connection = json!({"tracker":linear::TRACKER,"displayName":"Linear",
        "host":linear::HOST,"scopeNoun":"team",
        "credential":{"label":"Personal API key",
            "helpUrl":"https://linear.app/settings/account/security"},
        "connected":connected,"account":null,"detail":null,"scopes":[]});
    if let Some(account) = account {
        connection["accountId"] = account.into();
    }
    connection
}

fn probed(account: Option<&str>, probe: &Value) -> Value {
    let mut connection = connection(account, true);
    for key in ["account", "workspace", "scopes"] {
        if !probe[key].is_null() {
            connection[key] = probe[key].clone();
        }
    }
    connection["fields"] = json!({});
    connection
}

/// Linear's API, taking the token so a new one can be vetted before it is stored.
type Api<'a> = dyn Fn(&str, &str, Value) -> Result<Value, linear::Failure> + Sync + 'a;

fn probe(api: &Api, token: &str) -> Result<Value, linear::Failure> {
    linear::probe(&|operation, variables| api(token, operation, variables))
}

/// A stored credential the tracker refuses is status, not a failure.
fn current(dir: &Path, account: Option<&str>, api: &Api) -> Result<Value, Value> {
    let stored = Secrets::open(dir)
        .and_then(|secrets| secrets.get(&linear::secret_name(account)))
        .map_err(|_| refused("failed", "The stored credential could not be read."))?;
    let Some(stored) = stored else {
        return Ok(connection(account, false));
    };
    Ok(match probe(api, &linear::stored_token(&stored)) {
        Ok(found) => probed(account, &found),
        Err(failure) => {
            let mut connection = connection(account, true);
            connection["detail"] = failure.detail.into();
            connection["fields"] = json!({});
            connection
        }
    })
}

fn accounts(db: &Connection) -> rusqlite::Result<Vec<String>> {
    db.prepare(
        "SELECT account_id FROM issue_tracker_accounts WHERE tracker=?1
         ORDER BY created_at,account_id",
    )?
    .query_map([linear::TRACKER], |row| row.get(0))?
    .collect()
}

fn saved_accounts(db: &Connection) -> Result<Vec<String>, Value> {
    accounts(db).map_err(|_| refused("failed", "The saved accounts could not be read."))
}

fn require_account<'a>(
    db: &Connection,
    account: Option<&'a str>,
) -> Result<Option<&'a str>, Value> {
    match account {
        Some(wanted) if !saved_accounts(db)?.iter().any(|saved| saved == wanted) => Err(refused(
            "failed",
            "This account is not saved on the server.",
        )),
        _ => Ok(account),
    }
}

fn disconnect(dir: &Path, db: &mut Connection, account: Option<&str>) -> Result<Value, Value> {
    Secrets::open(dir)
        .and_then(|secrets| secrets.remove(&linear::secret_name(account)))
        .map_err(|_| refused("failed", "The credential could not be removed."))?;
    // Bindings to an account nobody is signed into would only produce errors in every listing.
    let clear = |db: &mut Connection| {
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM issue_tracker_bindings WHERE tracker=?1 AND account_id IS ?2",
            params![linear::TRACKER, account],
        )?;
        tx.execute(
            "DELETE FROM issue_tracker_accounts WHERE tracker=?1 AND account_id IS ?2",
            params![linear::TRACKER, account],
        )?;
        tx.commit()
    };
    clear(db).map_err(|_| refused("failed", "The project bindings could not be cleared."))?;
    Ok(connection(account, false))
}

fn writable(dir: &Path) -> Result<Connection, Value> {
    open(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|_| refused("failed", "The saved accounts could not be read."))
}

fn connect(dir: &Path, payload: &Value, api: &Api) -> Result<Value, Value> {
    require_tracker(&payload["tracker"])?;
    let add = payload["addAccount"] == true;
    let wanted = payload["accountId"].as_str();
    if payload["token"].is_null() {
        if add {
            return Err(refused("failed", "A new account needs a credential."));
        }
        let _held = lock();
        let mut db = writable(dir)?;
        let account = require_account(&db, wanted)?;
        return disconnect(dir, &mut db, account);
    }
    let token = payload["token"].as_str().unwrap_or_default().trim();
    if token.is_empty() {
        return Err(refused("rejected", "Linear rejected the API key."));
    }
    // The tracker is asked before the lock, so a slow probe never holds up other settings.
    let found = probe(api, token).map_err(|failure| {
        let reason = if failure.reason == "unauthenticated" {
            "rejected"
        } else {
            "failed"
        };
        refused(reason, &failure.detail)
    })?;
    let _held = lock();
    let db = writable(dir)?;
    let created = add.then(|| uuid::Uuid::new_v4().to_string());
    let account = match &created {
        Some(created) => Some(created.as_str()),
        None => require_account(&db, wanted)?,
    };
    let unstored = |_| refused("failed", "The credential could not be stored.");
    let secrets = Secrets::open(dir).map_err(unstored)?;
    let others = saved_accounts(&db)?;
    for other in std::iter::once(None).chain(others.iter().map(|o| Some(o.as_str()))) {
        if other == account {
            continue;
        }
        let stored = secrets
            .get(&linear::secret_name(other))
            .map_err(|_| refused("failed", "The stored credential could not be read."))?;
        if stored.is_some_and(|stored| linear::stored_token(&stored) == token) {
            return Err(refused(
                "failed",
                "This credential is already connected as another account.",
            ));
        }
    }
    let name = linear::secret_name(account);
    secrets.set(&name, token.as_bytes()).map_err(unstored)?;
    if let Some(created) = &created {
        let saved = db.execute(
            "INSERT INTO issue_tracker_accounts (tracker,account_id,created_at) VALUES(?1,?2,?3)",
            params![linear::TRACKER, created, now()],
        );
        if saved.is_err() {
            let _ = secrets.remove(&name);
            return Err(refused("failed", "The account could not be saved."));
        }
    }
    Ok(probed(account, &found))
}

fn now() -> String {
    chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn bind(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let binding = &payload["binding"];
    let tracker = &binding["tracker"];
    if !binding.is_null() {
        require_tracker(tracker)?;
    }
    let project = payload["projectId"].as_str().unwrap_or_default().trim();
    let saving = || error(tracker, "failed", "The project binding could not be saved.");
    let _held = lock();
    if binding.is_null() {
        return unbind(dir, project, payload["accountId"].as_str())
            .map(|()| Value::Null)
            .map_err(|_| saving());
    }
    let db = writable(dir)?;
    let account = require_account(&db, binding["accountId"].as_str())?;
    let scope = binding["scope"].as_str().unwrap_or_default().trim();
    if project.is_empty() || scope.is_empty() {
        return Err(saving());
    }
    let additional = match &binding["additionalScopes"] {
        Value::Array(all) => Value::from(all.clone()),
        _ => json!([]),
    };
    db.execute(
        "INSERT INTO issue_tracker_bindings
           (project_id,tracker,account_id,scope,additional_scopes,updated_at)
         VALUES(?1,?2,?3,?4,?5,?6)
         ON CONFLICT (project_id) DO UPDATE SET tracker=excluded.tracker,
           account_id=excluded.account_id,scope=excluded.scope,
           additional_scopes=excluded.additional_scopes,updated_at=excluded.updated_at",
        params![
            project,
            linear::TRACKER,
            account,
            scope,
            additional.to_string(),
            now()
        ],
    )
    .map_err(|_| saving())?;
    Ok(Value::Null)
}

fn open(dir: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(dir.join("statev2.sqlite"), flags)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(db)
}

fn bindings(dir: &Path) -> rusqlite::Result<(Value, Value, Vec<String>)> {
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
        let additional: Value = serde_json::from_str(&row.get::<_, String>(4)?).unwrap_or_default();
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
    Ok((bindings.into(), accounts.into(), self::accounts(&db)?))
}

/// Every account probed against its stored credential, and the bindings.
fn list(dir: &Path, api: &Api) -> Result<Value, Value> {
    let (bound, account_bound, saved) =
        bindings(dir).map_err(|_| refused("failed", "The project bindings could not be read."))?;
    let first = current(dir, None, api)?;
    let added = std::thread::scope(|threads| {
        let spawned: Vec<_> = saved
            .iter()
            .map(|account| threads.spawn(move || current(dir, Some(account), api)))
            .collect();
        spawned
            .into_iter()
            .map(|thread| {
                thread.join().unwrap_or_else(|_| {
                    Err(refused("failed", "The saved accounts could not be read."))
                })
            })
            .collect::<Result<Vec<_>, _>>()
    })?;
    Ok(json!({"trackers":[first],"accounts":added,
        "bindings":bound,"accountBindings":account_bound}))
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
    let url = linear::api_url();
    dispatch(dir, tag, payload, &|token, operation, variables| {
        linear::request(&url, token, operation, variables)
    })
}

fn dispatch(dir: &Path, tag: &str, payload: &Value, api: &Api) -> Result<Value, Value> {
    match tag {
        "issueTrackers.list" => list(dir, api),
        "issueTrackers.connect" => connect(dir, payload, api),
        _ => bind(dir, payload),
    }
}

#[cfg(test)]
mod tests;
