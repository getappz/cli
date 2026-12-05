use std::{path::Path, process::ExitCode, time::SystemTime};

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Name {
    environment_id: String,
    label: String,
}

// The server writes UTC milliseconds. Other stored spellings need its JavaScript date parser.
fn timestamp(text: &str) -> Option<i64> {
    let date = DateTime::parse_from_rfc3339(text).ok()?;
    (date.timestamp_subsec_nanos() < 1_000_000_000
        && date.to_rfc3339_opts(SecondsFormat::Millis, true) == text)
        .then(|| date.timestamp_millis())
}

fn names(db: &Connection) -> Option<Vec<Name>> {
    let mut statement = db
        .prepare(
            "SELECT environment_id, label, urls_json, access, linked_at,
                CASE WHEN fenced = 1 THEN expires_at ELSE linked_at END, last_reached_at
         FROM peer_environment_links ORDER BY label, environment_id",
        )
        .ok()?;
    let mut rows = statement.query([]).ok()?;
    let mut links = Vec::new();
    while let Some(row) = rows.next().ok()? {
        let environment_id: String = row.get(0).ok()?;
        if environment_id.is_empty()
            || environment_id.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
                != environment_id
        {
            return None;
        }
        // PeerLinks.toLink validates stored metadata even for expired links.
        serde_json::from_str::<Vec<String>>(&row.get::<_, String>(2).ok()?).ok()?;
        if !matches!(
            row.get::<_, String>(3).ok()?.as_str(),
            "read-only" | "approval-required" | "auto-accept-edits" | "auto" | "full-access"
        ) {
            return None;
        }
        timestamp(&row.get::<_, String>(4).ok()?)?;
        let expiry = timestamp(&row.get::<_, String>(5).ok()?)?;
        if let Some(last_reached) = row.get::<_, Option<String>>(6).ok()? {
            timestamp(&last_reached)?;
        }
        links.push((
            expiry,
            Name {
                environment_id,
                label: row.get(1).ok()?,
            },
        ));
    }
    let now = DateTime::<Utc>::from(SystemTime::now()).timestamp_millis();
    Some(
        links
            .into_iter()
            .filter(|(expiry, _)| *expiry > now)
            .map(|(_, name)| name)
            .collect(),
    )
}

pub fn print(path: &Path) -> ExitCode {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok();
    match db.as_ref().and_then(names) {
        Some(links) if serde_json::to_writer(std::io::stdout().lock(), &links).is_ok() => {
            ExitCode::SUCCESS
        }
        _ => ExitCode::FAILURE,
    }
}

/// Called inside the authenticated socket's read transaction. Both the session grant and the
/// result come from one database snapshot. No environment secrets are selected.
pub fn rpc(db: &Connection, session_id: &str) -> rusqlite::Result<serde_json::Value> {
    let principal = db.query_row(
        "SELECT scopes, expires_at FROM auth_sessions WHERE session_id = ?1 AND revoked_at IS NULL",
        [session_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    ).optional()?;
    let denied = serde_json::json!({"outcome":"denied"});
    let Some((scopes, expiry)) = principal else {
        return Ok(denied);
    };
    let scopes: Option<Vec<String>> = serde_json::from_str(&scopes).ok();
    if !scopes.is_some_and(|scopes| scopes.iter().any(|scope| scope == "orchestration:read")) {
        return Ok(denied);
    }
    let Some(expiry) = timestamp(&expiry) else {
        return Ok(serde_json::json!({"outcome":"legacyExpiry","expiry":expiry}));
    };
    if expiry <= DateTime::<Utc>::from(SystemTime::now()).timestamp_millis() {
        return Ok(denied);
    }
    Ok(match names(db) {
        Some(links) => serde_json::json!({"outcome":"ok","result":{ "links":links }}),
        None => serde_json::json!({"outcome":"legacyLinks"}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_requires_a_current_positive_scope_before_reading_links() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE auth_sessions(session_id TEXT, scopes TEXT, expires_at TEXT, revoked_at TEXT);
            CREATE TABLE peer_environment_links(environment_id TEXT, label TEXT, urls_json TEXT, access TEXT, linked_at TEXT, expires_at TEXT, last_reached_at TEXT, fenced INTEGER);
            INSERT INTO auth_sessions VALUES ('session', '[\"orchestration:read\"]', '2999-01-01T00:00:00.000Z', NULL);
            INSERT INTO peer_environment_links VALUES ('peer','Work','[]','read-only','2000-01-01T00:00:00.000Z','2999-01-01T00:00:00.000Z',NULL,1);").unwrap();
        assert_eq!(
            rpc(&db, "session").unwrap()["result"]["links"][0]["environmentId"],
            "peer"
        );
        assert_eq!(rpc(&db, "missing").unwrap()["outcome"], "denied");
        for change in [
            "scopes='[]'",
            "scopes='malformed'",
            "expires_at='2000-01-01T00:00:00.000Z'",
            "revoked_at='now'",
        ] {
            let tx = db.transaction().unwrap();
            tx.execute_batch(&format!("UPDATE auth_sessions SET {change}"))
                .unwrap();
            assert_eq!(
                rpc(&tx, "session").unwrap()["outcome"],
                "denied",
                "{change}"
            );
        }
    }
}
