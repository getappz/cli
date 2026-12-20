use crate::{
    model_router::Tier,
    provider_run::{self, Provider, Turn},
    serve::{attachments::{ClaimedAttachments, provider_inputs}, auth::McpPrincipal, usage},
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
mod acp_import;
pub(crate) use acp_import::{create_imported_thread, native_history_pending, write_native_history};
pub(crate) mod catalog;
mod control;
pub(crate) mod interactive;
mod checkpoint;
pub(crate) mod checkpoint_diff;
mod citations;
mod context;
mod capabilities;
pub(crate) use capabilities::orchestrator_capabilities;
mod create_threads;
mod delegation;
pub(crate) use create_threads::create_threads;
pub(crate) use delegation::{delegate_task, remote::follow_up, task_cancel, task_status};
pub(crate) mod thread_handoff;
pub(crate) mod thread_import;
pub(crate) use thread_import::thread_import;
mod edit;
mod fork;
pub(crate) mod guest_share;
mod handoff;
mod idle_compaction;
pub(crate) mod interrupt;
pub(crate) mod issue_links;
mod lean_ctx;
pub(crate) mod managed;
mod merge_back;
pub(crate) mod organize;
mod projection;
mod pull_request_commands;
mod pull_request_watch;
mod pull_request_watch_reactor;
pub(crate) mod pull_request_links;
pub(crate) mod pull_request_sync;
pub(crate) mod review_guide;
mod run_output;
pub(crate) use run_output::submit_output;
pub(crate) mod approvals;
mod provider_turn;
mod native_subagent;
mod queue_steer;
pub(crate) use queue_steer::{reorders_only, unpark};
pub(crate) mod send_attachments;
pub(crate) mod settlement;
mod setup_script;
pub(crate) mod stop_workflow;
mod title;
pub(crate) use title::write_source_control_text;
mod visit;
mod worker;
pub(crate) use worker::active_turn_count;
pub(crate) mod workflow;
pub(crate) use managed::ExecutionPolicy;

pub(crate) fn catalog(dir: &Path, checked_at: &str) -> Vec<Value> {
    catalog::load(dir, checked_at)
}
pub(crate) use catalog::{
    ClaudeModel, Instance, MODEL_MANIFEST, claude_catalog, claude_models_for, claude_reported_slug, custom_models,
    instance_config, instances, valid_instance_id, with_custom_models,
};
mod launch_worktree;
mod workspace_move;
pub(crate) use launch_worktree::add_repository;
pub(crate) use workspace_move::{WorkspaceMove, checkpoint_pending, move_workspace};
pub(crate) mod link_request;
pub(crate) mod secret_request;
mod worktree_freshness;
mod worktree_restore;
pub(crate) mod delete;
pub(crate) use worktree_restore::{recreate_for_terminal, terminal_launch};
#[cfg(test)]
pub(crate) use worktree_restore::tests::fixture as removed_worktree;
pub(crate) use launch_worktree::scheduled_workspace_strategy;
const DB_BUSY_TIMEOUT: Duration = Duration::from_secs(15);
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(super) use crate::sqlite_writer::{SqliteWriter, is_sqlite_busy, retry_busy};
/// Nothing was created, so the client may retry with a new thread id.
pub(crate) const THREAD_ID_TAKEN: &str = "That thread id already belongs to another thread";
fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}
fn now() -> String {
    chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn open(dir: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?;
    db.busy_timeout(DB_BUSY_TIMEOUT)?;
    db.set_prepared_statement_cache_capacity(200);
    db.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -65536;
         PRAGMA mmap_size = 268435456;",
    )?;
    Ok(db)
}
pub(crate) fn rank(mode: &str) -> Result<usize> {
    [
        "approval-required",
        "auto-accept-edits",
        "auto",
        "full-access",
    ]
    .iter()
    .position(|&s| s == mode)
    .ok_or_else(|| "Unsupported runtime mode".into())
}
pub(crate) fn settings(dir: &Path) -> Result<Value> {
    match fs::read(dir.join("settings.json")) {
        Ok(b) => crate::theme_cli::parse_settings(std::str::from_utf8(&b)?).ok_or_else(|| "Invalid settings file".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}
fn driver(settings: &Value, instance: &str) -> Result<(Provider, PathBuf)> {
    resolve(settings, instance, false)
}
/// Whether an instance is off: the instance's own `enabled`, else its config's, else the
/// driver's default (Kiro, fx and Antigravity are opt-in).
fn disabled(item: &Value, provider: Provider) -> bool {
    let enabled = item["enabled"].as_bool().or_else(|| item["config"]["enabled"].as_bool());
    match provider {
        Provider::Kiro | Provider::Fx | Provider::Antigravity | Provider::Cursor | Provider::OpenCode | Provider::Pi | Provider::Muse => enabled != Some(true),
        _ => item["enabled"] == false || item["config"]["enabled"] == false,
    }
}
/// `driver`, or with `listed_if_disabled` the executable of a disabled instance too.
fn resolve(settings: &Value, instance: &str, listed_if_disabled: bool) -> Result<(Provider, PathBuf)> {
    resolve_instance(&settings["providerInstances"][instance], instance, listed_if_disabled)
}

fn resolve_instance(item: &Value, instance: &str, listed_if_disabled: bool) -> Result<(Provider, PathBuf)> {
    let kind = item["driver"].as_str().unwrap_or(instance);
    let (provider, default) = match kind {
        "codex" => (Provider::Codex, "codex"),
        "claudeAgent" => (Provider::Claude, "claude"),
        "kiro" => (Provider::Kiro, "kiro-cli"),
        "fx" => (Provider::Fx, "fx"),
        "acpRegistry" => (Provider::LocalAcp, ""),
        "cursor" => (Provider::Cursor, "cursor-agent"),
        "opencode" => (Provider::OpenCode, "opencode"),
        "pi" => (Provider::Pi, "pi"),
        "muse" => (Provider::Muse, "muse"),
        // Antigravity finds its runtime itself (`provider_status::antigravity_executable`).
        "antigravity" => (Provider::Antigravity, ""),
        _ => return Err("This provider driver has no standalone execution adapter".into()),
    };
    if !listed_if_disabled && disabled(item, provider) {
        return Err("Provider disabled".into());
    }
    let cfg = &item["config"];
    if provider == Provider::Cursor && !cfg.is_null() && !cfg.as_object().is_some_and(|options| {
        options.iter().all(|(key, value)| crate::serve::provider_configuration::public_option(kind, key, value))
    }) {
        return Err("Invalid Grok Build provider configuration".into());
    }
    if provider == Provider::LocalAcp {
        let key = if cfg["source"] == "local" { "commandPath" } else { "agentId" };
        if cfg[key].as_str().is_none_or(|value| value.trim().is_empty()) {
            return Err("ACP Registry execution requires a local command or registry agent ID".into());
        }
    }
    let supported = |key: &str, value: &Value| match key {
        "enabled" | "binaryPath" | "customModels" => true,
        "apiEndpoint" => crate::serve::provider_configuration::public_option(kind, key, value),
        "launchArgs" | "shadowHomePath" | "setupMode" | "autoCompactWindow" | "idleCompaction" =>
            crate::serve::provider_configuration::public_option(kind, key, value),
        "authMethod" | "gcpProject" | "gcpLocation" => provider == Provider::Antigravity,
        "apiKey" => provider == Provider::Antigravity && (value.is_string() || value.is_object()),
        "source" => provider == Provider::LocalAcp && matches!(value.as_str(), Some("local" | "registry")),
        "agentId" | "authMethodId" | "commandPath" | "commandArgs" => provider == Provider::LocalAcp,
        "distribution" => provider == Provider::LocalAcp && matches!(value.as_str(), Some("auto" | "binary" | "npx" | "uvx")),
        "homePath" => matches!(provider, Provider::Codex | Provider::Claude) && value.is_string(),
        "serverUrl" => provider == Provider::OpenCode && value.as_str().is_some_and(|url| {
            url.trim().is_empty() || provider_run::open_code_url(url).is_some()
        }),
        "serverPassword" => provider == Provider::OpenCode && (value.is_string() || value.is_object()),
        _ => false,
    };
    if cfg.as_object().is_some_and(|o| {
        o.iter().any(|(k, v)| {
            !supported(k, v)
                && !v.is_null()
                && v.as_str() != Some("")
                && !v.as_array().is_some_and(Vec::is_empty)
        })
    }) {
        return Err("Provider-specific configuration requires an unsupported option".into());
    }
    if provider == Provider::OpenCode && cfg["serverUrl"].as_str().and_then(provider_run::open_code_url).is_some() {
        return Ok((provider, PathBuf::new()));
    }
    let key = if provider == Provider::LocalAcp { "commandPath" } else { "binaryPath" };
    let executable = cfg[key].as_str().map(str::trim).filter(|value| !value.is_empty()).unwrap_or(default);
    Ok((provider, crate::serve::provider_configuration::expand_home_path(executable).into()))
}
pub(crate) use control::{agent_stop_reason, force_stop, stop_instance_sessions, stop_thread};
pub(crate) use organize::{adopt_folder, unfinished_work};
pub(crate) use worker::{acp_launch, prepare, settled_epoch, wait_settled};

static PROJECTION_COMMITS: std::sync::LazyLock<tokio::sync::broadcast::Sender<String>> =
    std::sync::LazyLock::new(|| tokio::sync::broadcast::channel(256).0);

pub(crate) fn projection_commits() -> tokio::sync::broadcast::Receiver<String> {
    PROJECTION_COMMITS.subscribe()
}

fn publish_projection(thread: &str) {
    let _ = PROJECTION_COMMITS.send(thread.to_owned());
}
pub(crate) fn submit(
    dir: &Path,
    tool: &str,
    args: &Value,
    principal: &McpPrincipal,
) -> std::result::Result<Value, String> {
    let op=||->Result<Value>{
        let mut db = open(dir)?;
        if tool == "t3_thread_launch" && args["modelSelection"].is_null() && args["message"].is_string() {
            // Read usage before taking the write lock, then recheck settings and receipts in the transaction.
            let _ = prepare_submission(
                &db, dir, tool, args, &principal.scopes, &principal.runtime_mode_ceiling, principal.plan_only, None, true,
            );
        }
        // Node's `refuseAgentModePick`: such an option can skip the approvals the ceiling asks for.
        let ceiling = principal.runtime_mode_ceiling.as_str();
        if principal.peer_link && tool == "t3_thread_launch" && ceiling != "full-access"
            && let Some(picked) = args["modelSelection"].as_object()
        {
            let provider = create_threads::snapshot(dir).into_iter()
                .find(|p| Some(&p["instanceId"]) == picked.get("instanceId"))
                .unwrap_or(Value::Null);
            create_threads::agent_mode_pick(&provider, &args["modelSelection"]["options"], ceiling)
                .map_err(|(code, message)| json!({"code":code,"message":message}).to_string())?;
        }
        restore_for_send(&mut db, dir, tool, args, &principal.scopes, &principal.runtime_mode_ceiling, principal.plan_only, None, &|| true)
            .map_err(|error| match error.downcast::<SendRefused>() {
                Ok(refused) => json!({"code":"thread_not_sendable","message":refused.0}).to_string().into(),
                Err(error) => error,
            })?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut claimed = ClaimedAttachments::default();
        let mut workspace = setup_script::Launch::default();
        let result=submit_tx(&tx,dir,tool,args,&principal.scopes,&principal.runtime_mode_ceiling,principal.plan_only,None,&mut claimed,Some(&mut workspace), Some(principal), &|| true)?;
        if tool == "t3_thread_launch"
            && let Some(thread) = result["threadId"].as_str()
            && let Some(origin) = crate::mcp_server::link_origin::caller(&tx, principal)?
        {
            stamp_link_origin(&tx, thread, &origin)?;
            // Only a link may name the thread this one runs a delegated task for.
            if args["delegatedFrom"].is_object() {
                tx.execute(
                    "UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.delegatedFrom',json(?2)) WHERE thread_id=?1",
                    [thread, &args["delegatedFrom"].to_string()],
                )?;
            }
        }
        tx.commit()?;
        workspace.keep(dir);
        worker::notify();claimed.keep();
        if let Some(thread) = result["threadId"].as_str() {
            publish_projection(thread);
        }
        Ok(result)
    };op().map_err(|e|e.to_string())
}
/// A thread a link starts carries that link, from its creation on, so its fence holds after a replay.
fn stamp_link_origin(tx: &Transaction, thread: &str, origin: &Value) -> Result<()> {
    let origin = origin.to_string();
    tx.execute(
        "UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.linkOrigin',json(?2))
         WHERE thread_id=?1 AND json_extract(payload_json,'$.linkOrigin') IS NULL",
        params![thread, origin],
    )?;
    tx.execute(
        "UPDATE orchestration_events SET payload_json=json_set(payload_json,'$.linkOrigin',json(?2))
         WHERE aggregate_kind='thread' AND stream_id=?1 AND event_type='thread.created'
           AND json_extract(payload_json,'$.linkOrigin') IS NULL",
        params![thread, origin],
    )?;
    Ok(())
}
struct BrowserIds<'a> {
    thread: Option<&'a str>,
    message: Option<&'a str>,
    attachments: &'a [Value],
    model_selection: Option<&'a Value>,
    source: &'a str,
    command_id: &'a str,
    input: &'a Value,
    title_seed: Option<&'a str>,
    worktree: Option<(&'a Path, &'a str)>,
    scheduled: Option<&'a ScheduledDispatch<'a>>,
    workflow_origin: Option<&'a Value>,
    agent: Option<&'a AgentSend<'a>>,
}

/// A message an agent sends for itself, bounded by its credential.
struct AgentSend<'a> {
    ceiling: &'a str,
    sender: Option<&'a str>,
    /// Files the target thread already holds, which may be sent again.
    existing: &'a [Value],
}

/// An automation firing: the thread and its message record the task they came from.
pub(crate) struct ScheduledDispatch<'a> {
    pub(crate) fresh_session: bool,
    pub(crate) task_id: &'a str,
    pub(crate) created_by: &'a str,
    pub(crate) creation_source: &'a str,
    pub(crate) command_id: &'a str,
    pub(crate) message_id: &'a str,
}

/// Launches a thread with the automation's prompt (`args` has `projectId`) or queues it behind the
/// bound thread's active run. The same command id replays the same result.
pub(crate) fn dispatch_scheduled(dir: &Path, args: &Value, task: &ScheduledDispatch) -> Result<Value> {
    let launch = args.get("projectId").is_some();
    let mut args = args.clone();
    if launch && is_worktree_without_repositories(&args["workspaceStrategy"]) {
        let root: Option<String> = open(dir)?.query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id=?1",
            [args["projectId"].as_str()], |row| row.get(0),
        ).optional()?;
        if let Some(root) = root {
            args["workspaceStrategy"] = resolve_workspace_strategy(&args["workspaceStrategy"], &root);
        }
    }
    if [task.command_id, task.message_id].into_iter().any(|id| !valid_browser_id(id)) {
        return Err("Invalid automation identifier".into());
    }
    let browser = BrowserIds {
        thread: None,
        message: Some(task.message_id),
        attachments: &[],
        model_selection: None,
        source: task.creation_source,
        command_id: task.command_id,
        input: &args,
        title_seed: None,
        worktree: None,
        scheduled: Some(task),
        workflow_origin: None,
        agent: None,
    };
    submit_browser(dir, if launch { "t3_thread_launch" } else { "t3_thread_send" }, &args, &browser, || true)
        .map_err(|error| match error.downcast_ref::<rusqlite::Error>() {
            Some(rusqlite::Error::QueryReturnedNoRows) => {
                let missing = if launch { "The project was not found." } else { "The thread was not found." };
                missing.into()
            }
            _ => error,
        })
}

pub(crate) fn launch_browser(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Launch {
        command_id: String,
        creation_source: Option<String>,
        thread_id: Option<String>,
        reuse_existing_thread: Option<bool>,
        project_id: String,
        title: String,
        #[serde(rename = "generateTitle")]
        _generate_title: Option<bool>,
        model_selection: Value,
        runtime_mode: String,
        interaction_mode: String,
        workspace_strategy: Value,
        design: Option<bool>,
        initial_message: Option<Message>,
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Message {
        message_id: Option<String>,
        text: String,
        attachments: Vec<Value>,
        // Read from the raw input in `submit_tx`, which stores it on the message.
        #[serde(rename = "context")]
        _context: Option<Value>,
    }

    let launch: Launch = serde_json::from_value(input.clone())?;
    let message = launch.initial_message.as_ref();
    let source = launch.creation_source.as_deref().unwrap_or("web");
    if launch.reuse_existing_thread == Some(true)
        || !matches!(source, "web" | "mobile")
    {
        return Err("Only a new web or mobile thread is supported".into());
    }
    let thread_id = launch.thread_id.unwrap_or_else(id);
    let browser = BrowserIds {
        thread: Some(&thread_id),
        message: message.and_then(|message| message.message_id.as_deref()),
        attachments: message.map_or(&[], |message| message.attachments.as_slice()),
        model_selection: None,
        source,
        command_id: &launch.command_id,
        input,
        title_seed: None,
        worktree: None,
        scheduled: None,
        workflow_origin: None,
        agent: None,
    };
    if [Some(browser.command_id), Some(&launch.project_id), browser.thread, browser.message]
        .into_iter()
        .flatten()
        .any(|id| !valid_browser_id(id))
        || !launch.model_selection.is_object()
    {
        return Err("Invalid launch identifier or model selection".into());
    }
    let args = json!({"projectId":launch.project_id,"title":launch.title,
        "modelSelection":launch.model_selection,"runtimeMode":launch.runtime_mode,
        "interactionMode":launch.interaction_mode,"workspaceStrategy":launch.workspace_strategy,"design":launch.design,"message":message.map(|message| &message.text)});
    submit_browser(dir, "t3_thread_launch", &args, &browser, authorized)
}

pub(crate) fn dispatch_browser_command(
    dir: &Path,
    input: &Value,
    authorized: impl Fn() -> bool,
) -> Result<Value> {
    if input["type"] == "runtime-request.respond" {
        // Codex requests carry a native reference; other providers wait on the projection.
        return if interactive::owns(dir, input)? {
            interactive::respond(dir, input, authorized)
        } else {
            approvals::dispatch(dir, input, authorized)
        };
    }
    if input["type"] == "thread.user-input.dismiss" {
        return interactive::dismiss(dir, input, authorized);
    }
    if input["type"] == "thread.visit" {
        return visit::dispatch(dir, input, authorized);
    }
    if input["type"] == "queued-run.edit" {
        return edit::dispatch(dir, input, authorized);
    }
    if input["type"] == "queued-message.promote-to-steer" {
        return queue_steer::dispatch(dir, input, authorized);
    }
    if input["type"] == "thread.merge_back" {
        return merge_back::dispatch(dir, input, authorized);
    }
    if input["type"] == "thread.fork" {
        return fork::dispatch(dir, input, authorized);
    }
    if input["type"] == "checkpoint.rollback" {
        return checkpoint::rollback(dir, input, authorized);
    }
    if matches!(input["type"].as_str(), Some("thread.model-selection.set" | "provider.switch")) {
        return select_model(dir, input, authorized);
    }
    if matches!(input["type"].as_str(), Some("thread.settle" | "thread.unsettle")) {
        return settlement::dispatch(dir, input, authorized, |_| {});
    }
    if organize::COMMANDS.contains(&input["type"].as_str().unwrap_or_default()) {
        return organize::dispatch(dir, input, authorized);
    }
    if input["type"] == "thread.delete" {
        return delete::dispatch(dir, input, authorized, |_| {});
    }
    if issue_links::COMMANDS.contains(&input["type"].as_str().unwrap_or_default()) {
        return issue_links::dispatch(dir, input, authorized);
    }
    if pull_request_links::COMMANDS.contains(&input["type"].as_str().unwrap_or_default()) {
        return pull_request_links::dispatch(dir, input, authorized);
    }
    if matches!(input["type"].as_str(), Some("run.interrupt" | "queue.resume" | "queued-run.start" | "queued-run.cancel" | "queued-run.reorder")) {
        return control::dispatch(dir, input, authorized);
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Dispatch {
        #[serde(rename = "type")]
        kind: String,
        command_id: String,
        thread_id: String,
        message_id: String,
        created_by: String,
        creation_source: String,
        text: String,
        attachments: Vec<Value>,
        title_seed: Option<String>,
        model_selection: Option<Value>,
        design: Option<bool>,
        delivery_intent: Option<String>,
        dispatch_mode: Value,
        manual_continuation_of_run_id: Option<String>,
        // Read from the raw input in `submit_tx`, which completes that plan.
        #[serde(rename = "sourcePlanRef")]
        _source_plan_ref: Option<Value>,
        // Read from the raw input in `submit_tx`, which stores it on the message.
        #[serde(rename = "context")]
        _context: Option<Value>,
    }

    let command: Dispatch = serde_json::from_value(input.clone())?;
    if command.kind != "message.dispatch"
        || command.created_by != "user"
        || !matches!(command.creation_source.as_str(), "web" | "mobile")
        || command
            .delivery_intent
            .as_deref()
            .is_some_and(|intent| !matches!(intent, "auto" | "steer" | "restart"))
    {
        return Err("Only user sends with automatic delivery are supported".into());
    }
    if [&command.command_id, &command.thread_id, &command.message_id]
        .into_iter()
        .any(|id| !valid_browser_id(id))
    {
        return Err("Invalid message or thread identifier".into());
    }
    let requested_mode = match command.dispatch_mode["type"].as_str() {
        Some("start_immediately") if command.dispatch_mode == json!({"type":"start_immediately"}) => "auto",
        Some("queue_after_active") if command.dispatch_mode == json!({"type":"queue_after_active"}) => "queue",
        Some(kind @ ("steer_active" | "restart_active"))
            if command.dispatch_mode.as_object().is_some_and(|object| object.len() == 2)
                && command.dispatch_mode["targetRunId"].as_str().is_some_and(valid_browser_id) =>
        {
            if kind == "steer_active" { "steer" } else { "restart" }
        }
        _ => return Err("Unsupported message dispatch mode".into()),
    };
    let mode = match command.delivery_intent.as_deref() {
        Some("restart") => "restart",
        Some("steer") => "steer",
        Some("auto") if command.manual_continuation_of_run_id.is_none() => "steer",
        _ => requested_mode,
    };
    if let Some(stopped_run) = &command.manual_continuation_of_run_id {
        if mode != "auto" || !command.attachments.is_empty() {
            return Err("Resume the queue without attachments after an aborted rebase.".into());
        }
        return control::resume_after_rebase_abort(
            dir, input, &command.command_id, &command.thread_id, stopped_run, authorized,
        );
    }
    let browser = BrowserIds {
        thread: None,
        message: Some(&command.message_id),
        attachments: &command.attachments,
        model_selection: command.model_selection.as_ref(),
        source: &command.creation_source,
        command_id: &command.command_id,
        input,
        title_seed: command.title_seed.as_deref().map(str::trim).filter(|seed| !seed.is_empty()),
        worktree: None,
        scheduled: None,
        workflow_origin: None,
        agent: None,
    };
    let args = json!({"threadId":command.thread_id,"message":command.text,"mode":mode,"design":command.design});
    submit_browser(dir, "t3_thread_send", &args, &browser, authorized)
}

pub(crate) fn project_submission(
    tx: &Transaction, dir: &Path, args: &Value, key: &str, thread: &str,
    launch: bool, workspace: Option<(&Path, &str, &str)>,
) -> Result<Value> {
    let tool = if launch { "t3_thread_launch" } else { "t3_thread_send" };
    let browser = BrowserIds {
        thread: launch.then_some(thread),
        message: None,
        attachments: &[],
        model_selection: None,
        source: "mcp",
        command_id: key,
        input: args,
        title_seed: None,
        worktree: workspace.map(|(path, branch, _)| (path, branch)),
        scheduled: None,
        workflow_origin: None,
        agent: None,
    };
    let scopes = ["orchestration:operate".into()];
    match prepare_submission(tx, dir, tool, args, &scopes, "auto-accept-edits", false, Some(&browser), false)? {
        PreparedSubmission::Replay(result) => return Ok(result),
        PreparedSubmission::New(_) => (),
    }
    if let Some((path, branch, base)) = workspace {
        let root: String = tx.query_row("SELECT workspace_root FROM projection_projects WHERE project_id=?1",
            [args["projectId"].as_str()], |row| row.get(0))?;
        create_project_worktree(Path::new(&root), path, branch, base)?;
    }
    submit_tx(tx, dir, tool, args, &scopes, "auto-accept-edits", false, Some(&browser),
        &mut ClaimedAttachments::default(), None, None, &|| true)
}

pub(crate) fn validate_project_provider(dir: &Path, instance: &str) -> Result<()> {
    let settings = settings(dir)?;
    let (provider, executable) = driver(&settings, instance)?;
    if matches!(provider, Provider::LocalAcp | Provider::OpenCode) && executable.as_os_str().is_empty() {
        // Registry and external OpenCode connections are resolved outside the project transaction.
        return Ok(());
    }
    crate::serve::provider_configuration::check_executable(
        dir, instance, &settings["providerInstances"][instance], provider, executable,
    )?;
    Ok(())
}

pub(crate) fn project_launch_receipt(db: &Connection, key: &str, args: &Value) -> Result<Option<Value>> {
    request_receipt(db, &browser_request_key(true, key)?, args)
}

pub(crate) fn project_worktree_base(root: &Path) -> Result<String> {
    checkpoint::root(root)?.ok_or("Project workspace must be a Git checkout root")?;
    git_project_value(root, &["rev-parse", "--verify", "HEAD^{commit}"])
}

/// A worktree strategy that takes the whole project rather than named repositories.
pub(crate) fn is_worktree_without_repositories(strategy: &Value) -> bool {
    strategy["type"] == "worktree" && strategy["repositories"].as_array().is_none_or(Vec::is_empty)
}

/// Node's `resolveWorkspaceStrategy`: a worktree strategy on a folder that is not a Git
/// repository (a scratch folder included) runs in the folder, so it becomes `root`.
pub(crate) fn resolve_workspace_strategy(strategy: &Value, workspace_root: &str) -> Value {
    if !is_worktree_without_repositories(strategy) {
        return strategy.clone();
    }
    let root = Path::new(workspace_root);
    let plain = match checkpoint::git(root).env("LC_ALL", "C").args(["rev-parse", "--git-dir"]).output() {
        Ok(output) => !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("not a git repository"),
        // Preserve explicit isolation for a checkout even when Git is temporarily unavailable.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::canonicalize(root).is_ok_and(|root| root.is_dir() && root.ancestors().all(|parent| {
                fs::symlink_metadata(parent.join(".git"))
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            }))
        }
        Err(_) => false,
    };
    if plain {
        return json!({"type":"root"});
    }
    strategy.clone()
}

fn git_project_value(root: &Path, args: &[&str]) -> Result<String> {
    let output = checkpoint::git(root).args(args).output()?;
    if !output.status.success() {
        return Err("Could not resolve the project worktree".into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn create_project_worktree(root: &Path, path: &Path, branch: &str, base: &str) -> Result<()> {
    if !path.try_exists()? {
        fs::create_dir_all(path.parent().ok_or("Missing worktree parent")?)?;
        let mut checkout = checkpoint::git(root);
        checkout
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .args(["-c", "core.hooksPath=/dev/null", "worktree", "add", "--no-track", "-b", branch])
            .arg(path).arg(base);
        let mut checkout = provider_run::Tree::new(&mut checkout)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(45);
        loop {
            if let Some(status) = checkout.try_wait()? {
                if !status.success() {
                    return Err("Could not create the project worker worktree".into());
                }
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err("Project worker worktree creation timed out".into());
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
    let common = |cwd: &Path| -> Result<PathBuf> {
        Ok(fs::canonicalize(git_project_value(cwd, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?)?)
    };
    if common(root)? != common(path)?
        || git_project_value(path, &["symbolic-ref", "--short", "HEAD"])? != branch
        || git_project_value(path, &["rev-parse", "HEAD"])? != base
        || !git_project_value(path, &["status", "--porcelain", "--untracked-files=no"])?.is_empty()
    {
        return Err("Project worker worktree does not match its launch intent".into());
    }
    let pinned_base = format!("branch.{branch}.t3-project-base");
    git_project_value(path, &["config", "--local", &pinned_base, base])?;
    Ok(())
}

fn valid_browser_id(id: &str) -> bool {
    !id.is_empty() && id == id.trim()
}

/// Validates a selection's `options` (`[{id, value}]`, value a string or boolean). Values reach
/// provider command lines, so strings are limited to plain identifiers.
fn option_ident(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

fn model_options(selection: &Value) -> Result<Option<Value>> {
    let ident = option_ident;
    match selection.get("options") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) if map.is_empty() => Ok(None),
        Some(Value::Array(items)) if items.len() <= 16 && items.iter().all(|item| {
            item.as_object().is_some_and(|o| o.len() == 2)
                && item["id"].as_str().is_some_and(ident)
                && (item["value"].is_boolean() || item["value"].as_str().is_some_and(ident))
        }) => Ok((!items.is_empty()).then(|| Value::Array(items.clone()))),
        _ => Err("Invalid provider model options".into()),
    }
}

/// The string value of option `id`; stored selections may predate validation, so check again.
pub(crate) fn model_option<'a>(selection: &'a Value, id: &str) -> Option<&'a str> {
    selection["options"].as_array()?.iter()
        .find(|item| item["id"] == id)?["value"].as_str()
        .filter(|value| option_ident(value) && !value.starts_with('-'))
}

#[cfg(test)]
mod model_option_tests {
    use super::*;

    #[test]
    fn cursor_validates_sdk_config_and_preserves_legacy_fields() {
        let mut settings = json!({"providerInstances":{"fixture":{
            "driver":"cursor", "enabled":true,
            "config":{"binaryPath":"legacy-cli","apiEndpoint":"https://example.invalid"}
        }}});
        assert!(driver(&settings, "fixture").is_ok());
        let config = &mut settings["providerInstances"]["fixture"]["config"];
        config["apiEndpoint"] = json!(42);
        assert!(driver(&settings, "fixture").is_err());
        let config = &mut settings["providerInstances"]["fixture"]["config"];
        *config = json!({"setupMode":"managed"});
        assert!(driver(&settings, "fixture").is_err());
    }

    #[test]
    fn accepts_and_keeps_offered_options() {
        let mut selection = json!({"instanceId":"codex","model":"old"});
        let requested = json!({"instanceId":"codex","model":"gpt-6.2-sol","options":[
            {"id":"reasoningEffort","value":"low"},{"id":"serviceTier","value":"default"},
            {"id":"fastMode","value":true}]});
        update_follow_up_model(&mut selection, &requested).unwrap();
        assert_eq!(selection["options"], requested["options"]);
        assert_eq!(model_option(&selection, "reasoningEffort"), Some("low"));
        assert_eq!(model_option(&selection, "fastMode"), None);
        update_follow_up_model(&mut selection, &json!({"instanceId":"codex","model":"m","options":[]})).unwrap();
        assert!(selection.get("options").is_none());
    }

    #[test]
    fn rejects_unsafe_options() {
        for options in [json!([{"id":"effort","value":"high\"; x"}]), json!([{"id":"effort"}]),
            json!("high"), json!([{"id":"a b","value":"x"}])] {
            assert!(model_options(&json!({"options":options})).is_err(), "{options}");
        }
        assert_eq!(model_option(&json!({"options":[{"id":"effort","value":"--x"}]}), "effort"), None);
    }
}

fn update_follow_up_model(selection: &mut Value, requested: &Value) -> Result<()> {
    let instance = requested["instanceId"].as_str().filter(|value| valid_browser_id(value))
        .ok_or("Invalid provider instance")?;
    let options = model_options(requested)?;
    let model = requested["model"].as_str().map(str::trim)
        .filter(|model| !model.is_empty() && !model.starts_with('-') && !model.chars().any(char::is_control))
        .ok_or("Invalid provider model")?;
    selection["model"] = model.into();
    selection["instanceId"] = instance.into();
    match options {
        Some(options) => selection["options"] = options,
        None => {
            if let Some(map) = selection.as_object_mut() {
                map.remove("options");
            }
        }
    }
    Ok(())
}

fn select_model(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    let thread = input["threadId"].as_str().filter(|id| valid_browser_id(id)).ok_or("Invalid thread id")?;
    let command = input["commandId"].as_str().filter(|id| valid_browser_id(id)).ok_or("Invalid command id")?;
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = serde_json::to_string(&("browser.dispatch", command))?;
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    let mut selection = json!({});
    update_follow_up_model(&mut selection, &input["modelSelection"])?;
    let (provider, _) = driver(&settings(dir)?, selection["instanceId"].as_str().unwrap())?;
    // Node refuses to move a thread to another instance under a turn.
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r
         JOIN orchestration_v2_projection_threads t ON t.thread_id=r.thread_id
         WHERE r.thread_id=?1 AND t.provider_instance_id<>?2
           AND r.status IN ('preparing','starting','running','waiting'))",
        params![thread, selection["instanceId"].as_str()],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(format!("Thread {thread} has an active turn. Wait for it to finish, then retry the provider selection change.").into());
    }
    projection::select_model(&tx, thread, &selection, provider, &now())?;
    let result = command_result(&tx, thread)?;
    save_receipt(&tx, &key, input, &result)?;
    tx.commit()?;
    Ok(result)
}

fn command_result(db: &Connection, thread: &str) -> Result<Value> {
    let sequence: i64 = db.query_row(
        "SELECT coalesce(max(sequence),0) FROM orchestration_events WHERE stream_id=?1 AND aggregate_kind='thread'",
        [thread], |row| row.get(0))?;
    Ok(json!({"sequence":sequence}))
}

fn request_receipt(db: &Connection, key: &str, input: &Value) -> Result<Option<Value>> {
    let row = db.query_row(
        "SELECT args,result FROM native_provider_receipts WHERE request_key=?1",
        [key], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    ).optional()?;
    let Some((args, result)) = row else { return Ok(None) };
    if serde_json::from_str::<Value>(&args)? != *input {
        return Err("Client request id was reused with different arguments".into());
    }
    Ok(Some(serde_json::from_str(&result)?))
}

fn browser_request_key(launch: bool, command_id: &str) -> Result<String> {
    let operation = if launch { "browser.launch" } else { "browser.dispatch" };
    Ok(serde_json::to_string(&(operation, command_id))?)
}

fn save_receipt(tx: &Transaction, key: &str, input: &Value, result: &Value) -> Result<()> {
    tx.execute(
        "INSERT INTO native_provider_receipts(request_key,args,result) VALUES (?1,?2,?3)",
        params![key, input.to_string(), result.to_string()],
    )?;
    Ok(())
}

fn submit_browser(
    dir: &Path,
    tool: &str,
    args: &Value,
    browser: &BrowserIds<'_>,
    authorized: impl Fn() -> bool,
) -> Result<Value> {
    let mut db = open(dir)?;
    let scopes = ["orchestration:operate".into()];
    let mut claimed = ClaimedAttachments::default();
    let ceiling = browser.agent.map_or("full-access", |agent| agent.ceiling);
    // Node restores for the sends it makes itself. A client's `message.dispatch` is taken as it
    // is, and the turn restores.
    let own_send = browser.agent.is_some()
        || browser.scheduled.is_some()
        || browser.workflow_origin.is_some();
    if own_send && authorized() {
        restore_for_send(&mut db, dir, tool, args, &scopes, ceiling, false, Some(browser), &authorized)?;
    }
    if !browser.attachments.is_empty() {
        if !authorized() {
            return Err("Missing orchestration permission".into());
        }
        let mut prepare = || -> Result<PreparedSubmission> {
            let read = db.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let result = prepare_submission(&read, dir, tool, args, &scopes, ceiling, false, Some(browser), false)?;
            read.commit()?;
            Ok(result)
        };
        let thread = match prepare()? {
            PreparedSubmission::Replay(result) => return Ok(result),
            PreparedSubmission::New(plan) => plan.thread,
        };
        let existing = browser.agent.map_or(&[][..], |agent| agent.existing);
        claimed = match ClaimedAttachments::stage(dir, &thread, browser.message, browser.attachments, existing) {
            Ok(claimed) => claimed,
            Err(error) => {
                // A concurrent retry may have committed before the client removed its uploads.
                if !authorized() {
                    return Err("Missing orchestration permission".into());
                }
                return match prepare()? {
                    PreparedSubmission::Replay(result) => Ok(result),
                    PreparedSubmission::New(_) => Err(error.into()),
                };
            }
        };
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let mut workspace = setup_script::Launch::default();
    let result = submit_tx(
        &tx, dir, tool, args, &scopes, ceiling, false, Some(browser), &mut claimed,
        Some(&mut workspace), None, &authorized,
    )?;
    tx.commit()?;
    workspace.keep(dir);
    worker::notify();
    claimed.keep();
    if let Some(thread) = result["threadId"].as_str() {
        publish_projection(thread);
    }
    Ok(result)
}

#[derive(Debug)]
struct SendRefused(String);

impl std::fmt::Display for SendRefused {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for SendRefused {}

/// Node's `sendToThread` puts a removed worktree back before it takes the message, so a send that
/// cannot have one fails. Only a send that would be accepted restores; a replay keeps its answer.
#[allow(clippy::too_many_arguments)]
fn restore_for_send(
    db: &mut Connection, dir: &Path, tool: &str, args: &Value, scopes: &[String], ceiling: &str,
    plan_only: bool, browser: Option<&BrowserIds>, authorized: &dyn Fn() -> bool,
) -> Result<()> {
    let Some(thread) = args["threadId"].as_str().filter(|_| tool == "t3_thread_send") else {
        return Ok(());
    };
    // Cleanup removes worktrees under this lease, so the folder is checked and put back inside it.
    let _lease = worktree_restore::lease(db, thread)?;
    if !worktree_restore::missing(db, thread)? {
        return Ok(());
    }
    let read = db.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let prepared = prepare_submission(&read, dir, tool, args, scopes, ceiling, plan_only, browser, false)?;
    read.commit()?;
    if let PreparedSubmission::New(plan) = prepared {
        worktree_restore::checkout(db, dir, &plan.thread, authorized).map_err(|error| {
            let Some(lost) = error.downcast_ref::<worktree_restore::Unrestored>() else {
                return error;
            };
            eprintln!("{lost}");
            SendRefused(format!(
                "Couldn't recreate the missing workspace of thread {thread}, so the message was not sent. {}",
                lost.summary
            ))
            .into()
        })?;
    }
    Ok(())
}

struct SubmitPlan {
    thread: String,
    project: String,
    title: Option<String>,
    selection: Value,
    mode: String,
    provider: &'static str,
    prompt: Option<String>,
    active: bool,
    request_key: Option<String>,
    /// A launch's interaction mode, resolved against the caller's.
    interaction: &'static str,
}

enum PreparedSubmission {
    Replay(Value),
    New(SubmitPlan),
}

fn prepare_submission(
    db: &Connection, dir: &Path, tool: &str, args: &Value, scopes: &[String], ceiling: &str,
    plan_only: bool, browser: Option<&BrowserIds>, refresh_limits: bool,
) -> Result<PreparedSubmission> {
    if !scopes.iter().any(|s| s == "orchestration:operate") {
        return Err("Missing orchestration:operate permission".into());
    }
    let launch = match tool {
        "t3_thread_launch" => true,
        "t3_thread_send" => false,
        _ => return Err("Unknown provider operation".into()),
    };
    let obj = args.as_object().ok_or("Expected a tool argument object")?;
    for (k, v) in obj {
        if v.is_null() {
            continue;
        }
        let supported = matches!(k.as_str(), "message" | "design" | "clientRequestId" | "environmentId" | "outputSchema")
            || (launch
                && matches!(
                    k.as_str(),
                    "projectId"
                        | "title"
                        | "modelSelection"
                        | "routingTier"
                        | "runtimeMode"
                        | "interactionMode"
                        | "workspaceStrategy"
                        // Kept only on a thread a link starts, as in Node.
                        | "delegatedFrom"
                ))
            || (!launch && matches!(k.as_str(), "threadId" | "mode" | "freshContext"));
        if !supported {
            return Err(format!("Standalone provider execution does not support {k}").into());
        }
    }
    if !args["design"].is_null() && !args["design"].is_boolean() {
        return Err("design must be a boolean".into());
    }
    if args["environmentId"].as_str().is_some_and(|s| {
        s != "local"
            && s != fs::read_to_string(dir.join("environment-id"))
                .unwrap_or_default()
                .trim()
    }) {
        return Err("Remote provider submission unavailable".into());
    }
    let workflow = browser.is_some_and(|browser| browser.workflow_origin.is_some());
    // Workflow agents validate their workspace when it is prepared.
    if !workflow {
        launch_worktree::validate(&args["workspaceStrategy"])?;
    }
    let interaction = match args.get("interactionMode").filter(|value| !value.is_null()) {
        None if plan_only => "plan",
        None => "default",
        Some(value) => match value.as_str() {
            Some("plan") => "plan",
            Some("default") if !plan_only => "default",
            Some("default") => return Err(json!({"code":"interaction_mode_escalation_denied",
                "message":"Child interaction mode default is broader than parent mode plan."}).to_string().into()),
            _ => return Err("Unknown interaction mode".into()),
        },
    };
    let attachments = browser.map_or(&[][..], |browser| browser.attachments);
    let prompt = match args.get("message").filter(|v| !v.is_null()) {
        Some(v) => Some(
            v.as_str()
                .filter(|s| (!s.trim().is_empty() || !attachments.is_empty()) && s.chars().count() <= 120000)
                .ok_or("Invalid message")?,
        ),
        None if launch => None,
        None => return Err("Missing message".into()),
    };
    if !args["mode"].is_null()
        && !matches!(args["mode"].as_str(), Some("auto" | "queue" | "steer" | "restart"))
    {
        return Err("Send mode must be auto, queue, steer, or restart".into());
    }
    if args.get("freshContext").is_some_and(|value| !value.is_boolean()) {
        return Err("freshContext must be a boolean".into());
    }
    if let Some(schema) = args.get("outputSchema") {
        let message = prompt.ok_or("An output schema needs a message")?;
        run_output::validate_request(schema, message, attachments.is_empty())?;
    }
    if let Some(schema) = args.get("outputSchema") {
        let message = prompt.ok_or("An output schema needs a message")?;
        run_output::validate_request(schema, message, attachments.is_empty())?;
    }
    let policy = ExecutionPolicy::read(dir)?;
    let settings = &policy.settings;

    let target = if launch { "projectId" } else { "threadId" };
    let target = args[target]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("Missing project or thread id")?;
    let receipt_input = browser.map_or(args, |browser| browser.input);
    let request_key = if let Some(browser) = browser {
        Some(browser_request_key(launch, browser.command_id)?)
    } else {
        args["clientRequestId"]
            .as_str()
            .map(|s| serde_json::to_string(&(tool, target, s)))
            .transpose()?
    };
    if let Some(key) = &request_key
        && let Some(result) = request_receipt(db, key, receipt_input)?
    {
        return Ok(PreparedSubmission::Replay(result));
    }
    if let Some(browser) = browser.filter(|_| workflow)
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_messages WHERE message_id=?1)",
            [browser.message],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err("This workflow turn was submitted outside the native provider queue".into());
    }
    let (thread, project, title, selection, mode, provider) = if launch {
        let title = args["title"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("Missing thread title")?;
        // A project still being cloned has no files to work on yet.
        if let Some(message) = crate::serve::project_clones::refusal(dir, target) {
            return Err(message.into());
        }
        let(root,project_selection):(String,Option<String>)=db.query_row("SELECT workspace_root,default_model_selection_json FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL AND archived_at IS NULL",[target],|r|Ok((r.get(0)?,r.get(1)?)))?;
        if !Path::new(&root).is_absolute() || !Path::new(&root).is_dir() {
            return Err("Project workspace is unavailable".into());
        }
        let overrides = &settings["projectSettingsOverrides"][target];
        let legacy_selection = project_selection.map(|s| serde_json::from_str(&s)).transpose()?;
        let override_selection = overrides.get("defaultModelSelection");
        let project_default = if workflow {
            override_selection.or(legacy_selection.as_ref().filter(|_| settings["projectSettingsFolded"] != true))
        } else {
            legacy_selection.as_ref().or(override_selection)
        };
        let selected = args.get("modelSelection").filter(|v| !v.is_null())
            .or(project_default).or_else(|| settings.get("defaultModelSelection"))
            .filter(|v| !v.is_null());
        if workflow && selected.is_none() {
            return Err("This project has no default model. Give the workflow agent step a model.".into());
        }
        let mut sel = selected.cloned()
            .unwrap_or_else(|| json!({"instanceId":"codex","model":"gpt-6-astra"}));
        let automatic_selection = sel["model"].as_str() == Some("auto");
        let instance = sel["instanceId"]
            .as_str()
            .ok_or("Missing provider instance")?
            .to_owned();
        let (mut provider, _, _) = policy.driver(&instance)?;
        if args["modelSelection"].is_null() && !args["routingTier"].is_null() {
            let tier: Tier = serde_json::from_value(args["routingTier"].clone())
                .map_err(|_| "Invalid routing tier")?;
            if let Some(routed) = tier.selection(provider, &instance) {
                sel = routed;
            }
        } else {
            resolve_auto_selection(&mut sel, provider, &instance, prompt, args["design"] == true);
        }
        if !valid_launch_model(&sel) || model_options(&sel).is_err() {
            return Err("Invalid or unsupported model selection".into());
        }
        let mode = match args["runtimeMode"].as_str() {
            Some(mode) => mode,
            // An omitted mode never exceeds the caller's: a broader default steps down to it.
            None => {
                let default = policy.default_mode(overrides["defaultRuntimeMode"].as_str()
                    .or(settings["defaultRuntimeMode"].as_str()).unwrap_or("full-access"))?;
                if rank(default)? > rank(ceiling)? { ceiling } else { default }
            }
        };
        policy.check_mode(mode)?;
        if rank(mode)? > rank(ceiling)? {
            return Err(json!({"code":"runtime_mode_escalation_denied",
                "message":format!("Child runtime mode {mode} is broader than parent mode {ceiling}.")}).to_string().into());
        }
        let tid = browser.and_then(|b|b.thread).map(str::to_owned).unwrap_or_else(id);
        if db.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1)",
            [&tid], |row| row.get(0))? {
            return Err(THREAD_ID_TAKEN.into());
        }
        if (args["modelSelection"].is_null() || automatic_selection) && prompt.is_some()
            && let Some((fallback, fallback_provider)) =
                quota_fallback(
                    dir,
                    &policy,
                    overrides,
                    &sel,
                    provider,
                    prompt.unwrap_or(""),
                    args["design"] == true,
                    refresh_limits,
                )?
        {
            sel = fallback;
            provider = fallback_provider;
        }
        if interaction == "plan" && !matches!(provider, Provider::Codex | Provider::Claude | Provider::Cursor) {
            return Err("The selected provider does not support plan mode in the native server".into());
        }
        (tid, target.to_owned(), Some(title.to_owned()), sel, mode.to_owned(), provider.driver())
    } else {
        let (project,raw,mode,thread_interaction):(String,String,String,String)=db.query_row("SELECT t.project_id,t.payload_json,t.runtime_mode,t.interaction_mode FROM orchestration_v2_projection_threads t JOIN projection_projects p ON p.project_id=t.project_id WHERE t.thread_id=?1 AND t.deleted_at IS NULL AND t.archived_at IS NULL AND p.deleted_at IS NULL AND p.archived_at IS NULL",[target],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
        policy.check_mode(&mode)?;
        let above = if rank(&mode)? > rank(ceiling)? {
            Some("runtime_mode_escalation_denied")
        } else {
            (plan_only && thread_interaction != "plan").then_some("interaction_mode_escalation_denied")
        };
        if let Some(code) = above {
            let limit = if plan_only { "plan" } else { "default" };
            return Err(json!({"code":code,"message":format!("Thread \"{target}\" runs in {mode}/{thread_interaction}, above this caller's {ceiling}/{limit} limit. For linked calls, this limit is also capped by the link's approved access. This call does not create an approval request. Have the user act directly in the target thread through an authorized client.")}).to_string().into());
        }
        let payload: Value = serde_json::from_str(&raw)?;
        // One copy stays live: a thread moving or moved takes no turns here.
        let label = payload["handoff"]["label"].as_str().unwrap_or_default();
        match payload["handoff"]["state"].as_str() {
            Some("departed") => return Err(format!("This thread moved to {label}. Continue it there.").into()),
            Some("departing") => return Err(format!("This thread is moving to {label}.").into()),
            _ => {}
        }
        let mut selection = payload["modelSelection"].clone();
        if let Some(requested) = browser.and_then(|browser| browser.model_selection) {
            update_follow_up_model(&mut selection, requested)?;
        } else if let Some(queued_model) = db.query_row(
            "SELECT selection FROM native_provider_jobs
             WHERE thread_id=?1 AND state='queued' ORDER BY rowid DESC LIMIT 1",
            [target], |row| row.get::<_, String>(0),
        ).optional()? {
            selection = serde_json::from_str::<Value>(&queued_model)?;
        }
        let instance = selection["instanceId"]
            .as_str()
            .ok_or("Invalid saved model selection")?
            .to_owned();
        let (provider, _, _) = policy.driver(&instance)?;
        resolve_auto_selection(&mut selection, provider, &instance, prompt, args["design"] == true);
        (
            target.to_owned(),
            project,
            None,
            selection,
            mode,
            provider.driver(),
        )
    };
    if workflow
        && let Some(instance) = selection["instanceId"].as_str()
        && settings["projectSettingsOverrides"][&project]["providerInstances"][instance]["enabled"] == false
    {
        return Err(format!("Provider {instance} is disabled for this project.").into());
    }
    let mut active = false;
    if let Some(text) = prompt {
        active=db.query_row("SELECT EXISTS(SELECT 1 FROM native_provider_jobs WHERE thread_id=?1 AND state IN ('queued','running'))",[&thread],|r|r.get(0))?;
        if provider == "claudeAgent" && attachments.iter().any(|attachment| attachment["type"] == "image") {
            provider_run::check_claude_image_budget(text, image_sizes(attachments))?;
        }
    }
    Ok(PreparedSubmission::New(SubmitPlan {
        thread, project, title, selection, mode, provider, prompt: prompt.map(str::to_owned),
        active, request_key, interaction,
    }))
}

fn resolve_auto_selection(
    selection: &mut Value,
    provider: Provider,
    instance: &str,
    prompt: Option<&str>,
    design: bool,
) {
    // An attachment-only turn has no prompt: route it on empty text rather than sending "auto".
    if selection["model"].as_str() == Some("auto")
        && let Some(routed) = crate::model_router::route(prompt.unwrap_or(""), design, false)
            .selection(provider, instance)
    {
        *selection = routed;
    }
}

fn valid_launch_model(selection: &Value) -> bool {
    selection["model"].as_str().is_some_and(|model| {
        !model.trim().is_empty() && !model.starts_with('-') && !model.chars().any(char::is_control)
    })
}

fn quota_fallback(
    dir: &Path, policy: &ExecutionPolicy, overrides: &Value, preferred: &Value,
    provider: Provider, prompt: &str, design: bool, refresh_limits: bool,
) -> Result<Option<(Value, Provider)>> {
    let settings = &policy.settings;
    let instance = preferred["instanceId"].as_str().ok_or("Missing provider instance")?;

    if provider != Provider::Codex {
        let exhausted = usage::instance_usage_percent(dir, instance, &settings["providerInstances"][instance])
            .is_some_and(|(used, _)| used >= 98.0)
            || crate::auto_router::cooldowns().active_reason(instance).is_some();
        if !exhausted {
            return Ok(None);
        }
        let plan = crate::auto_router::plan_for_settings(
            dir,
            policy,
            Some(overrides),
            prompt,
            design,
            Some(instance),
            &std::collections::HashMap::new(),
        );
        if let Some(candidate) = plan.candidates.into_iter().find(|c| c.instance_id != instance) {
            return Ok(Some((candidate.selection, candidate.provider)));
        }
        return Ok(None);
    }
    let exhausted = |instance: &str| {
        if refresh_limits {
            usage::refresh_codex_limits(dir, Some(instance), || true);
        }
        usage::exhausted_codex_window(dir, instance, &settings["providerInstances"][instance])
    };
    let Some(window) = exhausted(instance) else {
        return Ok(None);
    };
    let describe = |instance: &str, window: &Value| match window["resetsAt"].as_str() {
        Some(reset) => format!("Provider {instance} has exhausted its quota until {reset}"),
        None => format!("Provider {instance} has exhausted its quota"),
    };
    let error = describe(instance, &window);
    let fallback = overrides.get("fallbackModelSelection").unwrap_or(&settings["fallbackModelSelection"]);
    let Some(fallback_id) = fallback["instanceId"].as_str() else {
        let plan = crate::auto_router::plan_for_settings(
            dir,
            policy,
            Some(overrides),
            prompt,
            design,
            Some(instance),
            &std::collections::HashMap::new(),
        );
        if let Some(candidate) = plan.candidates.into_iter().find(|c| c.instance_id != instance) {
            return Ok(Some((candidate.selection, candidate.provider)));
        }
        return Err(error.into());
    };
    if overrides["providerInstances"][fallback_id]["enabled"] == false {
        return Err(format!("{error}. Configured fallback {fallback_id} is disabled for this project.").into());
    }
    let fallback_is_auto = fallback["model"].as_str() == Some("auto");
    let fallback_provider = policy.driver(fallback_id)
        .ok()
        .filter(|(provider, executable, item)| {
            valid_launch_model(fallback)
                && (fallback_is_auto || model_options(fallback).is_ok())
                && crate::serve::provider_configuration::check_executable(
                    dir, fallback_id, item, *provider, executable.clone(),
                ).is_ok()
        })
        .map(|(provider, _, _)| provider)
        .ok_or_else(|| format!("{error}. Configured fallback {fallback_id} is unavailable."))?;
    let mut fallback = fallback.clone();
    if fallback_is_auto {
        resolve_auto_selection(&mut fallback, fallback_provider, fallback_id, Some(prompt), design);
    }
    if model_options(&fallback).is_err() {
        return Err(format!("{error}. Configured fallback {fallback_id} is unavailable.").into());
    }
    if fallback_provider == Provider::Codex
        && let Some(blocked) = if fallback_id == instance { Some(window) } else { exhausted(fallback_id) }
    {
        return Err(if fallback_id == instance {
            error.into()
        } else {
            format!("{error}. {}", describe(fallback_id, &blocked)).into()
        });
    }
    Ok(Some((fallback, fallback_provider)))
}

fn image_sizes(attachments: &[Value]) -> impl Iterator<Item = u64> {
    attachments.iter().filter(|attachment| attachment["type"] == "image")
        .map(|attachment| attachment["sizeBytes"].as_u64().unwrap_or(0))
}

/// The composer context a browser sent with the message (`context`, or `initialMessage.context`
/// on a launch), bound to the stored attachments.
fn message_context(browser: &BrowserIds, stored: &[Value]) -> Result<Option<Value>> {
    let input = browser.input;
    input.get("context").or_else(|| input["initialMessage"].get("context"))
        .filter(|context| !context.is_null())
        .map(|sent| context::bind(sent, browser.attachments, stored))
        .transpose()
}

fn records(context: Option<&Value>) -> &[Value] {
    context.and_then(|context| context["records"].as_array()).map_or(&[], Vec::as_slice)
}

/// Node's `completeSourcePlan`: the message that implements a proposed plan settles it.
fn implement_plan(tx: &Transaction, source: &Value, project: &str, run: Option<&str>, at: &str) -> Result<()> {
    let (Some(thread), Some(plan)) = (source["threadId"].as_str(), source["planId"].as_str()) else {
        return Err("Invalid sourcePlanRef".into());
    };
    let (raw, source_project): (String, String) = tx.query_row(
        "SELECT p.payload_json,t.project_id FROM orchestration_v2_projection_plans p
         JOIN orchestration_v2_projection_threads t ON t.thread_id=p.thread_id
         WHERE p.thread_id=?1 AND p.plan_id=?2 AND p.kind='proposed_plan'",
        [thread, plan], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?.ok_or_else(|| format!("Proposed plan {plan} does not exist on thread {thread}."))?;
    if source_project != project {
        return Err(format!("Proposed plan {plan} belongs to a different project.").into());
    }
    let mut artifact: Value = serde_json::from_str(&raw)?;
    if artifact["status"] != "active" {
        return Err(format!("Proposed plan {plan} is not active.").into());
    }
    artifact["status"] = "completed".into();
    tx.execute("UPDATE orchestration_v2_projection_plans SET status='completed',payload_json=?2 WHERE plan_id=?1",
        params![plan, artifact.to_string()])?;
    projection::event(tx, thread, artifact["runId"].as_str(), "plan.updated", &artifact, at)?;
    if let Some(rid) = run {
        let (tid, raw): (String, String) = tx.query_row(
            "SELECT thread_id,payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [rid], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut payload: Value = serde_json::from_str(&raw)?;
        payload["sourcePlanRef"] = source.clone();
        tx.execute("UPDATE orchestration_v2_projection_runs SET payload_json=?2 WHERE run_id=?1",
            params![rid, payload.to_string()])?;
        projection::event(tx, &tid, Some(rid), "run.updated", &payload, at)?;
    }
    Ok(())
}

fn submit_tx(
    tx: &Transaction, dir: &Path, tool: &str, args: &Value, scopes: &[String], ceiling: &str,
    plan_only: bool, browser: Option<&BrowserIds>, claimed: &mut ClaimedAttachments,
    mut workspace: Option<&mut setup_script::Launch>, principal: Option<&McpPrincipal>,
    authorized: &dyn Fn() -> bool,
) -> Result<Value> {
    let plan = match prepare_submission(tx, dir, tool, args, scopes, ceiling, plan_only, browser, false)? {
        PreparedSubmission::Replay(result) => return Ok(result),
        PreparedSubmission::New(plan) => plan,
    };
    let SubmitPlan { thread: tid, project, title, selection, mode, provider, prompt, active, request_key, interaction } = plan;
    let at = now();
    let mut setup = None;
    if let Some(title) = &title {
        let workflow = browser.is_some_and(|browser| browser.workflow_origin.is_some());
        let root: String = tx.query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id=?1",
            [&project], |row| row.get(0),
        )?;
        let root = Path::new(&root);
        let existing = browser.and_then(|b| b.worktree);
        let scratch = crate::serve::managed_projects::is_scratch_project(dir, root);
        // Node gives each new No project thread a folder of its own. The project has no
        // repository, so a worktree asked for there means the same.
        let own_folder = (scratch
            && existing.is_none()
            && matches!(args["workspaceStrategy"]["type"].as_str(), None | Some("root" | "worktree")))
        .then(|| {
            let text = prompt.as_deref().unwrap_or(title);
            crate::serve::managed_projects::claim_thread_folder(root, &tid, text, &at[..10])
        })
        .transpose()?;
        let workflow_workspace = if workflow && own_folder.is_none() {
            workflow::prepare_workspace(tx, &project, &args["workspaceStrategy"])?
        } else {
            None
        };
        let no_strategy = Value::Null;
        let strategy = if workflow_workspace.is_some() || own_folder.is_some() {
            &no_strategy
        } else {
            &args["workspaceStrategy"]
        };
        if existing.is_none() && strategy["type"] == "worktree" {
            let launch = workspace.as_deref_mut().ok_or("Missing project launch worktree")?;
            let asked = launch_worktree::asked(
                tx, dir, principal, browser, &mode, interaction,
            )?;
            launch.tracked = Some(tid.clone());
            launch.checkout = Some(launch_worktree::Checkout::create(
                tx, dir, &tid, &project, root, strategy,
                browser.is_some_and(|b| b.scheduled.is_some()), asked, authorized,
            )?);
        }
        if let Some((path, branch)) = existing
            && let Some(launch) = workspace.as_deref_mut()
        {
            crate::worktree_setup::begin(&tid, Some(branch), None, &["setup-script", "agent"]);
            crate::worktree_setup::prepared(&tid, branch, &path.to_string_lossy());
            launch.tracked = Some(tid.clone());
        }
        // Node waits on the script only for a worktree its launch prepared or reused.
        let observed = existing.is_some() || workspace.as_deref().is_some_and(|launch| launch.checkout.is_some());
        let (worktree, branch) = existing.or_else(|| workspace.as_deref().and_then(|launch| launch.checkout.as_ref())
            .map(launch_worktree::Checkout::location)).unzip();
        let worktree = match strategy["worktreePath"].as_str() {
            Some(path) if strategy["type"] == "existing_worktree" && worktree.is_none() => {
                let path = Path::new(path);
                // Another No project thread's folder is shared as it is.
                let shared = scratch
                    && path.is_dir()
                    && path.parent().is_some_and(|parent| {
                        crate::serve::managed_projects::same_folder(parent, root)
                    });
                if !shared {
                    launch_worktree::existing(root, path)?;
                }
                Some(path)
            }
            _ => worktree.or(own_folder.as_deref()),
        };
        let branch = branch.or_else(|| strategy["branch"].as_str());
        let current_branch = (branch.is_none() && workflow_workspace.is_none()).then(|| {
            git_project_value(worktree.unwrap_or(root), &["symbolic-ref", "--short", "HEAD"]).ok()
        }).flatten();
        if !authorized() {
            return Err("Missing orchestration permission".into());
        }
        let (worktree, branch) = match &workflow_workspace {
            Some((path, branch)) => (path.as_deref(), branch.as_deref()),
            None => (worktree, branch.or(current_branch.as_deref())),
        };
        // An agent below full access doesn't run the project's own commands, as in Node.
        if let Some(path) = worktree.filter(|_| ceiling == "full-access") {
            setup = setup_script::plan(tx, dir, &project, &tid, path, observed)?;
        }
        projection::create_thread(tx, &tid, &project, title, &selection, provider, &mode,
            interaction,
            browser.map_or("mcp", |b| b.source),
            browser.and_then(|b| b.scheduled.map(|task| task.created_by).or(b.workflow_origin.map(|_| "system"))),
            worktree, branch, browser.and_then(|b| b.workflow_origin), &at)?;
    }
    let env = fs::read_to_string(dir.join("environment-id"))?;
    let link = format!("https://app.t3.codes/threads/{}/{}", env.trim(), tid);
    let mut out = json!({"threadId":tid,"link":link,"runId":null,"status":null});
    if let Some(text) = prompt.as_deref() {
        tx.execute("INSERT OR IGNORE INTO native_provider_threads(thread_id) VALUES (?1)", [&tid])?;
        let status = if active || worker::is_load_gated() {
            "queued"
        } else {
            "preparing"
        };
        let rid = id();
        let mid = browser.and_then(|b|b.message).map(str::to_owned).unwrap_or_else(id);
        claimed.publish()?;
        if let Some(seed) = browser.and_then(|b| b.title_seed).filter(|_| title.is_none()) {
            projection::seed_title(tx, &tid, &rid, seed, &at)?;
        }
        let context = browser.map(|b| message_context(b, &claimed.metadata)).transpose()?.flatten();
        let prompt = context::provider_text(text, records(context.as_ref()));
        if provider == "claudeAgent" && image_sizes(&claimed.metadata).next().is_some()
            && claimed.metadata.iter().any(|attachment| attachment["type"] == "file") {
            let (prompt, _) = provider_inputs(dir, &tid, prompt.clone(), &claimed.metadata, None)?;
            provider_run::check_claude_image_budget(&prompt, image_sizes(&claimed.metadata))?;
        }
        let source = browser.map_or("mcp", |b| b.source);
        let fresh = args["freshContext"] == true;
        let output_schema = args.get("outputSchema");
        let requested = args["mode"].as_str().unwrap_or("auto");
        let send_mode = if fresh || output_schema.is_some() { "queue" } else { requested };
        let restart = send_mode == "restart";
        let steer = send_mode == "steer" || (browser.is_none() && send_mode == "auto");
        let target = if active && args["design"] != true && (restart || steer) {
            control::active_codex(tx, &tid)?.filter(|(_, current)| {
                browser.is_none() || current == &selection
                    || (restart && current["instanceId"] == selection["instanceId"])
            })
        } else {
            None
        };
        if browser.is_none() && matches!(send_mode, "steer" | "restart") && target.is_none() {
            return Err(format!("No active provider turn available for {send_mode}").into());
        }
        let delivery = target.filter(|_| restart || !text.trim_start().starts_with('/'));
        // A browser command can arrive after its target has settled.
        if let Some(target) = browser.filter(|browser| browser.input["deliveryIntent"].is_null())
            .and_then(|browser| browser.input["dispatchMode"]["targetRunId"].as_str())
            && delivery.as_ref().is_none_or(|(rid, _)| rid != target)
            && !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs
                 WHERE thread_id=?1 AND run_id=?2 AND
                   (status='completed' OR (?3 AND status NOT IN ('preparing','starting','running','waiting'))))",
                params![tid, target, restart], |row| row.get::<_, bool>(0),
            )?
        {
            return Err("The requested run is no longer available for active delivery".into());
        }
        if let Some((target, current)) = delivery {
            projection::message(tx, &tid, &target, &mid, "user", source, text,
                &claimed.metadata, context.as_ref(), None, browser.and_then(|b|b.agent).map(|agent|agent.sender), &at)?;
            if restart {
                let replacement = if browser.is_none() { &current } else { &selection };
                tx.execute("INSERT INTO native_provider_restarts(run_id,message_id,prompt,selection)
                            VALUES (?1,?2,?3,?4)",params![target, mid, prompt, replacement.to_string()])?;
            } else {
                control::enqueue_steer(tx, &tid, &target, &mid, &prompt, &at)?;
            }
            out["runId"] = target.into();
            out["status"] = "running".into();
            out["messageId"] = mid.into();
            out["delivery"] = if restart { "restarted" } else { "steered" }.into();
        } else {
            projection::create_run(tx, &tid, &rid, &mid, &selection, provider, status, fresh, output_schema, &at)?;
            projection::message(tx,&tid,&rid,&mid,"user",browser.map_or("mcp",|b|b.source),text,&claimed.metadata,context.as_ref(),browser.and_then(|b|b.scheduled),browser.and_then(|b|b.agent).map(|agent|agent.sender),&at)?;
            if title.is_some() && browser.is_some_and(|browser| browser.input["generateTitle"] == true) {
                title::begin(tx, &tid, &rid, &at)?;
            }
            tx.execute("INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state) VALUES (?1,?2,?3,?4,?5,?6,'queued')",params![rid,tid,project,selection.to_string(),mode,prompt])?;
            if let Some(setup) = setup.as_mut() {
                setup.hold(tx, &rid)?;
            }
            if browser.and_then(|b| b.scheduled).is_some_and(|task| task.fresh_session) {
                tx.execute("INSERT INTO native_provider_fresh_sessions(run_id) VALUES(?1)", [&rid])?;
            }
            if args["design"] == true && !text.trim_start().starts_with('/') {
                let selected = crate::design::selection(dir, &project)?
                    .ok_or("Select a design system for this project before sending a design turn.")?;
                tx.execute("INSERT INTO native_provider_design(run_id,selection) VALUES (?1,?2)",
                    params![rid, serde_json::to_string(&selected)?])?;
            }
            out["runId"] = rid.into();
            out["status"] = status.into();
            if title.is_none() {
                out["messageId"] = mid.into();
                out["delivery"] = if status == "queued" { "queued" } else { "started" }.into();
            }
        }
    }
    if let Some(source) = browser.map(|browser| &browser.input["sourcePlanRef"]).filter(|source| !source.is_null()) {
        implement_plan(tx, source, &project, out["runId"].as_str(), &at)?;
    }
    if let Some(launch) = workspace {
        launch.ready(setup)?;
    }
    if title.is_some() {
        out["projectId"] = project.into();
        out["modelSelection"] = selection;
    }
    if browser.is_some() {
        let sequence: i64 = tx.query_row(
            "SELECT max(sequence) FROM orchestration_events
             WHERE stream_id=?1 AND aggregate_kind='thread' AND application_event_version=2",
            [&tid], |row| row.get(0),
        )?;
        out["sequence"] = sequence.into();
    }
    if let Some(key) = request_key {
        let receipt_input = browser.map_or(args, |browser| browser.input);
        save_receipt(tx, &key, receipt_input, &out)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {

    #[test]
    fn resolves_enabled_remaining_builtin_adapters() {
        for (kind, executable) in [
            ("cursor", "cursor-agent"),
            ("opencode", "opencode"),
            ("pi", "pi"),
            ("muse", "muse"),
        ] {
            let settings = serde_json::json!({
                "providerInstances":{"fixture":{"driver":kind,"enabled":true}}
            });
            let (provider, binary) = super::driver(&settings, "fixture").unwrap();
            assert_eq!(provider.driver(), kind);
            assert_eq!(binary, std::path::Path::new(executable));
            assert!(super::driver(&serde_json::json!({}), kind).is_err());
        }
    }

    use super::*;

    #[test]
    fn resolve_auto_selection_routes_prompt_when_model_is_auto() {
        let mut selection = json!({"instanceId":"codex","model":"auto"});
        resolve_auto_selection(
            &mut selection,
            Provider::Codex,
            "codex",
            Some("Summarize this note"),
            false,
        );
        assert_eq!(
            selection,
            json!({"instanceId":"codex","model":"gpt-6-luna","options":[{"id":"reasoningEffort","value":"low"}]})
        );

        let mut design_selection = json!({"instanceId":"claudeAgent","model":"auto"});
        resolve_auto_selection(
            &mut design_selection,
            Provider::Claude,
            "claudeAgent",
            Some("Sketch a layout"),
            true,
        );
        assert_eq!(
            design_selection,
            json!({"instanceId":"claudeAgent","model":"opus","options":[{"id":"effort","value":"high"}]})
        );

        let mut explicit = json!({"instanceId":"codex","model":"gpt-6.1-sol"});
        resolve_auto_selection(
            &mut explicit,
            Provider::Codex,
            "codex",
            Some("Summarize this note"),
            false,
        );
        assert_eq!(explicit, json!({"instanceId":"codex","model":"gpt-6.1-sol"}));

        let mut no_prompt = json!({"instanceId":"codex","model":"auto"});
        resolve_auto_selection(&mut no_prompt, Provider::Codex, "codex", None, false);
        assert_ne!(no_prompt["model"], "auto");
    }

    #[test]
    fn retry_busy_retries_sqlite_busy_and_respects_stop_and_non_busy() {
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        let value = retry_busy(&stop, || {
            attempts += 1;
            if attempts < 3 {
                return Err(Box::new(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("database is locked".into()),
                )));
            }
            Ok(42)
        })
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(attempts, 3);

        let mut non_busy_attempts = 0;
        let err = retry_busy(&stop, || -> Result<()> {
            non_busy_attempts += 1;
            Err("not busy".into())
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "not busy");
        assert_eq!(non_busy_attempts, 1);

        stop.store(true, Ordering::Release);
        let mut stopped_attempts = 0;
        let err = retry_busy(&stop, || -> Result<()> {
            stopped_attempts += 1;
            Err(Box::new(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_LOCKED),
                None,
            )))
        })
        .unwrap_err();
        assert!(is_sqlite_busy(err.as_ref()));
        assert_eq!(stopped_attempts, 1);
    }
}
