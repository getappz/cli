//! Node's `RemoteDelegation`: a task whose child runs as a thread in a linked environment. The
//! parent keeps the task row, and a follower waits there and records the result here.

use super::super::thread_handoff;
use super::*;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

/// Remote tasks with a follower (`wait:`) or a stopper (`stop:`) running.
static FOLLOWING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Stops newly owed to finished tasks, with the stop's count, until their commit can be read.
static OWED: Mutex<Vec<(String, String, u64)>> = Mutex::new(Vec::new());
/// State directories already searched for stops owed to finished tasks by an earlier process.
static SEARCHED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

const WAIT_MS: u64 = 20_000;
const NO_REPLY: &str = "(The thread in the linked environment ended without a reply.)";

/// What `delegate_task` was asked for, already checked by the caller.
pub(super) struct Request<'a> {
    pub(super) target: &'a Value,
    pub(super) task_id: &'a str,
    pub(super) suffix: &'a str,
    pub(super) key: &'a str,
    pub(super) task: &'a str,
    pub(super) title: Option<&'a str>,
    pub(super) waiting: bool,
    pub(super) runtime: Option<&'a str>,
    pub(super) interaction: Option<&'a str>,
}

fn local_id(dir: &Path) -> Outcome<String> {
    Ok(fs::read_to_string(dir.join("environment-id"))
        .map_err(broken)?
        .trim()
        .to_owned())
}

/// A forwarded call's refusal, with the code the linked environment gave it.
fn refusal(error: String) -> Failure {
    let value: Value = serde_json::from_str(&error).unwrap_or(Value::Null);
    let code = crate::mcp_server::forward::code(value["code"].as_str().unwrap_or_default());
    (code, value["message"].as_str().map_or(error, str::to_owned))
}

/// Starts the task's thread in the linked environment and records the task here.
pub(super) fn delegate(
    dir: &Path,
    principal: &McpPrincipal,
    thread: &str,
    environment: &str,
    request: Request,
) -> Outcome<()> {
    let db = open(dir).map_err(broken)?;
    let Caller {
        record,
        run,
        run_record,
        ..
    } = caller(&db, &principal.session_id, thread).map_err(|(code, message)| match code {
        "parent_not_active" => (
            code,
            "Delegated tasks require an active run owned by this MCP provider session.".into(),
        ),
        _ => (code, message),
    })?;
    let target = request.target;
    let inherited = &record["modelSelection"];
    let forward = |tool: &str, args: &Value| {
        crate::mcp_server::forward::call(dir, principal, tool, environment, args).map_err(refusal)
    };
    let instance = match target["driverKind"].as_str() {
        None => target["providerInstanceId"]
            .as_str()
            .unwrap_or_else(|| text_of(inherited, "instanceId"))
            .to_owned(),
        Some(driver) => {
            let there = forward("orchestrator_capabilities", &json!({}))?;
            let providers = there["providers"].as_array().cloned().unwrap_or_default();
            if let Some(named) = target["providerInstanceId"].as_str() {
                if let Some(other) = providers
                    .iter()
                    .find(|p| p["providerInstanceId"] == named && p["driverKind"] != driver)
                {
                    return Err(invalid(format!(
                        "Provider instance {named} there uses driver {}, not {driver}.",
                        text_of(other, "driverKind")
                    )));
                }
                named.to_owned()
            } else {
                let able = |p: &&Value| p["driverKind"] == driver && p["canRunChildTask"] == true;
                providers
                    .iter()
                    .filter(able)
                    .find(|p| p["providerInstanceId"] == inherited["instanceId"])
                    .or_else(|| providers.iter().find(able))
                    .map(|p| text_of(p, "providerInstanceId").to_owned())
                    .ok_or_else(|| {
                        ("provider_unavailable", format!("No instance of driver {driver} there can run a child task. orchestrator_capabilities with this environmentId lists its providers."))
                    })?
            }
        }
    };
    let same_instance = inherited["instanceId"] == instance.as_str();
    let model = target["model"]
        .as_str()
        .or_else(|| inherited["model"].as_str().filter(|_| same_instance))
        .ok_or_else(|| {
            (
                "target_required",
                "Pass target.model from orchestrator_capabilities with this environmentId.".into(),
            )
        })?;
    let mut selection = json!({"instanceId":instance,"model":model});
    if !target["options"].is_null() {
        selection["options"] = target["options"].clone();
    } else if same_instance && inherited["model"] == model && !inherited["options"].is_null() {
        // Only full access may pick an agent's own mode there.
        let full = record["runtimeMode"] == "full-access"
            && db
                .query_row(
                    "SELECT access='full-access' FROM peer_environment_links WHERE environment_id=?1",
                    [environment],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false);
        selection["options"] = if full {
            inherited["options"].clone()
        } else {
            let provider = create_threads::snapshot(dir)
                .into_iter()
                .find(|p| p["instanceId"] == instance.as_str())
                .unwrap_or(Value::Null);
            create_threads::without_agent_mode_picks(&provider, &inherited["options"])
        };
    }
    let project = match target["projectId"].as_str() {
        Some(project) => project.to_owned(),
        None => remote_project(dir, &db, &record, environment)?,
    };
    let title = request.title.unwrap_or_else(|| text_of(&record, "title"));
    let mut args = json!({"projectId":project,"title":title,"modelSelection":selection,
        "message":request.task,"clientRequestId":format!("delegate:{thread}:{}", request.key),
        "delegatedFrom":{"environmentId":local_id(dir)?,"threadId":thread,"title":record["title"]}});
    if let Some(runtime) = request.runtime {
        args["runtimeMode"] = runtime.into();
    }
    if let Some(interaction) = request.interaction {
        args["interactionMode"] = interaction.into();
    }
    let launched = forward("t3_thread_launch", &args)?;
    let label: String = db
        .query_row(
            "SELECT label FROM peer_environment_links WHERE environment_id=?1",
            [environment],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| environment.to_owned());
    let mut remote = json!({"environmentId":environment,"threadId":launched["threadId"],"label":label,"title":title});
    if launched["runId"].is_string() {
        remote["runId"] = launched["runId"].clone();
    }
    drop(db);
    let recorded = record_task(
        dir,
        thread,
        &record,
        &run,
        &run_record,
        &request,
        &launched["modelSelection"],
        &remote,
    );
    if let Err(error) = recorded {
        // Nothing here follows a thread no task was recorded for, so stop it there.
        let _ = stop_there(dir, &record, &remote, "stop", None);
        eprintln!("remote delegation was not recorded: {error}");
        return Err((
            "orchestration_error",
            "Unable to record the delegated task.".into(),
        ));
    }
    publish_projection(thread);
    follow_open(dir).map_err(broken)
}

fn active(run: &&Value) -> bool {
    matches!(
        text_of(run, "status"),
        "preparing" | "starting" | "running" | "waiting"
    )
}

/// Node's `followUpOwnerRun`: the newest active run, else the one that ran last.
fn owner_run(runs: &[Value]) -> Option<&Value> {
    let ordinal = |run: &Value| run["ordinal"].as_i64();
    let executed = |run: &&Value| match text_of(run, "status") {
        "queued" => false,
        "cancelled" => !run["startedAt"].is_null(),
        _ => true,
    };
    runs.iter()
        .filter(active)
        .max_by_key(|run| ordinal(run))
        .or_else(|| {
            // Held queues can end out of ordinal order; an unfinished run counts as latest.
            runs.iter().filter(executed).max_by_key(|run| {
                let at = run["completedAt"].as_str();
                (at.is_none(), at, ordinal(run))
            })
        })
}

/// Node's `RemoteDelegation.followUp`: there the thread's parent is here, so a send that starts
/// or queues a run on a thread a finished task ran in makes that run a task of the caller's.
pub(crate) fn follow_up(
    dir: &Path,
    session: &str,
    environment: &str,
    args: &Value,
    mut sent: Value,
) -> std::result::Result<Value, String> {
    // A steer joins a run that is already some task's, or no one's.
    if !matches!(sent["delivery"].as_str(), Some("started" | "queued")) {
        return Ok(sent);
    }
    match record_follow_up(dir, session, environment, args, &sent) {
        Ok(Some(task_id)) => {
            sent["taskId"] = task_id.into();
            Ok(sent)
        }
        Ok(None) => Ok(sent),
        Err(error) => {
            eprintln!("remote follow-up was not recorded: {error}");
            let next = if args["clientRequestId"].is_string() {
                "send it again with the same clientRequestId to record it."
            } else {
                "read the thread for its answer instead of sending it again."
            };
            Err(json!({"code":"orchestration_error",
                "message":format!("The message was sent, but its task was not recorded; {next}")})
            .to_string())
        }
    }
}

/// The new task's id, when the send follows a finished task up.
fn record_follow_up(
    dir: &Path,
    session: &str,
    environment: &str,
    args: &Value,
    sent: &Value,
) -> Result<Option<String>> {
    let db = open(dir)?;
    let Some(caller) = crate::serve::scheduled_tasks::mcp::caller(&db, session)? else {
        return Ok(None);
    };
    let thread = text_of(&caller, "threadId");
    let there = text_of(sent, "threadId");
    let finished = rows(
        &db,
        "SELECT payload_json FROM orchestration_v2_projection_subagents
         WHERE thread_id=?1 ORDER BY rowid",
        [thread],
    )?
    .into_iter()
    .find(|task| {
        task["remoteChild"]["environmentId"] == environment
            && task["remoteChild"]["threadId"] == there
            && !task["result"].is_null()
    });
    let runs = rows(
        &db,
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id=?1",
        [thread],
    )?;
    let (Some(finished), Some(run_record), Some(record)) =
        (finished, owner_run(&runs), thread_record(&db, thread)?)
    else {
        return Ok(None);
    };
    if !finished["model"].is_string() || !run_record["rootNodeId"].is_string() {
        return Ok(None);
    }
    // The message id there is the send's, so a retry that reached the same send records once.
    let suffix = [
        "remote-followup",
        thread,
        environment,
        text_of(sent, "messageId"),
    ]
    .map(|part| part.replace(':', "%3A"))
    .join(":");
    let task_id = format!("node:delegated-task:{suffix}");
    if task_record(&db, thread, &task_id)?.is_none() {
        let run = text_of(run_record, "id");
        let mut remote = json!({"environmentId":environment,"threadId":there,
            "label":finished["remoteChild"]["label"]});
        if sent["runId"].is_string() {
            remote["runId"] = sent["runId"].clone();
        }
        let request = Request {
            target: &Value::Null,
            task_id: &task_id,
            suffix: &suffix,
            key: "",
            task: text_of(args, "message"),
            title: finished["title"].as_str(),
            waiting: false,
            runtime: None,
            interaction: None,
        };
        let selection =
            json!({"instanceId":finished["providerInstanceId"],"model":finished["model"]});
        drop(db);
        record_task(
            dir, thread, &record, run, run_record, &request, &selection, &remote,
        )?;
        publish_projection(thread);
    }
    follow_open(dir)?;
    Ok(Some(task_id))
}

/// The project there with this thread's repository.
fn remote_project(
    dir: &Path,
    db: &Connection,
    record: &Value,
    environment: &str,
) -> Outcome<String> {
    let key = thread_handoff::repository(db, record).ok_or((
        "target_required",
        "Pass target.projectId: this thread's project has no repository to match there.".to_owned(),
    ))?;
    let found = thread_handoff::inspect(dir, record, Some(&key), environment)?;
    if let Some(project) = found["projectId"].as_str() {
        return Ok(project.to_owned());
    }
    Err(invalid(match found["projectChoices"].as_array() {
        Some(several) => format!(
            "Several projects there have this repository: {}. Pass target.projectId.",
            several
                .iter()
                .map(|p| format!("{} ({})", text_of(p, "title"), text_of(p, "id")))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => format!(
            "No project there has this repository ({key}). Pass target.projectId; t3_project_list with this environmentId lists them. To bring the repository there, use t3_project_clone and then t3_project_create with this environmentId."
        ),
    }))
}

/// Node's parent run checks, made where the task is saved: the launch or send there took a while.
fn check_parent_run(db: &Connection, thread: &str, run: &str, remote: &Value) -> Result<()> {
    let follows_up = rows(
        db,
        "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE thread_id=?1",
        [thread],
    )?
    .iter()
    .any(|task| {
        !task["result"].is_null()
            && task["remoteChild"]["environmentId"] == remote["environmentId"]
            && task["remoteChild"]["threadId"] == remote["threadId"]
    });
    let runs = rows(
        db,
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id=?1",
        [thread],
    )?;
    // A follow-up to a finished task there binds as one to a child here does.
    let bound = if follows_up {
        owner_run(&runs).filter(|owner| owner["id"] == run)
    } else {
        runs.iter().filter(active).find(|owner| owner["id"] == run)
    };
    if bound.is_none() {
        return Err(format!("Parent run {run} is not active.").into());
    }
    let stopping: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_turn_items
         WHERE thread_id=?1 AND run_id=?2 AND type='run_interrupt_request'
           AND status<>'cancelled')",
        [thread, run],
        |row| row.get(0),
    )?;
    if stopping {
        return Err(format!("Parent run {run} is stopping.").into());
    }
    Ok(())
}

/// Node's `sharedThread`: another task here ran on that thread there since this one was
/// recorded, so a later run's answer may be its own.
fn shares_thread(dir: &Path, parent: &str, task: &Value) -> Result<bool> {
    let remote = &task["remoteChild"];
    Ok(open(dir)?.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_subagents
         WHERE thread_id=?1 AND json_extract(payload_json,'$.id')<>?2
           AND json_extract(payload_json,'$.remoteChild.environmentId')=?3
           AND json_extract(payload_json,'$.remoteChild.threadId')=?4
           AND (?5 IS NULL OR json_extract(payload_json,'$.completedAt') IS NULL
             OR julianday(json_extract(payload_json,'$.completedAt'))>julianday(?5)))",
        rusqlite::params![
            parent,
            text_of(task, "id"),
            text_of(remote, "environmentId"),
            text_of(remote, "threadId"),
            task["startedAt"].as_str(),
        ],
        |row| row.get(0),
    )?)
}

/// Node's `delegated_task.remote.request`: the task's rows on the parent.
#[allow(clippy::too_many_arguments)]
fn record_task(
    dir: &Path,
    thread: &str,
    record: &Value,
    run: &str,
    run_record: &Value,
    request: &Request,
    selection: &Value,
    remote: &Value,
) -> Result<()> {
    let at = now();
    let task_id = request.task_id;
    let mut db = open(dir)?;
    transact(&mut db, |tx| {
        check_parent_run(tx, thread, run, remote)?;
        let root = &run_record["rootNodeId"];
        save_node(
            tx,
            &json!({"id":task_id,"threadId":thread,"runId":run,"parentNodeId":root,"rootNodeId":root,
            "kind":"subagent","status":"running","countsForRun":false,"providerThreadId":null,"providerTurnId":null,
            "nativeItemRef":null,"runtimeRequestId":null,"checkpointScopeId":null,"startedAt":at,"completedAt":null}),
            &at,
        )?;
        save_task(
            tx,
            &json!({"id":task_id,"threadId":thread,"runId":run,"parentNodeId":root,"origin":"app_owned",
            "createdBy":"agent","driver":"remote","providerInstanceId":selection["instanceId"],"providerThreadId":null,
            "childThreadId":null,"remoteChild":remote,"nativeTaskRef":null,"prompt":request.task,"title":request.title,
            "model":selection["model"],"modelSelection":selection,
            "completionWake":if request.waiting { "settled_only" } else { "always" },
            "status":"running","result":null,"startedAt":at,"completedAt":null,"updatedAt":at}),
            &at,
        )?;
        let ordinal: i64 = tx.query_row(
            "SELECT count(*) FROM orchestration_v2_projection_subagents WHERE thread_id=?1",
            [thread],
            |row| row.get(0),
        )?;
        let item_ordinal: i64 = tx.query_row(
            "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
            [thread],
            |row| row.get(0),
        )?;
        let title = child_title(
            text_of(record, "title"),
            request.title,
            request.task,
            ordinal,
        );
        save_item(
            tx,
            &json!({"id":format!("turn-item:delegated-task:{}", request.suffix),"threadId":thread,"runId":run,
            "nodeId":task_id,"providerThreadId":run_record["providerThreadId"],"providerTurnId":null,
            "nativeItemRef":null,"parentItemId":null,"ordinal":item_ordinal,"status":"running",
            "title":request.title.unwrap_or(&title),"startedAt":at,"completedAt":null,"updatedAt":at,
            "type":"subagent","subagentId":task_id,"origin":"app_owned","driver":"remote",
            "providerInstanceId":selection["instanceId"],"childThreadId":null,"remoteChild":remote,
            "prompt":request.task,"result":null}),
            &at,
        )
    })
}

/// Starts a follower for each open remote task, and a stopper for each stop still owed there.
pub(super) fn follow_open(dir: &Path) -> Result<()> {
    let db = open(dir)?;
    let mut tasks = owed_finished(dir, &db)?;
    tasks.extend(rows(
        &db,
        "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE rowid IN (
             SELECT rowid FROM orchestration_v2_projection_subagents
             WHERE status IN ('idle','pending','running','waiting','cancelled','interrupted'))
           AND origin='app_owned' AND child_thread_id IS NULL
           AND json_type(payload_json,'$.remoteChild')='object'
           AND (status NOT IN ('cancelled','interrupted')
             OR json_extract(payload_json,'$.remoteChild.stoppedThere')=0)",
        [],
    )?);
    for task in tasks {
        let parent = text_of(&task, "threadId").to_owned();
        let id = text_of(&task, "id").to_owned();
        let stopping = terminal(text_of(&task, "status"));
        let key = format!("{}:{id}", if stopping { "stop" } else { "wait" });
        if !FOLLOWING.lock().unwrap().insert(key.clone()) {
            continue;
        }
        let dir = dir.to_owned();
        std::thread::spawn(move || {
            let mut wait = Duration::from_secs(1);
            // Anything but a final answer is retried: the other machine asleep, a dropped route.
            loop {
                let step = if stopping {
                    stop_owed(&dir, &parent, &id)
                } else {
                    follow_once(&dir, &parent, &id)
                };
                match step {
                    Ok(true) => break,
                    Ok(false) => wait = Duration::from_secs(1),
                    Err(error) => {
                        eprintln!("following delegated task {id}: {error}");
                        std::thread::sleep(wait);
                        wait = (wait * 2).min(Duration::from_secs(60));
                    }
                }
            }
            FOLLOWING.lock().unwrap().remove(&key);
        });
    }
    Ok(())
}

/// Finished tasks owed a stop, which the scan of unfinished ones leaves out: once those an
/// earlier process left, then each newly marked one.
fn owed_finished(dir: &Path, db: &Connection) -> Result<Vec<Value>> {
    let mut found = Vec::new();
    if SEARCHED.lock().unwrap().insert(dir.to_owned()) {
        found = rows(
            db,
            "SELECT payload_json FROM orchestration_v2_projection_subagents
             WHERE origin='app_owned' AND child_thread_id IS NULL AND status IN ('completed','failed')
               AND json_extract(payload_json,'$.remoteChild.stoppedThere')=0",
            [],
        )?;
    }
    let mut owed = OWED.lock().unwrap();
    let mut waiting = Vec::new();
    for (parent, id, count) in std::mem::take(&mut *owed) {
        match task_record(db, &parent, &id)? {
            Some(task) if task["remoteChild"]["stopCount"].as_u64() >= Some(count) => {
                if task["remoteChild"]["stoppedThere"] == false {
                    found.push(task);
                }
            }
            _ => waiting.push((parent, id, count)),
        }
    }
    *owed = waiting;
    Ok(found)
}

/// The parent's record and the task, while the task is still open.
fn open_task(dir: &Path, parent: &str, id: &str) -> Result<Option<(Value, Value)>> {
    let db = open(dir)?;
    let task = task_record(&db, parent, id)?.filter(|task| !terminal(text_of(task, "status")));
    Ok(match (thread_record(&db, parent)?, task) {
        (Some(thread), Some(task)) => Some((thread, task)),
        _ => None,
    })
}

/// Refusals that following again cannot change.
fn is_final(dir: &Path, code: &str, environment: &str) -> Result<bool> {
    if matches!(
        code,
        "capability_denied" | "thread_not_found" | "run_not_found"
    ) {
        return Ok(true);
    }
    Ok(code == "invalid_request"
        && !open(dir)?.query_row(
            "SELECT EXISTS(SELECT 1 FROM peer_environment_links WHERE environment_id=?1)",
            [environment],
            |row| row.get::<_, bool>(0),
        )?)
}

/// One wait on the task's thread there; true once there is nothing left to follow.
fn follow_once(dir: &Path, parent: &str, id: &str) -> Result<bool> {
    let Some((thread, task)) = open_task(dir, parent, id)? else {
        return Ok(true);
    };
    let remote = &task["remoteChild"];
    let environment = text_of(remote, "environmentId");
    let waited = (|| {
        let mut args = json!({"threadId":remote["threadId"],"timeoutMs":WAIT_MS,
            "untilDelegatedWorkSettled":true});
        if remote["runId"].is_string() {
            args["runId"] = remote["runId"].clone();
        }
        let waited = thread_handoff::ask(dir, &thread, environment, "t3_thread_wait", args)?;
        if waited["timedOut"] == true {
            return Ok(None);
        }
        if waited["runId"].is_string() && !terminal(text_of(&waited, "status")) {
            std::thread::sleep(Duration::from_secs(1));
            return Ok(None);
        }
        // A later run's answer there may be another open follow-up's, or its restart, which no
        // run id here names. Then this task's answer is the run it waited on.
        let later = &waited["resultRun"];
        let result = if later.is_object()
            && (later["runId"] == waited["runId"]
                || !shares_thread(dir, parent, &task).map_err(broken)?)
        {
            later
        } else {
            &waited
        };
        let run = result["runId"].as_str().map(str::to_owned);
        let status = result["status"].as_str().unwrap_or_default().to_owned();
        let (reply, executed) =
            last_reply(dir, &thread, remote, run.as_deref(), status == "failed")?;
        let (status, text) = match (run, reply) {
            (None, None) => (
                "failed",
                "The thread in the linked environment has no run to follow.".to_owned(),
            ),
            (None, Some(text)) => ("completed", text),
            (Some(_), reply) => (
                match status.as_str() {
                    "completed" => "completed",
                    "failed" => "failed",
                    "interrupted" => "interrupted",
                    _ => "cancelled",
                },
                reply.unwrap_or_else(|| NO_REPLY.to_owned()),
            ),
        };
        Ok(Some((status, text, executed)))
    })();
    match waited {
        Ok(None) => Ok(false),
        Ok(Some((status, text, executed))) => {
            complete(dir, parent, id, status, &text, executed.as_deref())?;
            Ok(true)
        }
        Err((code, message)) if is_final(dir, code, environment)? => {
            complete(dir, parent, id, "failed", &message, None)?;
            Ok(true)
        }
        Err((_, message)) => Err(message.into()),
    }
}

/// The last reply `run` gave there, read whole however long it is. A failed run prefers its error.
fn last_reply(
    dir: &Path,
    thread: &Value,
    remote: &Value,
    run: Option<&str>,
    failed: bool,
) -> std::result::Result<(Option<String>, Option<String>), Failure> {
    let environment = text_of(remote, "environmentId");
    let read = |mut args: Value| {
        args["threadId"] = remote["threadId"].clone();
        args["maxCharsPerItem"] = 20_000.into();
        thread_handoff::ask(dir, thread, environment, "t3_thread_read", args)
    };
    let (mut reply, mut error) = (None, None);
    // The run there, for the model its provider reported running.
    let mut recorded = Value::Null;
    let mut after = 0;
    loop {
        let page = read(json!({"view":if failed { "activity" } else { "messages" },
            "limit":100,"runLimit":50,"afterPosition":after}))?;
        if recorded.is_null()
            && let Some(found) = page["recentRuns"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| run.is_some_and(|run| r["runId"] == run))
        {
            recorded = found.clone();
        }
        for item in page["items"].as_array().into_iter().flatten() {
            if run.is_some_and(|run| item["runId"] != run) {
                continue;
            }
            match item["type"].as_str() {
                Some("assistant_message") => reply = Some(item.clone()),
                Some("error") if failed => error = Some(item.clone()),
                _ => {}
            }
        }
        match page["nextPosition"].as_u64() {
            Some(next) if page["hasMore"] == true && next > after => after = next,
            _ => break,
        }
    }
    let Some(item) = error.or(reply) else {
        return Ok((None, executed_model(&recorded)));
    };
    let mut text = text_of(&item, "text").to_owned();
    let mut offset = item["nextTextOffset"]
        .as_u64()
        .filter(|_| item["textTruncated"] == true);
    while let Some(at) = offset {
        let page = read(json!({"itemId":item["itemId"],"textOffset":at}))?;
        let part = &page["items"][0];
        text.push_str(text_of(part, "text"));
        offset = part["nextTextOffset"]
            .as_u64()
            .filter(|next| part["textTruncated"] == true && *next > at);
    }
    Ok((
        Some(with_model_note(text, &recorded)),
        executed_model(&recorded),
    ))
}

fn executed_model(run: &Value) -> Option<String> {
    run["executedModel"].as_str().map(str::to_owned)
}

/// Node's `withExecutedModelNote`.
fn with_model_note(text: String, run: &Value) -> String {
    match (run["model"].as_str(), run["executedModel"].as_str()) {
        (Some(model), Some(executed)) if model != executed => format!(
            "Requested model {model}; the provider reported running {executed}.

{text}"
        ),
        _ => text,
    }
}

fn stop_there(
    dir: &Path,
    thread: &Value,
    remote: &Value,
    key: &str,
    reason: Option<&str>,
) -> std::result::Result<Value, Failure> {
    let mut args = json!({"threadId":remote["threadId"],"stop":true,
        "clientRequestId":format!("{key}:{}", text_of(remote, "threadId"))});
    if let Some(reason) = reason {
        args["reason"] = reason.into();
    }
    thread_handoff::ask(
        dir,
        thread,
        text_of(remote, "environmentId"),
        "t3_thread_interrupt",
        args,
    )
}

/// The parent's record and the task, while its thread there is still owed a stop.
fn owed_stop(dir: &Path, parent: &str, id: &str) -> Result<Option<(Value, Value)>> {
    let db = open(dir)?;
    let task = task_record(&db, parent, id)?
        .filter(|task| task["remoteChild"]["stoppedThere"] == false)
        .filter(|task| terminal(text_of(task, "status")));
    Ok(match (thread_record(&db, parent)?, task) {
        (Some(thread), Some(task)) => Some((thread, task)),
        _ => None,
    })
}

/// Stops the task there. A follow-up whose run there is still queued shares the thread with other
/// runs, so only that run is cancelled; anything else is stopped as `stop_there` does.
fn stop_task_there(
    dir: &Path,
    thread: &Value,
    remote: &Value,
    key: &str,
    reason: Option<&str>,
) -> std::result::Result<Value, Failure> {
    let environment = text_of(remote, "environmentId");
    let queued = remote["runId"].is_string()
        && thread_handoff::ask(
            dir,
            thread,
            environment,
            "t3_thread_read",
            json!({"threadId":remote["threadId"],"limit":1,"runLimit":50}),
        )
        .is_ok_and(|read| {
            read["recentRuns"].as_array().is_some_and(|runs| {
                runs.iter()
                    .any(|run| run["runId"] == remote["runId"] && run["status"] == "queued")
            })
        });
    if !queued {
        return stop_there(dir, thread, remote, key, reason);
    }
    let mut args = json!({"threadId":remote["threadId"],"runId":remote["runId"],
        "clientRequestId":format!("{key}:{}", text_of(remote, "threadId"))});
    if let Some(reason) = reason {
        args["reason"] = reason.into();
    }
    thread_handoff::ask(dir, thread, environment, "t3_thread_interrupt", args)
}

/// Stops the thread there of a task already ended here; true once none is owed. A link that
/// cannot be used again owes none.
fn stop_owed(dir: &Path, parent: &str, id: &str) -> Result<bool> {
    let Some((thread, task)) = owed_stop(dir, parent, id)? else {
        return Ok(true);
    };
    let remote = &task["remoteChild"];
    // Each Stop here is its own request there, or the other side takes it for a resend. Named
    // for its run too: a follow-up task shares the thread there and counts its own stops.
    let count = remote["stopCount"].as_u64().map_or_else(|| "stop".into(), |n| format!("stop-{n}"));
    let key = match remote["runId"].as_str() {
        Some(run) => format!("{count}:{run}"),
        None => count,
    };
    if let Err((code, message)) = stop_task_there(dir, &thread, remote, &key, None) {
        if !is_final(dir, code, text_of(remote, "environmentId"))? {
            return Err(message.into());
        }
        eprintln!("stopping delegated task {id}: {message}");
    }
    record_stop(dir, parent, id, &remote["stopCount"], None)?;
    // A Stop that landed while this one was on its way is still owed.
    Ok(owed_stop(dir, parent, id)?.is_none())
}

/// Node's `RemoteDelegation.cancel` once the task is cancelled here: one try to stop it there
/// now, saying so if that did not get there. A task that had `finished` keeps its result
/// whether or not the stop gets there, but its thread there may run follow-up work.
pub(super) fn cancel(
    dir: &Path,
    parent: &str,
    id: &str,
    reason: Option<&str>,
    finished: bool,
) -> Result<()> {
    if finished {
        let db = open(dir)?;
        let (Some(thread), Some(task)) =
            (thread_record(&db, parent)?, task_record(&db, parent, id)?)
        else {
            return Ok(());
        };
        drop(db);
        let remote = &task["remoteChild"];
        // A later cancel stops what started there since.
        let key = format!("cancel:{id}:{}", uuid::Uuid::new_v4());
        stop_there(dir, &thread, remote, &key, reason).map_err(|(_, message)| message)?;
        return record_stop(dir, parent, id, &remote["stopCount"], None);
    }
    let Some((thread, task)) = owed_stop(dir, parent, id)? else {
        return Ok(());
    };
    let remote = &task["remoteChild"];
    let failed = stop_task_there(dir, &thread, remote, &format!("cancel:{id}"), reason)
        .err()
        .map(|(_, message)| message);
    record_stop(dir, parent, id, &remote["stopCount"], failed.as_deref())
}

/// Records that the stop got there, or with `failed` that the task may still run there.
fn record_stop(
    dir: &Path,
    parent: &str,
    id: &str,
    sent: &Value,
    failed: Option<&str>,
) -> Result<()> {
    let at = now();
    let mut db = open(dir)?;
    transact(&mut db, |tx| {
        // The stopper may have got there while this try failed.
        let Some(mut task) = task_record(tx, parent, id)?
            .filter(|task| task["remoteChild"]["stoppedThere"] == false)
        else {
            return Ok(());
        };
        task["updatedAt"] = at.clone().into();
        let Some(error) = failed else {
            if task["remoteChild"]["stopCount"] != *sent {
                return Ok(());
            }
            task["remoteChild"]["stoppedThere"] = true.into();
            return save_task(tx, &task, &at);
        };
        task["result"] = format!(
            "{} It could not be stopped in {} and may still run there: {error}",
            text_of(&task, "result"),
            text_of(&task["remoteChild"], "label"),
        )
        .into();
        save_task(tx, &task, &at)?;
        finish_rows(tx, &task, &at)
    })?;
    publish_projection(parent);
    Ok(())
}

/// Completes the task here with how its thread there ended. The first result stands.
fn complete(
    dir: &Path,
    parent: &str,
    id: &str,
    status: &str,
    result: &str,
    executed: Option<&str>,
) -> Result<()> {
    let at = now();
    let mut db = open(dir)?;
    transact(&mut db, |tx| {
        let Some(mut task) =
            task_record(tx, parent, id)?.filter(|task| !terminal(text_of(task, "status")))
        else {
            return Ok(());
        };
        if let Some(executed) = executed {
            task["executedModel"] = executed.into();
        }
        end_task(tx, &mut task, status, result, true, &at)
    })?;
    publish_projection(parent);
    worker::notify();
    worker::notify_settled();
    Ok(())
}

/// Writes how an open task ended, with its node and timeline item.
fn end_task(
    tx: &Transaction,
    task: &mut Value,
    status: &str,
    result: &str,
    stopped_there: bool,
    at: &str,
) -> Result<()> {
    let record =
        thread_record(tx, text_of(task, "threadId"))?.ok_or("The parent thread is gone")?;
    task["status"] = status.into();
    task["result"] = result.into();
    task["completedAt"] = at.into();
    task["updatedAt"] = at.into();
    task["remoteChild"]["stoppedThere"] = stopped_there.into();
    let delivered = matches!(
        task["completionDelivery"]["state"].as_str(),
        Some("acknowledged" | "delivered" | "disposed")
    );
    if !delivered {
        let gone = !record["archivedAt"].is_null() || !record["deletedAt"].is_null();
        let state = if gone { "disposed" } else { "pending" };
        task["completionDelivery"] = json!({"state":state,"observedByRunId":null});
    }
    save_task(tx, task, at)?;
    finish_rows(tx, task, at)
}

/// Ends a task here before its thread there. The result stands at once, whether or not the other
/// machine can be reached, and the stop stays owed until it gets there.
pub(super) fn end_here(
    tx: &Transaction,
    task: &mut Value,
    status: &str,
    result: &str,
    at: &str,
) -> Result<()> {
    end_task(tx, task, status, result, false, at)
}

/// A Stop on `thread` also stops the tasks it has running in linked environments. A finished
/// task keeps its result, but its thread there may run follow-up work, so it is owed a stop too.
pub(in crate::provider_jobs) fn stop_all(
    tx: &Transaction,
    thread: &str,
    reason: Option<&str>,
    at: &str,
) -> Result<()> {
    let result = match reason {
        Some(reason) => format!("Stopped with its parent: {reason}"),
        None => "Stopped with its parent.".to_owned(),
    };
    for mut task in rows(
        tx,
        "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE thread_id=?1
         AND origin='app_owned' AND child_thread_id IS NULL
         AND status NOT IN ('idle','pending','running','waiting')
         AND json_type(payload_json,'$.remoteChild')='object'",
        [thread],
    )? {
        let count = task["remoteChild"]["stopCount"].as_u64().unwrap_or(0) + 1;
        task["remoteChild"]["stopCount"] = count.into();
        task["remoteChild"]["stoppedThere"] = false.into();
        task["updatedAt"] = at.into();
        save_task(tx, &task, at)?;
        let id = text_of(&task, "id").to_owned();
        OWED.lock().unwrap().push((thread.to_owned(), id, count));
    }
    for mut task in rows(
        tx,
        "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE thread_id=?1
         AND origin='app_owned' AND child_thread_id IS NULL
         AND status IN ('idle','pending','running','waiting')
         AND json_type(payload_json,'$.remoteChild')='object'",
        [thread],
    )? {
        end_here(tx, &mut task, "interrupted", &result, at)?;
    }
    Ok(())
}

/// Node's `readRemoteTask`, from the row here: the follower records the result.
pub(super) fn read(task: &Value, timed_out: bool) -> Value {
    let remote = &task["remoteChild"];
    let done = terminal(text_of(task, "status"));
    let status = if done {
        text_of(task, "status")
    } else {
        "running"
    };
    let title = text_of(remote, "title").replace(['[', ']', '\\', '\r', '\n'], " ");
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let href = format!(
        "t3-thread://v2/{}/{}",
        text_of(remote, "environmentId"),
        text_of(remote, "threadId")
    );
    // Node links a thread it has no title for, as after a follow-up, as an autolink.
    let link = if title.is_empty() {
        format!("<{href}>")
    } else {
        format!("[{title}]({href})")
    };
    let mut result = json!({"taskId":task["id"],"childThreadId":null,"remoteChild":remote,
        "link":link,
        "childRunId":null,"childNodeId":task["id"],"status":status,
        "workState":if done { "result_available" } else { "working" },"hasPendingChildRuns":false,
        "providerInstanceId":task["providerInstanceId"],"model":task["model"],"executedModel":task["executedModel"],
        "options":task["modelSelection"].get("options").cloned().unwrap_or_else(|| json!([])),
        "summary":task["result"],"resultContextTransferId":null,"latestTerminalRunId":null,
        "latestTerminalStatus":if done { Value::from(status) } else { Value::Null },
        "latestTerminalSummary":if done { task["result"].clone() } else { Value::Null },
        "latestTerminalResultContextTransferId":null,"hasPendingQuestion":false,"pendingApproval":null,
        "waitTimedOut":timed_out});
    if !done && task["completionDelivery"]["state"] != "disposed" {
        result["next"] = NEXT.into();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_says_which_model_ran_only_when_it_differs() {
        let note = |run: Value| with_model_note("done".into(), &run);
        assert_eq!(
            note(json!({"model":"a","executedModel":"b"})),
            "Requested model a; the provider reported running b.

done"
        );
        assert_eq!(note(json!({"model":"a","executedModel":"a"})), "done");
        assert_eq!(note(Value::Null), "done");
    }

    #[test]
    fn a_remote_task_needs_its_parent_run_going_and_knows_a_shared_thread() {
        let dir = tempfile::tempdir().unwrap();
        let db = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_runs(thread_id TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_subagents(thread_id TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_turn_items(
                 thread_id TEXT, run_id TEXT, type TEXT, status TEXT);",
        )
        .unwrap();
        let add = |table: &str, payload: Value| {
            db.execute(
                &format!("INSERT INTO {table} VALUES ('parent',?1)"),
                [payload.to_string()],
            )
            .unwrap();
        };
        let there = json!({"environmentId":"env","threadId":"there"});
        let refused = |run| {
            check_parent_run(&db, "parent", run, &there)
                .err()
                .map(|error| error.to_string())
        };
        add(
            "orchestration_v2_projection_runs",
            json!({"id":"done","ordinal":1,"status":"completed","completedAt":"2026-01-01T00:00:01.000Z"}),
        );
        assert_eq!(refused("done").unwrap(), "Parent run done is not active.");

        // Only a follow-up may bind to the run that ended last.
        let other = json!({"id":"other","remoteChild":there,"result":"ok",
            "completedAt":"2026-01-01T00:00:02.000Z"});
        add("orchestration_v2_projection_subagents", other);
        assert_eq!(refused("done"), None);

        db.execute(
            "INSERT INTO orchestration_v2_projection_turn_items
             VALUES ('parent','done','run_interrupt_request','completed')",
            [],
        )
        .unwrap();
        assert_eq!(refused("done").unwrap(), "Parent run done is stopping.");

        let shared = |started: &str| {
            let task = json!({"id":"mine","remoteChild":there,"startedAt":started});
            shares_thread(dir.path(), "parent", &task).unwrap()
        };
        assert!(shared("2026-01-01T00:00:01.000Z"));
        // One that settled before this was recorded ran before it there.
        assert!(!shared("2026-01-01T00:00:03.000Z"));
    }
}
