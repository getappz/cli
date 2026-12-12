//! `peerLinks.list`, `peerLinks.link` and `peerLinks.unlink`, as Node's `PeerLinks` answers them.
use super::{LinkFailure, Result};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

/// What the client gets back: the value, or a `PeerLinkError`. `None` is an input
/// Node's schema would refuse before the call.
pub(crate) type Reply = Option<std::result::Result<Value, Value>>;

fn reply(result: Result<Value>) -> Reply {
    Some(result.map_err(|error| match error.downcast::<LinkFailure>() {
        Ok(failure) => {
            let mut error = json!({"_tag":"PeerLinkError","reason":failure.reason,"message":failure.message});
            if let Some(label) = failure.answered_as {
                error["answeredAs"] = label.into();
            }
            error
        }
        Err(cause) => {
            eprintln!("Peer link storage failed: {cause}");
            json!({
                "_tag":"PeerLinkError","reason":"storage",
                "message":"Linked environments could not be read or saved here. The server log has details.",
            })
        }
    }))
}

fn open(dir: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

/// A trimmed, non-empty string, as `TrimmedNonEmptyString` decodes.
fn text<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty() && s.trim() == *s)
}

pub(crate) fn list(dir: &Path) -> Reply {
    reply(open(dir).and_then(|db| Ok(json!({"links": super::links(&db, dir)?}))))
}

pub(crate) fn link(dir: &Path, input: &Value) -> Reply {
    let url = text(input, "url")?;
    let mut urls = vec![url.to_owned()];
    if let Some(more) = input.get("alternateUrls") {
        for u in more.as_array()? {
            urls.push(
                u.as_str()
                    .filter(|s| !s.is_empty() && s.trim() == *s)?
                    .to_owned(),
            );
        }
    }
    let code = text(input, "pairingCode")?;
    let access = input["access"]
        .as_str()
        .filter(|a| super::access(a).is_some())?;
    let expected = match input.get("expectedEnvironmentId") {
        None => None,
        Some(id) => {
            let id = id.as_str().filter(|s| !s.is_empty())?;
            let name = match input.get("expectedLabel") {
                None => id,
                Some(_) => text(input, "expectedLabel")?,
            };
            Some((id, name))
        }
    };
    reply(
        open(dir).and_then(|mut db| {
            Ok(super::link(&mut db, dir, &urls, code, access, false, expected)?.0)
        }),
    )
}

pub(crate) fn unlink(dir: &Path, input: &Value) -> Reply {
    let id = input["environmentId"].as_str().filter(|s| !s.is_empty())?;
    reply(open(dir).and_then(|mut db| {
        let (removed, ended_there) = super::forget(&mut db, dir, id)?;
        Ok(json!({"removed":removed,"endedThere":ended_there}))
    }))
}
