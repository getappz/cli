//! MCP `t3_environment_links` and `t3_environment_unlink`, as Node's orchestrator toolkit serves
//! them over `PeerForwarding.links` and `PeerLinks.unlink`.
use super::access::{Failure, unavailable};
use crate::environment_cli::rpc;
use crate::serve::auth::McpPrincipal;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::path::Path;

/// Node's `hiddenWhileLinksOff`: these tools are listed and callable only while the beta is on.
pub(super) const TOOLS: [&str; 3] = [
    "t3_environment_link",
    "t3_environment_links",
    "t3_environment_unlink",
];

const OFF: &str = "Linked environments is off on this machine, so no tool can act on another machine. Leave out environmentId to work here; the user can turn it on in Settings → Labs.";
const NOT_LISTED: &str =
    "Not listed: not linked yet. Call t3_environment_link with a hint from the user's words.";

fn storage(reply: rpc::Reply) -> Result<Value, Failure> {
    match reply {
        Some(Ok(value)) => Ok(value),
        Some(Err(error)) => Err((
            "orchestration_error",
            error["message"].as_str().unwrap_or_default().to_owned(),
        )),
        None => Err(("invalid_params", "Invalid environmentId.".into())),
    }
}

/// `t3_environment_links`. Work a fenced link started never uses this environment's links.
pub(super) fn links(
    dir: &Path,
    principal: &McpPrincipal,
    environment_id: &Value,
) -> Result<Value, Failure> {
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| unavailable())?;
    if let Some(origin) = super::link_origin::fencing(&db, principal).map_err(|_| unavailable())? {
        return Err((
            "capability_denied",
            format!(
                "This work was started from {} through a linked environment, so it cannot use this environment's links. A link paired with full access is not limited this way.",
                origin["label"].as_str().unwrap_or_default()
            ),
        ));
    }
    if !crate::environment_cli::enabled(dir) {
        return Err(("capability_denied", OFF.into()));
    }
    let listed = storage(rpc::list(dir))?;
    let links: Vec<Value> = listed["links"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|link| {
            json!({
                "environmentId": link["environmentId"],
                "label": link["label"],
                "status": link["status"],
                "access": link["access"],
                "expiresAt": link["expiresAt"],
                "lastError": link["lastError"],
            })
        })
        .collect();
    Ok(json!({"environmentId": environment_id, "links": links, "notListed": NOT_LISTED}))
}

/// `t3_environment_unlink`. `check` is Node's `writesEnvironment` caller check.
pub(super) fn unlink(
    dir: &Path,
    args: &Value,
    check: impl Fn() -> Result<(), Failure>,
) -> Result<Value, Failure> {
    let id = args["environmentId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(("invalid_params", "Invalid environmentId.".to_owned()))?;
    check()?;
    let result = storage(rpc::unlink(dir, &json!({"environmentId": id})))?;
    Ok(
        json!({"environmentId": id, "removed": result["removed"], "endedThere": result["endedThere"]}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn principal(peer_link: bool, mode: &str) -> McpPrincipal {
        McpPrincipal {
            peer_link,
            schedule_write: false,
            plan_only: false,
            link_expires_at: None,
            session_id: "session".into(),
            thread_id: None,
            scopes: vec!["orchestration:read".into(), "orchestration:operate".into()],
            runtime_mode_ceiling: mode.into(),
        }
    }

    #[test]
    fn lists_and_forgets_links_as_node_s_tools_do() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        Connection::open(dir.join("statev2.sqlite"))
            .unwrap()
            .execute_batch(
                "INSERT INTO peer_environment_links(environment_id,secret_name,label,urls_json,access,linked_at,expires_at,last_reached_at,last_error,fenced)
                 VALUES('peer','peer-link-0123456789abcdef0123456789abcdef','Work','[]','read-only','2000-01-01T00:00:00.000Z','2001-01-01T00:00:00.000Z',NULL,'gone',1)",
            )
            .unwrap();
        let local = principal(false, "full-access");
        let here = json!("env-here");

        assert_eq!(
            links(dir, &local, &here).unwrap_err(),
            ("capability_denied", OFF.into())
        );
        fs::write(
            dir.join("settings.json"),
            r#"{"linkedEnvironmentsEnabled":true}"#,
        )
        .unwrap();
        assert_eq!(
            links(dir, &local, &here).unwrap(),
            json!({"environmentId":"env-here","notListed":NOT_LISTED,"links":[{
                "environmentId":"peer","label":"Work","status":"expired","access":"read-only",
                "expiresAt":"2001-01-01T00:00:00.000Z","lastError":"gone"}]})
        );
        let fenced = links(dir, &principal(true, "approval-required"), &here).unwrap_err();
        assert_eq!(fenced.0, "capability_denied");
        assert!(
            fenced
                .1
                .contains("so it cannot use this environment's links."),
            "{}",
            fenced.1
        );
        assert!(links(dir, &principal(true, "full-access"), &here).is_ok());

        let refused = || Err(("capability_denied", "no".to_owned()));
        assert_eq!(
            unlink(dir, &json!({}), refused).unwrap_err().0,
            "invalid_params"
        );
        assert_eq!(
            unlink(dir, &json!({"environmentId":"peer"}), refused)
                .unwrap_err()
                .0,
            "capability_denied"
        );
        assert_eq!(
            unlink(dir, &json!({"environmentId":"peer"}), || Ok(())).unwrap(),
            json!({"environmentId":"peer","removed":true,"endedThere":false})
        );
        assert_eq!(
            unlink(dir, &json!({"environmentId":"peer"}), || Ok(())).unwrap(),
            json!({"environmentId":"peer","removed":false,"endedThere":false})
        );
        assert_eq!(links(dir, &local, &here).unwrap()["links"], json!([]));
    }
}
