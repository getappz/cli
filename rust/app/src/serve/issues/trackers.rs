//! Node's `issue/IssueTrackerConnections.ts`: one credential per standalone tracker account in the
//! secret store, and the per-project binding to one of its scopes.
use super::standalone::{Failure, Standalone};
use super::{jira, linear};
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

fn refused(kind: Standalone, reason: &str, detail: &str) -> Value {
    error(&kind.tracker().into(), reason, detail)
}

fn require_tracker(tracker: &Value) -> Result<Standalone, Value> {
    tracker.as_str().and_then(Standalone::of).ok_or_else(|| {
        error(
            tracker,
            "unknown-tracker",
            "This server has no such issue tracker.",
        )
    })
}

/// What the settings page asks for, and the fields saved beside the token.
fn descriptor(kind: Standalone) -> Value {
    match kind {
        Standalone::Linear => json!({"displayName":"Linear","scopeNoun":"team",
            "credential":{"label":"Personal API key",
                "helpUrl":"https://linear.app/settings/account/security"}}),
        Standalone::Jira => json!({"displayName":"Jira","scopeNoun":"project",
            "credential":{"label":"API token",
                "helpUrl":"https://id.atlassian.com/manage-profile/security/api-tokens",
                "fields":[
                    {"key":"site","label":"Site","placeholder":"yourteam.atlassian.net"},
                    {"key":"email","label":"Account email","placeholder":"you@example.com"}]}}),
    }
}

/// One entry of `IssueTrackerConnectionList`.
fn connection(kind: Standalone, account: Option<&str>, connected: bool) -> Value {
    let mut connection = descriptor(kind);
    for (key, value) in [
        ("tracker", kind.tracker().into()),
        ("host", kind.host().into()),
        ("connected", connected.into()),
        ("account", Value::Null),
        ("detail", Value::Null),
        ("scopes", json!([])),
    ] {
        connection[key] = value;
    }
    if let Some(account) = account {
        connection["accountId"] = account.into();
    }
    connection
}

fn probed(kind: Standalone, account: Option<&str>, probe: &Value, stored: &str) -> Value {
    let mut connection = connection(kind, account, true);
    for key in ["account", "workspace", "scopes"] {
        if !probe[key].is_null() {
            connection[key] = probe[key].clone();
        }
    }
    connection["fields"] = saved_fields(stored);
    connection
}

/// Node's `encodeIssueTrackerCredential`: a token alone is itself, one with fields is JSON.
fn encode(token: &str, fields: &Map<String, Value>) -> String {
    if fields.is_empty() {
        token.to_owned()
    } else {
        json!({"token":token,"fields":fields}).to_string()
    }
}

fn saved_fields(stored: &str) -> Value {
    serde_json::from_str::<Value>(stored)
        .ok()
        .map(|mut stored| stored["fields"].take())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// A tracker's API, taking the stored credential so a new one can be vetted before it is saved.
type Api<'a> = dyn Fn(Standalone, &str, &str, Value) -> Result<Value, Failure> + Sync + 'a;

fn probe(kind: Standalone, api: &Api, stored: &str) -> Result<Value, Failure> {
    let api = |operation: &str, variables: Value| api(kind, stored, operation, variables);
    match kind {
        Standalone::Linear => linear::probe(&api),
        Standalone::Jira => jira::probe(&api),
    }
}

/// A stored credential the tracker refuses is status, not a failure.
fn current(kind: Standalone, dir: &Path, account: Option<&str>, api: &Api) -> Result<Value, Value> {
    let stored = Secrets::open(dir)
        .and_then(|secrets| secrets.get(&kind.secret_name(account)))
        .map_err(|_| refused(kind, "failed", "The stored credential could not be read."))?;
    let Some(stored) = stored else {
        return Ok(connection(kind, account, false));
    };
    Ok(match probe(kind, api, &stored) {
        Ok(found) => probed(kind, account, &found, &stored),
        Err(failure) => {
            let mut connection = connection(kind, account, true);
            connection["detail"] = failure.detail.into();
            connection["fields"] = saved_fields(&stored);
            connection
        }
    })
}

/// The added accounts of every tracker this server has, oldest first.
fn accounts(db: &Connection) -> rusqlite::Result<Vec<(Standalone, String)>> {
    let mut statement = db.prepare(
        "SELECT tracker,account_id FROM issue_tracker_accounts ORDER BY created_at,account_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut all = Vec::new();
    for row in rows {
        let (tracker, account) = row?;
        all.extend(Standalone::of(&tracker).map(|kind| (kind, account)));
    }
    Ok(all)
}

fn saved_accounts(db: &Connection, kind: Standalone) -> Result<Vec<String>, Value> {
    let all = accounts(db)
        .map_err(|_| refused(kind, "failed", "The saved accounts could not be read."))?;
    Ok(all
        .into_iter()
        .filter(|(tracker, _)| *tracker == kind)
        .map(|(_, account)| account)
        .collect())
}

fn require_account<'a>(
    db: &Connection,
    kind: Standalone,
    account: Option<&'a str>,
) -> Result<Option<&'a str>, Value> {
    match account {
        Some(wanted)
            if !saved_accounts(db, kind)?
                .iter()
                .any(|saved| saved == wanted) =>
        {
            Err(refused(
                kind,
                "failed",
                "This account is not saved on the server.",
            ))
        }
        _ => Ok(account),
    }
}

fn disconnect(
    kind: Standalone,
    dir: &Path,
    db: &mut Connection,
    account: Option<&str>,
) -> Result<Value, Value> {
    Secrets::open(dir)
        .and_then(|secrets| secrets.remove(&kind.secret_name(account)))
        .map_err(|_| refused(kind, "failed", "The credential could not be removed."))?;
    // Bindings to an account nobody is signed into would only produce errors in every listing.
    let clear = |db: &mut Connection| {
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM issue_tracker_bindings WHERE tracker=?1 AND account_id IS ?2",
            params![kind.tracker(), account],
        )?;
        tx.execute(
            "DELETE FROM issue_tracker_accounts WHERE tracker=?1 AND account_id IS ?2",
            params![kind.tracker(), account],
        )?;
        tx.commit()
    };
    clear(db).map_err(|_| refused(kind, "failed", "The project bindings could not be cleared."))?;
    Ok(connection(kind, account, false))
}

fn writable(kind: Standalone, dir: &Path) -> Result<Connection, Value> {
    open(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|_| refused(kind, "failed", "The saved accounts could not be read."))
}

/// The values of the credential's fields, all of which a new credential needs.
fn fields(kind: Standalone, given: &Value) -> Result<Map<String, Value>, Value> {
    let descriptor = descriptor(kind);
    let mut fields = Map::new();
    for field in descriptor["credential"]["fields"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let key = field["key"].as_str().unwrap_or_default();
        let Some(value) = given[key].as_str() else {
            let name = descriptor["displayName"].as_str().unwrap_or_default();
            let label = field["label"].as_str().unwrap_or_default().to_lowercase();
            let detail = format!("{name} needs its {label} too.");
            return Err(refused(kind, "rejected", &detail));
        };
        fields.insert(key.to_owned(), value.trim().into());
    }
    Ok(fields)
}

fn connect(dir: &Path, payload: &Value, api: &Api) -> Result<Value, Value> {
    let kind = require_tracker(&payload["tracker"])?;
    let add = payload["addAccount"] == true;
    let wanted = payload["accountId"].as_str();
    if payload["token"].is_null() {
        if add {
            return Err(refused(kind, "failed", "A new account needs a credential."));
        }
        let _held = lock();
        let mut db = writable(kind, dir)?;
        let account = require_account(&db, kind, wanted)?;
        return disconnect(kind, dir, &mut db, account);
    }
    let token = payload["token"].as_str().unwrap_or_default().trim();
    if token.is_empty() {
        let name = descriptor(kind)["displayName"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        return Err(refused(
            kind,
            "rejected",
            &format!("{name} rejected the API key."),
        ));
    }
    let fields = fields(kind, &payload["fields"])?;
    let credential = encode(token, &fields);
    // The tracker is asked before the lock, so a slow probe never holds up other settings.
    let found = probe(kind, api, &credential).map_err(|failure| {
        let reason = if failure.reason == "unauthenticated" {
            "rejected"
        } else {
            "failed"
        };
        refused(kind, reason, &failure.detail)
    })?;
    let _held = lock();
    let db = writable(kind, dir)?;
    let created = add.then(|| uuid::Uuid::new_v4().to_string());
    let account = match &created {
        Some(created) => Some(created.as_str()),
        None => require_account(&db, kind, wanted)?,
    };
    let unstored = |_| refused(kind, "failed", "The credential could not be stored.");
    let secrets = Secrets::open(dir).map_err(unstored)?;
    let others = saved_accounts(&db, kind)?;
    for other in std::iter::once(None).chain(others.iter().map(|o| Some(o.as_str()))) {
        if other == account {
            continue;
        }
        let stored = secrets
            .get(&kind.secret_name(other))
            .map_err(|_| refused(kind, "failed", "The stored credential could not be read."))?;
        if stored.is_some_and(|stored| stored == credential) {
            return Err(refused(
                kind,
                "failed",
                "This credential is already connected as another account.",
            ));
        }
    }
    let name = kind.secret_name(account);
    secrets
        .set(&name, credential.as_bytes())
        .map_err(unstored)?;
    if let Some(created) = &created {
        let saved = db.execute(
            "INSERT INTO issue_tracker_accounts (tracker,account_id,created_at) VALUES(?1,?2,?3)",
            params![kind.tracker(), created, now()],
        );
        if saved.is_err() {
            let _ = secrets.remove(&name);
            return Err(refused(kind, "failed", "The account could not be saved."));
        }
    }
    Ok(probed(kind, account, &found, &credential))
}

fn now() -> String {
    chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn bind(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let binding = &payload["binding"];
    let tracker = &binding["tracker"];
    let project = payload["projectId"].as_str().unwrap_or_default().trim();
    let saving = || error(tracker, "failed", "The project binding could not be saved.");
    if binding.is_null() {
        let _held = lock();
        return unbind(dir, project, payload["accountId"].as_str())
            .map(|()| Value::Null)
            .map_err(|_| saving());
    }
    let kind = require_tracker(tracker)?;
    let _held = lock();
    let db = writable(kind, dir)?;
    let account = require_account(&db, kind, binding["accountId"].as_str())?;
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
            kind.tracker(),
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

type Accounts = Vec<(Standalone, String)>;

fn bindings(dir: &Path) -> rusqlite::Result<(Value, Value, Accounts)> {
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
    let (bound, account_bound, saved) = bindings(dir).map_err(|_| {
        refused(
            Standalone::Linear,
            "failed",
            "The project bindings could not be read.",
        )
    })?;
    let firsts = Standalone::ALL.map(|kind| (kind, None));
    let added = saved.iter().map(|(kind, id)| (*kind, Some(id.as_str())));
    let all: Vec<(Standalone, Option<&str>)> = firsts.into_iter().chain(added).collect();
    let mut probed = std::thread::scope(|threads| {
        let spawned: Vec<_> = all
            .iter()
            .map(|(kind, account)| {
                (
                    *kind,
                    threads.spawn(move || current(*kind, dir, *account, api)),
                )
            })
            .collect();
        spawned
            .into_iter()
            .map(|(kind, thread)| {
                thread.join().unwrap_or_else(|_| {
                    Err(refused(
                        kind,
                        "failed",
                        "The saved accounts could not be read.",
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()
    })?;
    let added = probed.split_off(Standalone::ALL.len());
    Ok(json!({"trackers":probed,"accounts":added,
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
    dispatch(
        dir,
        tag,
        payload,
        &|kind, stored, operation, variables| match kind {
            Standalone::Linear => {
                let token = linear::stored_token(stored);
                linear::request(&url, &token, operation, variables)
            }
            Standalone::Jira => jira::connected(Ok(stored.to_owned()))(operation, variables),
        },
    )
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
