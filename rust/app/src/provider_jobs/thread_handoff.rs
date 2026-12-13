//! The sending side of Node's `ThreadHandoff`: where a thread can move, and the card with which
//! its agent asks to be moved. A linked environment answers over the same tool calls Node makes.
use super::*;
use crate::mcp_server::forward::decode;
use crate::serve::auth::McpPrincipal;

pub(super) mod arrival;
pub(crate) mod departure;

type Failure = (&'static str, String);

const STILL_FENCED: &str = "This thread arrived over a limited link. Its user here makes it a normal thread before it can move on.";
const CHOOSE_PROJECT: &str = "Choose the destination project for this thread.";

fn handoff_error(reason: &str, message: impl Into<String>) -> Value {
    json!({"_tag":"ThreadHandoffError","reason":reason,"message":message.into()})
}

fn thread_payload(db: &Connection, id: &str) -> Result<Option<Value>> {
    db.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [id],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|raw| Ok(serde_json::from_str(&raw)?))
    .transpose()
}

/// Node's `linkOriginIsFenced`: moving on over a broader link would shed the limit a thread
/// arrived with.
fn fenced(thread: &Value) -> bool {
    let origin = &thread["linkOrigin"];
    !origin.is_null() && origin["access"] != "full-access" && origin["adopted"] != true
}

/// One tool call in the linked environment as the thread's agent, under the thread's modes.
pub(super) fn ask(
    dir: &Path,
    thread: &Value,
    environment: &str,
    tool: &str,
    args: Value,
) -> std::result::Result<Value, Failure> {
    let plan = if thread["interactionMode"] == "plan" {
        "plan"
    } else {
        "default"
    };
    let limit = format!(
        "{}/{plan}",
        thread["runtimeMode"]
            .as_str()
            .unwrap_or("approval-required")
    );
    crate::environment_cli::peer_tool(dir, environment, tool, &args, &limit, None, |_, _| Ok(()))
        .and_then(decode)
}

/// Node's `inspectRemoteProject`: the one project there with this thread's repository.
pub(super) fn inspect(
    dir: &Path,
    thread: &Value,
    repository: Option<&str>,
    environment: &str,
) -> std::result::Result<Value, Failure> {
    let Some(key) = repository else {
        return Ok(
            json!({"projectId":null,"projectSelectionRequired":true,"reason":CHOOSE_PROJECT}),
        );
    };
    let mut matches: Vec<Value> = Vec::new();
    let mut cursor = Some(0);
    while let Some(at) = cursor {
        let page = ask(
            dir,
            thread,
            environment,
            "t3_project_list",
            json!({"limit":100,"cursor":at}),
        )?;
        for project in page["projects"].as_array().into_iter().flatten() {
            if project["repositoryIdentity"]["canonicalKey"] == key
                && !matches.iter().any(|found| found["id"] == project["id"])
            {
                matches.push(json!({"id":project["id"],"title":project["title"],
                    "workspaceRoot":project["workspaceRoot"]}));
            }
        }
        cursor = page["nextCursor"].as_u64().filter(|next| *next > at);
    }
    if matches.len() == 1 {
        return Ok(json!({"projectId":matches[0]["id"],"reason":null}));
    }
    let reason = if matches.is_empty() {
        format!("No project there has this repository ({key}). Add it there first.")
    } else {
        format!(
            "Several projects there have this repository; pick one: {}.",
            matches
                .iter()
                .filter_map(|project| project["title"].as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let mut answer = json!({"projectId":null,"projectSelectionRequired":true,"reason":reason});
    if matches.len() > 1 {
        answer["projectChoices"] = matches.into();
    }
    Ok(answer)
}

/// The repository of the thread's project, which the project there must share.
pub(super) fn repository(db: &Connection, thread: &Value) -> Option<String> {
    let root: String = db
        .query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id=?1",
            [thread["projectId"].as_str()?],
            |row| row.get(0),
        )
        .ok()?;
    let identity = crate::serve::repository_identity(Path::new(&root))?;
    identity["canonicalKey"].as_str().map(str::to_owned)
}

/// Node's `threadHandoff.options`.
pub(crate) fn options(dir: &Path, payload: &Value) -> Option<std::result::Result<Value, Value>> {
    let id = payload["threadId"].as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let run = || -> std::result::Result<Value, Value> {
        let unreadable = |e: String| handoff_error("failed", e);
        let db = open(dir).map_err(|e| unreadable(e.to_string()))?;
        let thread = thread_payload(&db, id)
            .map_err(|e| unreadable(e.to_string()))?
            .ok_or_else(|| handoff_error("not_found", "The thread was not found."))?;
        let listed = match crate::environment_cli::rpc::list(dir) {
            Some(Ok(listed)) => listed,
            Some(Err(error)) => {
                return Err(unreadable(
                    error["message"].as_str().unwrap_or_default().to_owned(),
                ));
            }
            None => return Err(unreadable("The links could not be read.".into())),
        };
        let repository = repository(&db, &thread);
        let links = listed["links"].as_array().cloned().unwrap_or_default();
        let option = |link: &Value| {
            let environment = link["environmentId"].as_str().unwrap_or_default();
            let mut option = json!({"environmentId":environment,"label":link["label"]});
            let blocked = match link["status"].as_str() {
                Some("expired") => Some("The link expired."),
                Some("reachable") if link["access"] == "read-only" => {
                    Some("This link is read-only, so nothing can be moved over it.")
                }
                Some("reachable") => None,
                _ => Some("Not answering right now."),
            };
            let answer = match blocked {
                Some(reason) => json!({"projectId":null,"reason":reason}),
                None => inspect(dir, &thread, repository.as_deref(), environment)
                    .unwrap_or_else(|(_, reason)| json!({"projectId":null,"reason":reason})),
            };
            for (key, value) in answer.as_object().into_iter().flatten() {
                option[key] = value.clone();
            }
            option
        };
        // Four machines at a time, as Node asks them.
        let mut options = Vec::new();
        for batch in links.chunks(4) {
            std::thread::scope(|scope| {
                let asked: Vec<_> = batch
                    .iter()
                    .map(|link| scope.spawn(|| option(link)))
                    .collect();
                options.extend(asked.into_iter().filter_map(|answer| answer.join().ok()));
            });
        }
        Ok(json!({"options":options}))
    };
    Some(run())
}

/// The requests of a thread still waiting for its user.
fn pending_cards(db: &Connection, thread: &str) -> Result<Vec<(Value, String)>> {
    let mut read = db.prepare(
        "SELECT payload_json,run_id FROM orchestration_v2_projection_turn_items
         WHERE thread_id=?1 AND type='handoff_request' AND run_id IS NOT NULL AND node_id IS NOT NULL",
    )?;
    let rows: Vec<(String, String)> = read
        .query_map([thread], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut cards = Vec::new();
    for (raw, run) in rows {
        let card: Value = serde_json::from_str(&raw)?;
        if card["handoffStatus"] == "pending" {
            cards.push((card, run));
        }
    }
    Ok(cards)
}

fn save_card(tx: &Transaction, thread: &str, run: &str, card: &Value, at: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items
         (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,'handoff_request',?6,?7,?8)
         ON CONFLICT(turn_item_id) DO UPDATE SET status=excluded.status,updated_at=excluded.updated_at,
           payload_json=excluded.payload_json",
        params![
            card["id"].as_str(),
            thread,
            run,
            card["nodeId"].as_str(),
            card["ordinal"].as_i64(),
            card["status"].as_str(),
            at,
            card.to_string()
        ],
    )?;
    projection::event(tx, thread, Some(run), "turn-item.updated", card, at)?;
    Ok(())
}

/// A request that a newer one, or a move by other means, replaces.
fn close_requests(tx: &Transaction, thread: &str, at: &str) -> Result<()> {
    for (mut card, run) in pending_cards(tx, thread)? {
        card["handoffStatus"] = "cancelled".into();
        card["status"] = "cancelled".into();
        card["completedAt"] = at.into();
        card["updatedAt"] = at.into();
        save_card(tx, thread, &run, &card, at)?;
    }
    Ok(())
}

/// MCP `t3_thread_handoff`: a card in the caller's thread asking its user to move it. Nothing
/// moves until a client answers with `threadHandoff.start`.
pub(crate) fn propose(
    dir: &Path,
    principal: &McpPrincipal,
    args: &Value,
) -> std::result::Result<Value, Failure> {
    let field = |key: &str, max: usize| match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty() && text.encode_utf16().count() <= max)
            .map(Some)
            .ok_or(("invalid_params", format!("Invalid {key}."))),
    };
    let environment = field("environmentId", usize::MAX)?;
    let project = field("projectId", usize::MAX)?;
    let prompt = field("continuationPrompt", 120_000)?;
    if !principal
        .scopes
        .iter()
        .any(|s| s == "orchestration:operate")
    {
        return Err((
            "capability_denied",
            crate::mcp_server::READ_ONLY_ATTACHMENT.into(),
        ));
    }
    let refused = |message: &str| ("invalid_request", message.to_owned());
    let broken =
        |e: Box<dyn std::error::Error + Send + Sync>| ("orchestration_error", e.to_string());
    let mut db = open(dir).map_err(broken)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| broken(e.into()))?;
    let (caller, instance): (String, Option<String>) = tx
        .query_row(
            "SELECT s.thread_id,json_extract(r.payload_json,'$.providerInstanceId')
             FROM native_agent_mcp_sessions s
             JOIN orchestration_v2_projection_runs r ON r.run_id=s.run_id
             WHERE s.session_id=?1",
            [&principal.session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| broken(e.into()))?
        .ok_or_else(|| refused("Only an agent running in a T3 thread can ask to move it."))?;
    let thread = thread_payload(&tx, &caller)
        .map_err(broken)?
        .ok_or(("thread_not_found", "The thread was not found.".to_owned()))?;
    if !thread["archivedAt"].is_null() {
        return Err(refused("Unarchive the thread to move it."));
    }
    if fenced(&thread) {
        return Err(refused(STILL_FENCED));
    }
    if let Some(state @ ("pending" | "departing" | "departed")) =
        thread["handoff"]["state"].as_str()
    {
        return Err(refused(&format!("This thread's move is already {state}.")));
    }
    // The card belongs to the turn that asks, as a link or secret request does.
    let run: Option<String> = tx
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_runs
             WHERE thread_id=?1 AND status IN ('preparing','starting','running','waiting')
             ORDER BY ordinal DESC LIMIT 1",
            [&caller],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| broken(e.into()))?;
    let run: Option<Value> = run.and_then(|raw| serde_json::from_str(&raw).ok());
    let Some(run) = run.filter(|run| {
        run["rootNodeId"].is_string() && run["providerInstanceId"].as_str() == instance.as_deref()
    }) else {
        return Err(refused(
            "Asking to move a thread requires an active run of that thread's own agent.",
        ));
    };
    let label: Option<String> = match environment {
        Some(environment) => tx
            .query_row(
                "SELECT label FROM peer_environment_links WHERE environment_id=?1",
                [environment],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| broken(e.into()))?,
        None => None,
    };
    let at = now();
    let record = || -> Result<()> {
        close_requests(&tx, &caller, &at)?;
        let ordinal: i64 = tx.query_row(
            "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
            [&caller],
            |row| row.get(0),
        )?;
        let mut card = json!({
            "id": format!("turn-item:handoff-request:{}", super::id().replace('-', "")),
            "threadId": caller, "runId": run["id"], "nodeId": run["rootNodeId"],
            "providerThreadId": run["providerThreadId"], "providerTurnId": null,
            "nativeItemRef": null, "parentItemId": null, "ordinal": ordinal,
            "status": "waiting", "title": "Move this thread",
            "startedAt": at, "completedAt": null, "updatedAt": at,
            "type": "handoff_request", "handoffStatus": "pending",
        });
        // A project the agent named holds only for the machine it suggested.
        for (key, value) in [
            ("environmentId", environment),
            ("label", label.as_deref()),
            ("projectId", environment.and(project)),
            ("continuationPrompt", prompt),
        ] {
            if let Some(value) = value {
                card[key] = value.into();
            }
        }
        save_card(
            &tx,
            &caller,
            run["id"].as_str().unwrap_or_default(),
            &card,
            &at,
        )
    };
    record().map_err(broken)?;
    tx.commit().map_err(|e| broken(e.into()))?;
    publish_projection(&caller);
    Ok(json!({
        "state": "proposed",
        "environmentId": environment,
        "label": label,
        "message": format!(
            "The user was asked to confirm the move{} in a card. End your turn: the thread moves if they accept and stays here if they decline. Do not ask again.",
            label.as_ref().map(|label| format!(" to {label}")).unwrap_or_default()
        ),
    }))
}
