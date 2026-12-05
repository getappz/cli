use chrono::DateTime;
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
enum Check {
    Watch {
        chain: Vec<String>,
        subject: String,
        scopes: Vec<String>,
        successor: Option<String>,
    },
    Websocket {
        session: String,
    },
    Signed {
        session: String,
    },
    Peer {
        session: String,
    },
    Dev {
        session: String,
    },
}

fn fetch(db: &Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    // Same fields as AuthSessionRepository.getById. Its decoder validates every row we consult.
    let mut query = db.prepare_cached("SELECT json_object(
        'sessionId',session_id,'subject',subject,'scopes',scopes,'method',method,
        'clientLabel',client_label,'clientIpAddress',client_ip_address,'clientUserAgent',client_user_agent,
        'clientDeviceType',client_device_type,'clientOs',client_os,'clientBrowser',client_browser,
        'issuedAt',issued_at,'expiresAt',expires_at,'lastConnectedAt',last_connected_at,'revokedAt',revoked_at)
        FROM auth_sessions WHERE session_id=?1")?;
    let record: Option<String> = query.query_row([id], |row| row.get(0)).optional()?;
    record
        .map(|value| {
            serde_json::from_str(&value).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()
}

fn expiry(row: &Value) -> Option<i64> {
    let text = row["expiresAt"].as_str()?;
    let time = DateTime::parse_from_rfc3339(text).ok()?;
    // Alternate spellings use the existing Effect DateTime decoder.
    (time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true) == text)
        .then(|| time.timestamp_millis())
}

fn check(db: &Connection, request: Check, now: i64) -> rusqlite::Result<Value> {
    let mut rows = Vec::new();
    let state = match request {
        Check::Watch {
            chain,
            subject,
            scopes,
            successor,
        } => {
            for id in &chain {
                if let Some(row) = fetch(db, id)? {
                    rows.push(row);
                }
            }
            if rows.len() != chain.len()
                || rows.is_empty()
                || rows.iter().any(|row| !row["revokedAt"].is_null())
            {
                "closed"
            } else if let Some(deadline) = rows.last().and_then(expiry) {
                if deadline > now {
                    return Ok(json!({"state":"wait","deadline":deadline,"rows":rows}));
                }
                match successor.filter(|id| !chain.contains(id)) {
                    Some(id) => match fetch(db, &id)? {
                        Some(row) => {
                            let grant: Option<Vec<String>> = row["scopes"]
                                .as_str()
                                .and_then(|text| serde_json::from_str(text).ok());
                            let allowed = row["revokedAt"].is_null()
                                && row["subject"].as_str() == Some(&subject)
                                && grant.is_some_and(|grant| {
                                    scopes.iter().all(|scope| grant.contains(scope))
                                });
                            rows.push(row);
                            if allowed { "successor" } else { "expired" }
                        }
                        None => "expired",
                    },
                    None => "expired",
                }
            } else {
                "legacy"
            }
        }
        mode => {
            let id = match &mode {
                Check::Websocket { session }
                | Check::Signed { session }
                | Check::Dev { session }
                | Check::Peer { session } => session,
                _ => unreachable!(),
            };
            let Some(row) = fetch(db, id)? else {
                return Ok(json!({"state":"missing","rows":rows}));
            };
            let revoked = !row["revokedAt"].is_null();
            let deadline = expiry(&row);
            rows.push(row);
            if revoked && !matches!(mode, Check::Websocket { .. }) {
                "revoked"
            } else if matches!(mode, Check::Signed { .. }) {
                "active"
            } else if let Some(deadline) = deadline {
                if deadline <= now {
                    "expired"
                } else if revoked {
                    "revoked"
                } else {
                    "active"
                }
            } else {
                "legacy"
            }
        }
    };
    Ok(json!({"state":state,"rows":rows}))
}

pub fn inspect(db: &Connection, input: &str) -> rusqlite::Result<Value> {
    #[derive(Deserialize)]
    struct Input {
        now: i64,
        #[serde(flatten)]
        check: Check,
    }
    let args: Input = serde_json::from_str(input)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    if !db.is_autocommit() {
        return check(db, args.check, args.now);
    }
    let tx = db.unchecked_transaction()?;
    let result = check(&tx, args.check, args.now)?;
    tx.commit()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE auth_sessions (
            session_id TEXT PRIMARY KEY, subject TEXT, scopes TEXT, method TEXT, client_label TEXT,
            client_ip_address TEXT, client_user_agent TEXT, client_device_type TEXT, client_os TEXT,
            client_browser TEXT, issued_at TEXT, expires_at TEXT, last_connected_at TEXT, revoked_at TEXT);
            INSERT INTO auth_sessions (session_id,subject,scopes,method,client_device_type,issued_at,expires_at)
            VALUES ('first','person','[\"orchestration:read\"]','dpop-access-token','desktop','1970-01-01T00:00:00.000Z','1970-01-01T00:00:01.000Z'),
            ('renewed','person','[\"orchestration:read\"]','dpop-access-token','desktop','1970-01-01T00:00:00.000Z','1970-01-01T00:00:05.000Z');").unwrap();
        db
    }

    #[test]
    fn enforces_each_token_deadline_and_error_precedence() {
        let db = database();
        for (mode, expected) in [
            ("websocket", "expired"),
            ("dev", "expired"),
            ("signed", "active"),
            ("peer", "expired"),
        ] {
            let result = inspect(
                &db,
                &json!({"mode":mode,"session":"first","now":1000}).to_string(),
            )
            .unwrap();
            assert_eq!(result["state"], expected);
            assert_eq!(result["rows"][0]["subject"], "person");
        }
        db.execute("UPDATE auth_sessions SET revoked_at=issued_at", [])
            .unwrap();
        for (mode, expected) in [
            ("websocket", "expired"),
            ("dev", "revoked"),
            ("signed", "revoked"),
            ("peer", "revoked"),
        ] {
            assert_eq!(
                inspect(
                    &db,
                    &json!({"mode":mode,"session":"first","now":1000}).to_string()
                )
                .unwrap()["state"],
                expected
            );
        }
    }

    #[test]
    fn watches_every_predecessor_and_rechecks_renewal_subject_and_scopes() {
        let db = database();
        let watch = |chain: &[&str], now: i64| {
            inspect(&db,&json!({
            "mode":"watch","chain":chain,"now":now,"subject":"person","scopes":["orchestration:read"],"successor":"renewed"
        }).to_string()).unwrap()
        };
        assert_eq!(watch(&["first"], 999)["deadline"], 1000);
        assert_eq!(watch(&["first"], 1000)["state"], "successor");
        assert_eq!(watch(&["first", "renewed"], 1100)["deadline"], 5000);
        db.execute(
            "UPDATE auth_sessions SET subject='someone else' WHERE session_id='renewed'",
            [],
        )
        .unwrap();
        assert_eq!(watch(&["first"], 1000)["state"], "expired");
        db.execute(
            "UPDATE auth_sessions SET subject='person', scopes='[]' WHERE session_id='renewed'",
            [],
        )
        .unwrap();
        assert_eq!(watch(&["first"], 1000)["state"], "expired");
        db.execute(
            "UPDATE auth_sessions SET revoked_at=issued_at WHERE session_id='first'",
            [],
        )
        .unwrap();
        assert_eq!(watch(&["first", "renewed"], 1100)["state"], "closed");
        assert_eq!(watch(&["absent"], 1100)["state"], "closed");
    }
}
