use crate::{
    forge_urls::canonical_repository_path,
    serve::{
        attachments,
        auth::{Authority, McpPrincipal},
    },
    workflow_host::Host,
};
use axum::{
    Json,
    body::to_bytes,
    extract::Request,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Arc, time::Duration};
mod html_browser;
mod html_render;
mod interrupt;
pub(crate) mod access;
mod configure;
mod environment;
mod links;
pub(crate) mod mcp_servers;
pub(crate) mod forward;
pub(crate) mod link_origin;
mod preview_tabs;
mod pull_requests;
mod queue;
mod requests;
mod search;
pub(crate) mod tool_search;
mod threads;
pub(crate) use threads::text_boundary;
mod transfer;
mod project;
mod worktree;

pub(crate) use search::client as client_thread_search;

use crate::serve::issues::mcp as issue_tools;
const TOOLS: &[(&str, &str)] = &[
    ("t3_project_list", "List projects. Pages can shift."),
    ("t3_project_read", "Read one project: workspace and saved scripts."),
    ("t3_project_create", "Register a project folder. `createWorkspaceRootIfMissing` creates it; a registered folder is rejected. No `workspaceRoot`: makes a git repo from `title` with README, icon, first commit (`commitError` on failure; project still exists). Clone first with `t3_project_clone` if needed."),
    ("t3_project_update", "Update one project's settings. Omitted fields are unchanged."),
    ("t3_project_delete", "Delete one project. Nonempty needs `force: true`. Folder on disk stays."),
    ("t3_project_clone", "Clone a repository (`destinationPath` new or empty). Register after with `t3_project_create`, with the same `environmentId`."),
    ("t3_thread_list", "List threads in a project."),
    ("t3_thread_read", "Read a thread and its timeline."),
    ("t3_thread_search", "Search active threads by metadata and message text."),
    ("t3_queue", "List, read, edit, cancel, reorder, or promote a queued message to steer an active turn."),
    ("t3_thread_wait", "Wait for a thread or a specific run."),
    ("t3_worktree_status", "Report this thread's worktree: attached or not, path, branch, project root, and the `startFromOrigin` default. Check before `t3_worktree_handoff`."),
    ("t3_worktree_list", "List branch refs and checkout paths for a thread's workspace. Omit `threadId` for this thread. Detached worktrees with no branch are left out."),
    ("t3_thread_launch","Start a thread in a project."),
    ("t3_thread_send","Send a message to a thread."),
    ("t3_thread_interrupt","Interrupt a top-level thread's running turn. No `runId`: newest running turn. No effect when idle. For a delegate, use `task_cancel`."),
    ("t3_workflow_stop","Stop a running Claude workflow in a thread. `subagentId`: coordinator from `t3_thread_read` 'activity'. Stops only the workflow, not the thread."),
    ("t3_thread_organize", "Pin, snooze, settle, archive, or mark a thread unread. Omit `threadId` for this thread. `snooze` needs `snoozedUntil`. Settling this thread applies at turn end. A failed turn or queued message leaves it active."),
    ("t3_pending_request", "Pending user questions in a thread. Omit `threadId` for this thread. list: their ids; approvals are not listed. read: one by `requestId`. respond: answer one with `answers`; this cannot approve a permission request."),
    ("t3_thread_transfer", "Move context between threads. Omit `threadId` for this thread. fork: copy it from `sourcePoint` (default latest stable run) into a new thread with the same setup; no turn runs yet. merge_back: merge it from `sourcePoint` into a related `targetThreadId` in the same project. status: its context transfers."),
    ("t3_thread_configure", "Read a thread's provider, model, and modes, or set its provider, model, and options with `modelSelection`. Omit `threadId` for this thread. Permission modes stay. Values from `orchestrator_capabilities`."),
    ("t3_thread_update", "Rename a thread (`action:'rename'` with `title`) or regenerate its title. Omit `threadId` for this thread. Workspace and branch cannot change here."),
    ("create_threads", "Create new top-level threads in this checkout. Not delegation. One thread or its own worktree: `t3_thread_launch`. Project, branch, and worktree inherit."),
    ("request_secret", "Ask for secrets in a private card, one value per single-line input; never combine values in one. Open it, don't offer it. Returns one-use `secretRef`, or `delivery: \"file\"` a file read only in its command, e.g. `adb pair <ip:port> \"$(cat <file>)\"`. Asked how: call now. Sign-in link: `url`. Pasted secret for child/script: `value`. Never from an old thread."),
    ("orchestrator_capabilities", "List providers, models, options, and runtime modes for `delegate_task`. Short list. `search` finds others. Any catalog model works."),
    ("delegate_task", "Start one child agent with only `task`. No parent history. Separate checkout or PR per child: `isolation:'worktree'`. Keep `taskId` for `task_status` and `task_cancel`. No secrets in `task`."),
    ("task_status", "Read one delegated task you started. Do not call it on a running task before its completion wakes you. `workState`: working, waiting_for_children, result_available. A finished turn with live child work is not done. `summary`: final result. Reading it marks it delivered."),
    ("task_cancel", "Stop one delegated task by `taskId`. Stops its running and queued turns, its delegates, and its PR watches, including later runs in its child thread. A finished task keeps its result."),
    ("t3_thread_import", "Create a thread here that continues a conversation handed off from another T3 Code environment. `messages` become its history; `continuationPrompt` starts its first run. A retry with the same `source` returns the same thread."),
    ("t3_submit_output", "Submit JSON matching the output schema requested for your current run."),
    ("send_to_user", "Show the user a Markdown message in this thread, exactly as written, before your turn ends. Use it for content the user must read in full mid-turn, such as a draft, a code block, or what a question you are about to ask refers to. Don't repeat it in your reply."),
    ("html_preview", "Check HTML before html_render. Returns PNG, contentHeight, and console output. Self-contained: inline <style> and <script>. Local images as absolute paths are inlined. Remote URLs load as-is. Theme and layout rules are in html_render."),
    ("html_render", "Show a finished HTML page (chart, diagram, mockup) inline in this thread, above your final reply. Do not announce or restate the page. Frame fits height to 20000px. On mobile, content past the given height scrolls. Frame width is reply width (728px desktop, about 360px phones), on the thread background. Leave html, body, and the outer element with no background color, no outer card, border, banner title, or side padding. This wins over any rule that sets a page background. T3 adds an overridable 8px html gutter for selection rings and shadows. Use fluid widths within it. A box that needs its own background gets 16px padding and var(--radius) corners. Give charts fixed pixel heights. Let content set the height. Do not use vh units or height:100% on html or body. Both are rejected or loop. Use theme CSS variables on :root, not fixed colors: --background, --foreground, --muted, --card, --popover, --secondary, --border, --ring, --primary, --accent, --destructive, --warning, --success, --info, --code-background (most have a matching -foreground; accent, destructive, and warning also have -surface), --chart-1 to --chart-6, --radius, --font-sans, --font-mono. The base sheet sets background, text, and font."),
    ("t3_attachment_prepare_upload", "Get an upload URL. POST the file's exact bytes to `uploadUrl` (else this server's `relativeUrl`), then send via `t3_thread_send_attachments` with the returned `attachmentId`."),
    ("t3_attachment_discard", "Discard a pending upload prepared by this caller."),
    ("t3_thread_send_attachments", "Send uploaded attachments as a new message to a thread. No retry key. Target modes cannot exceed yours. Success does not mean the provider read them or finished."),
    ("t3_workflow", "Read and change durable workflows."),
    ("schedule_task", "Create or update scheduled agent work. Supply prompt and schedule to create; scheduledTaskId edits only supplied fields."),
    ("list_scheduled_tasks", "List scheduled tasks in this thread's project, or all projects for an outside client."),
    ("delete_scheduled_task", "Delete a scheduled task by scheduledTaskId."),
    ("run_scheduled_task_now", "Run a scheduled task now with full access."),
    ("list_thread_issues", "List the issues linked to a thread."),
    ("link_issue", "Link an issue to a thread so T3 Code shows it beside the thread. Link every issue you work on or file."),
    ("unlink_issue", "Remove an issue link from a thread. The issue itself is not changed."),
    ("t3_theme_read", "Read T3 Code's own themes and the guide to restyle it: color roles and CSS selectors. Call before `t3_theme_set`."),
    ("t3_environment_read", "Read this server's identity and preferences."),
    ("t3_environment_preferences_update", "Update environment-wide preferences. Live full-access or default caller thread only. Omitted fields are unchanged; `customInstructions: ''` clears it."),
    ("t3_environment_links", "List linked environments (the user's other machines) and whether each answers now. Pass one's `environmentId` to a tool to act there; `delegate_task` takes `target.environmentId`. Expired: link it again with `t3_environment_link`."),
    ("t3_environment_link", "Ask the user to link another machine, in a card. For a machine the user names that is not linked. Pass `hint` from their words, `environmentId` when one names it (already linked: returns `linked`), `url` only when the user gave an address. Returns `pending`; the outcome arrives as a message in this thread. Do not wait, poll, or call it again to check. Never ask for a pairing code in chat."),
    ("t3_thread_handoff", "Move THIS thread with its code and edits. Call this even if the destination is unlinked or unknown: the move card handles linking. Stop at a safe point when the user is leaving. `environmentId` suggests a machine. Call this instead of asking in chat, then end your turn. Put remaining work in `continuationPrompt`."),
    ("t3_environment_unlink", "Forget a linked environment. Its session on that machine ends too when the machine answers."),
    ("t3_mcp_servers_read", "List the MCP servers this environment gives agents, or with `projectId` that project's own entries. A secret shows as `{ stored }`."),
    ("t3_mcp_server_update", "Add, replace or remove (`server: null`) an MCP server this environment gives agents. Live full-access or default caller only. `command` (+ `args`, `env`) or `url` (+ `headers`, `oauth` for a client the user registered with a server that needs one, such as Google's). Values are saved as written, so a secret is `${ENV_VAR}`, `{ secretRef, prefix? }` from `request_secret`, or `{ stored: true }` to keep one. With `projectId`, that project only; there `{ enabled }` alone switches the environment's server."),
    ("t3_theme_set", "Restyle T3 Code itself, only when the user asks. With `theme`, publish it as `themeId` (same id updates it) and switch this server's web app and this machine's desktop app to it, not remote desktop apps. Without `theme`, switch to a built-in or published `themeId`. `appearance` sets light, dark, or system mode. Live full-access or default caller thread only."),
];
fn tool_schema(name: &str) -> Value {
    if pull_requests::serves(name) {return pull_requests::schema(name)}
    if issue_tools::serves(name) {return issue_tools::schema(name)}
    if preview_tabs::serves(name) {return preview_tabs::schema(name)}
    if matches!(name,"schedule_task"|"list_scheduled_tasks"|"delete_scheduled_task"|"run_scheduled_task_now") {return crate::serve::scheduled_tasks::mcp::schema(name)}
    let integer = json!({"type":"integer"});
    let string = json!({"type":"string"});
    let mut props = json!({});
    let mut required = vec![];
    match name {
        "t3_worktree_status" => {}
        "list_thread_issues" => {
            props = json!({"threadId":{"type":"string","description":"Thread to act on. Omit for this thread."}});
        }
        "link_issue" | "unlink_issue" => {
            props = json!({"url":{"type":"string","description":"The issue's web URL. Preferred when you have it."},
                "key":{"type":"string","description":"The issue's key in the project's tracker, such as its number."},
                "projectId":{"type":"string","description":"Project whose tracker holds key. Defaults to this thread's project."},
                "threadId":{"type":"string","description":"Thread to act on. Omit for this thread."}});
        }
        "t3_project_read" | "t3_project_delete" => {
            props = json!({"environmentId":string,"projectId":string});
            required.push("projectId");
            if name == "t3_project_delete" {
                props["force"] = json!({"type":"boolean"});
            }
        }
        "t3_project_create" | "t3_project_update" => {
            let model = json!({"type":["object","null"]});
            let objects = json!({"type":"array","items":{"type":"object"}});
            props = json!({
                "environmentId": string,
                "title": string,
                "workspaceRoot": string,
                "defaultModelSelection": model,
                "scripts": objects,
                "trackedFolders": objects,
            });
            if name == "t3_project_create" {
                props["createWorkspaceRootIfMissing"] = json!({"type":"boolean"});
                required.push("title");
            } else {
                props["projectId"] = string.clone();
                props["autoPull"] = json!({"type":"boolean"});
                props["projectIcon"] = json!({"type":["object","null"]});
                props["faviconPath"] = json!({"type":["string","null"]});
                props["defaultThreadEnvMode"] = json!({"type":["string","null"],"enum":["local","worktree",null]});
                props["pinned"] = json!({"type":"boolean"});
                props["archived"] = json!({"type":"boolean","description":"Threads and files are kept."});
                props["trackedFolders"]["description"] = "Extra folders by absolute path. Replaces the whole list.".into();
                required.push("projectId");
            }
        }
        "t3_project_clone" => {
            for key in ["environmentId", "repository", "remoteUrl", "destinationPath"] {
                props[key] = string.clone();
            }
            props["provider"] = string.clone();
            props["protocol"] = json!({"type":"string","enum":["auto","ssh","https"]});
            required.push("destinationPath");
        }
        "t3_worktree_list" => {
            props = json!({
                "threadId": string,
                "query": {"type":"string","minLength":1,"maxLength":4096},
                "cursor": {"type":"integer","minimum":0},
                "limit": {"type":"integer","minimum":1,"maximum":200},
                "refKind": {"type":"string","enum":["all","local","remote"]},
                "includeMatchingRemoteRefs": {"type":"boolean"},
            });
        }
        "t3_attachment_prepare_upload" => {
            let upload = |kind, mime, max| json!({
                "type":"object",
                "properties":{
                    "type":{"const":kind},
                    "name":{"type":"string","minLength":1,"maxLength":255},
                    "mimeType":mime,
                    "sizeBytes":{"type":"integer","minimum":1,"maximum":max}
                },
                "required":if kind == "file" {
                    vec!["type", "name", "mimeType", "sizeBytes"]
                } else {
                    vec!["name", "mimeType", "sizeBytes"]
                }
            });
            props["upload"] = json!({"oneOf":[
                upload("image", json!({"enum":["image/gif","image/jpeg","image/png","image/webp"]}), attachments::MAX_IMAGE_BYTES),
                upload("file", json!({"type":"string","minLength":1,"maxLength":100}), attachments::MAX_FILE_BYTES)
            ]});
            required.push("upload");
        }
        "t3_attachment_discard" => {
            props["attachmentId"] = json!({"type":"string","minLength":1,"maxLength":256});
            required.push("attachmentId");
        }
        "t3_thread_send_attachments" => {
            props["threadId"] = string.clone();
            props["message"] = json!({"type":"string","maxLength":120000});
            props["attachments"] = json!({"type":"array","minItems":1,"maxItems":8,"items":{
                "type":"object",
                "properties":{
                    "type":{"enum":["image","file"]},"id":string,"name":string,"mimeType":string,
                    "sizeBytes":integer
                },
                "required":["type","id","name","mimeType","sizeBytes"]
            }});
            required.push("attachments");
        }
        "t3_workflow" => {
            for k in [
                "action",
                "key",
                "workflow",
                "runId",
                "idempotencyKey",
                "wait",
                "channel",
                "kind",
                "reason",
                "status",
                "tag",
                "subject",
                "signalId",
            ] {
                props[k] = string.clone()
            }
            props["value"] = json!({});
            props["input"] = json!({});
            required.push("action");
        }
        "t3_thread_read" => {
            for k in ["threadId", "view", "itemId"] {
                props[k] = string.clone()
            }
            for k in [
                "textOffset",
                "afterPosition",
                "beforePosition",
                "maxCharsPerItem",
                "runLimit",
                "limit",
            ] {
                props[k] = integer.clone()
            }
            required.push("threadId");
        }
        "t3_thread_launch"|"t3_thread_send"=>{
            let key=if name=="t3_thread_launch"{"projectId"}else{"threadId"};
            props[key]=string.clone();props["message"]=string.clone();props["design"]=json!({"type":"boolean"});
            props["clientRequestId"]=string.clone();props["outputSchema"]=json!({"type":"object"});
            if name=="t3_thread_launch"{
                props["title"]=string.clone();props["modelSelection"]=json!({"type":"object"});props["workspaceStrategy"]=json!({"type":"object"});props["generateTitle"]=json!({"type":"boolean"});
                props["routingTier"] = json!({"type":"string","enum":["fast","balanced","deep"]});
            }
            else{props["mode"]=string.clone();props["freshContext"]=json!({"type":"boolean"});}
            required.extend([key,"message"]);
        }
        "t3_workflow_stop" => {
            for key in ["environmentId", "threadId", "subagentId"] {
                props[key] = string.clone();
            }
            required.extend(["threadId", "subagentId"]);
        }
        "t3_theme_read" => {
            props["themeId"] = json!({"type":"string","pattern":"^(?!(?:system|light|dark)$)[a-z0-9](?:[a-z0-9-]{0,47})$","description":"Also return this published theme's file."});
        }
        "t3_environment_link" => {
            props["environmentId"] = json!({"type":"string","description":"The machine, when known, e.g. from a mentioned machine. Otherwise the user picks it in the card."});
            props["url"] = json!({"type":"string","description":"Only an address the user gave: https, Tailscale, LAN or loopback. Never guess one."});
            props["hint"] = json!({"type":"string","description":"The user's words for the machine, e.g. \"vps\". Preselects it in the card."});
            props["reason"] = json!({"type":"string","description":"One sentence for the card."});
            props["requestedAccess"] = json!({"type":"string","enum":["read-only","approval-required","auto-accept-edits","auto","full-access"],"description":"Suggested access. The user picks; default approval-required."});
            props["clientRequestId"] = json!({"type":"string","maxLength":256});
        }
        "t3_thread_handoff" => {
            props["environmentId"] = json!({"type":"string","description":"Suggested machine, linked or not. Omit to let the user pick."});
            props["projectId"] = json!({"type":"string","description":"That environment's project; omit for the one with this thread's repository."});
            props["continuationPrompt"] = json!({"type":"string","minLength":1,"maxLength":120000});
        }
        "t3_environment_unlink" => {
            props["environmentId"] = json!({"type":"string","description":"The linked environment to forget, from t3_environment_links."});
            required.push("environmentId");
        }
        "t3_environment_read" => {
            props["environmentId"] = string.clone();
        }
        "t3_environment_preferences_update" => {
            props["environmentId"] = string.clone();
            props["defaultThreadEnvMode"] = json!({"enum":["local","worktree",null]});
            props["newWorktreesStartFromOrigin"] = json!({"type":"boolean"});
            props["enableProviderUpdateChecks"] = json!({"type":"boolean"});
            props["backgroundActivity"] = json!({"type":"object","properties":{
                "profile":{"enum":["balanced","performance","battery-saver"]}
            },"required":["profile"]});
            props["sourceControlWritingStyle"] = json!({"type":"object","properties":{
                "mode":{"enum":["repo_conventions","conventional_commits","custom"]},
                "customInstructions":{"type":"string"},
                "followChangeRequestTemplates":{"type":"boolean"}
            }});
        }
        "t3_mcp_servers_read" | "t3_mcp_server_update" => {
            props["environmentId"] = string.clone();
            props["projectId"] = string.clone();
            if name == "t3_mcp_server_update" {
                let value = json!({"anyOf":[{"type":"string"},
                    {"type":"object","properties":{"secretRef":{"type":"string"},"prefix":{"type":"string"}},"required":["secretRef"]},
                    {"type":"object","properties":{"stored":{"type":"boolean","enum":[true]}},"required":["stored"]}]});
                let record = json!({"type":"object","additionalProperties":value});
                props["name"] = json!({"type":"string","maxLength":48,"pattern":"^[a-z][a-z0-9_-]*$"});
                props["server"] = json!({"anyOf":[{"type":"object","properties":{
                    "enabled":{"type":"boolean"},
                    "command":{"type":"string"},
                    "args":{"type":"array","items":{"type":"string"}},
                    "env":record,
                    "url":{"type":"string"},
                    "headers":record,
                    "oauth":{"type":"object","properties":{"clientId":{"type":"string"},"clientSecret":value},"required":["clientId"]}
                }},{"type":"null"}]});
                required.extend(["name", "server"]);
            }
        }
        "t3_theme_set" => {
            props["themeId"] = json!({"type":"string","pattern":"^(?!(?:system|light|dark)$)[a-z0-9](?:[a-z0-9-]{0,47})$"});
            props["theme"] = json!({"type":"object","properties":{
                "version":{"type":"number","enum":[1]},
                "name":{"type":"string","maxLength":48},
                "appearance":{"type":"string","enum":["light","dark"]},
                "canvas":{"type":"string"},
                "accent":{"type":"string"},
                "colors":{"type":"object","additionalProperties":{"type":"string"}},
                "variants":{"type":"object"},
                "css":{"type":"string","maxLength":100000}
            },"required":["name","appearance"]});
            props["appearance"] = json!({"type":"string","enum":["light","dark","system"]});
        }
        "send_to_user" => {
            props["message"] = json!({"type":"string","minLength":1,"maxLength":4000,"description":"Markdown, shown verbatim."});
            required.push("message");
        }
        "t3_submit_output" => {
            props["json"] = string.clone();
            required.push("json");
        }
        "t3_thread_organize" => {
            for key in ["environmentId", "threadId", "snoozedUntil"] {
                props[key] = string.clone();
            }
            props["action"] = json!({"type":"string","enum":["pin","unpin","snooze","unsnooze","settle","unsettle","archive","unarchive","mark_unread"]});
            required.push("action");
        }
        "t3_thread_configure" => {
            props["environmentId"] = string.clone();
            props["threadId"] = string.clone();
            props["modelSelection"] = json!({"type":"object"});
        }
        "t3_thread_update" => {
            for key in ["environmentId", "threadId"] {
                props[key] = string.clone();
            }
            props["action"] = json!({"type":"string","enum":["rename","regenerate_title"]});
            props["title"] = json!({"type":"string","minLength":1,"maxLength":512,"description":"New concise display title. Required only when action is rename."});
            props["clientRequestId"] = json!({"type":"string","minLength":1,"maxLength":256,"description":"Stable idempotency key to reuse when retrying this mutation."});
            required.push("action");
        }
        "html_preview" => {
            props["path"] = json!({"type":"string","description":"Absolute .html file path."});
            props["html"] = json!({"type":"string","minLength":1,"maxLength":512000,"description":"Inline HTML."});
            props["width"] = json!({"type":"integer","description":"CSS pixels, 240 to 1600. Default 728. Use about 390 for phones."});
            props["appearance"] = json!({"type":"string","enum":["dark","light"],"description":"Override viewer mode."});
        }
        "html_render" => {
            props["path"] = json!({"type":"string","description":"Absolute .html file path."});
            props["html"] = json!({"type":"string","minLength":1,"maxLength":512000,"description":"Inline HTML."});
            props["title"] = json!({"type":"string","minLength":1,"maxLength":200});
            props["height"] = json!({"type":"integer","description":"Frame height in CSS pixels, 80 to 2000."});
            required.extend(["title", "height"]);
        }
        "t3_thread_search" => {
            props["projectId"] = string.clone();
            props["query"] = json!({"type":"string","minLength":2,"maxLength":200});
            props["limit"] = json!({"type":"integer","minimum":1,"maximum":50});
            required.push("query");
        }
        "t3_pending_request" => {
            props["action"] = json!({"type":"string","enum":["list","read","respond"]});
            for key in ["environmentId", "threadId", "requestId"] {
                props[key] = string.clone();
            }
            props["answers"] = json!({"type":"object"});
            required.push("action");
        }
        "t3_thread_transfer" => {
            props["action"] = json!({"type":"string","enum":["fork","merge_back","status"]});
            for key in ["environmentId", "threadId", "targetThreadId", "title"] {
                props[key] = string.clone();
            }
            props["sourcePoint"] = json!({"type":"object","properties":{
                "type":{"type":"string","enum":["latest_stable","run","checkpoint"]},
                "runId":{"type":"string"},"checkpointId":{"type":"string"}},"required":["type"]});
            required.push("action");
        }
        "t3_thread_import" => {
            props["source"] = json!({"type":"object","properties":{
                "environmentId":{"type":"string"},"threadId":{"type":"string"},
                "handoffId":{"type":"string","maxLength":128}},"required":["environmentId","threadId","handoffId"]});
            props["projectId"] = string.clone();
            props["title"] = json!({"type":"string","maxLength":512});
            props["modelSelection"] = json!({"type":"object","properties":{
                "instanceId":{"type":"string"},"model":{"type":"string"},"options":{}},"required":["instanceId","model"]});
            props["runtimeMode"] = json!({"type":"string","enum":["approval-required","auto-accept-edits","auto","full-access"]});
            props["interactionMode"] = json!({"type":"string","enum":["default","plan"]});
            props["worktreePath"] = string.clone();
            props["branch"] = string.clone();
            props["bundle"] = json!({"type":"object","properties":{
                "attachmentId":{"type":"string"},"branch":{"type":["string","null"]},
                "tip":{"type":"string"},"snapshot":{"type":"string"}},"required":["attachmentId","branch","tip","snapshot"]});
            props["messages"] = json!({"type":"array","maxItems":2000,"items":{"type":"object","properties":{
                "role":{"type":"string","enum":["user","assistant"]},
                "text":{"type":"string","maxLength":200000},
                "createdAt":{"type":"string"}},"required":["role","text","createdAt"]}});
            props["continuationPrompt"] = json!({"type":"string","maxLength":120000});
            required.extend(["source", "projectId", "title", "modelSelection", "messages"]);
        }
        "create_threads" => {
            let inherit = |modes: &[&str]| json!({"type":"string","enum":modes});
            props["threads"] = json!({"type":"array","minItems":1,"maxItems":20,"items":{"type":"object","properties":{
                "prompt":{"type":"string","maxLength":120000},
                "title":{"type":"string","maxLength":512},
                "target":{"type":"object","properties":{
                    "providerInstanceId":{"type":"string","description":"Provider instance id from `orchestrator_capabilities`."},
                    "driverKind":{"type":"string","description":"Prefer `providerInstanceId`."},
                    "model":{"type":"string"},
                    "options":{"description":"Ids vary by provider; see `orchestrator_capabilities`. Given values override inherited. [] or {} clears."}}},
                "runtimeMode":inherit(&["inherit","approval-required","auto-accept-edits","auto","full-access"]),
                "interactionMode":inherit(&["inherit","default","plan"])}}});
            props["clientRequestId"] = json!({"type":"string","maxLength":256});
            required.push("threads");
        }
        "delegate_task" => {
            let choice = |values: &[&str], description: &str| json!({"type":"string","enum":values,"description":description});
            props["task"] = json!({"type":"string","maxLength":120000});
            props["target"] = json!({"type":"object","properties":{
                "providerInstanceId":{"type":"string","description":"Provider instance id from `orchestrator_capabilities`."},
                "driverKind":{"type":"string","description":"Prefer `providerInstanceId`."},
                "model":{"type":"string"},
                "options":{"description":"Ids vary by provider; see `orchestrator_capabilities`. Given values override inherited. [] or {} clears."}}});
            props["title"] = json!({"type":"string","maxLength":512});
            props["role"] = json!({"type":"string","enum":["implementation","research","review","design","test","general"]});
            props["isolation"] = choice(&["shared","worktree"], "'shared' (default): parent checkout. 'worktree': new prepared checkout from the parent commit, for a separate checkout or PR per child. Uncommitted edits stay out.");
            props["mode"] = choice(&["async","wait"], "Default 'async'. 'wait' only if this turn needs the result. A question or approval ends the wait.");
            props["timeoutMs"] = json!({"type":"number","description":"Mode 'wait' only. At most 45 s. A timeout does not cancel the child."});
            props["clientRequestId"] = json!({"type":"string","maxLength":256});
            props["runtimeMode"] = choice(&["inherit","approval-required","auto-accept-edits","auto","full-access"], "Omit unless the user asks for a supervised child. Narrow modes pause for human approval, not read-only. Above yours is rejected.");
            props["interactionMode"] = json!({"type":"string","enum":["inherit","default","plan"]});
            required.push("task");
        }
        "request_secret" => {
            props["label"] = json!({"type":"string","description":"Card title, such as 'GitHub webhook secret'."});
            props["reason"] = json!({"type":"string","description":"What it is for and where to get it. A link goes in `url`."});
            props["url"] = json!({"type":"string","description":"Sign-in or setup page for the value. Shown as a button."});
            props["placeholder"] = string.clone();
            props["delivery"] = json!({"type":"string","enum":["secretRef","file"],"description":"secretRef (default) for a T3 tool; file for a command."});
            props["fields"] = json!({"type":"array","minItems":1,"maxItems":8,"description":"Values only the user has, in one card, e.g. email + password, with delivery \"file\". Returns `files` by name.",
                "items":{"type":"object","properties":{"name":{"type":"string","pattern":"^[A-Za-z][A-Za-z0-9_]{0,31}$"},"label":{"type":"string"},"placeholder":{"type":"string"},
                    "secret":{"type":"boolean","description":"false shows the typed value, e.g. an email."}},"required":["name","label"]}});
            props["value"] = json!({"type":"string","description":"Pasted in this thread; no card."});
            props["timeoutMs"] = json!({"type":"integer","minimum":1000,"maximum":3600000});
            props["clientRequestId"] = json!({"type":"string","maxLength":256,"description":"Retry key."});
            required.extend(["label", "reason"]);
        }
        "orchestrator_capabilities" => {
            props = json!({"environmentId":string,"search":{"type":"string","minLength":1,"maxLength":200,
                "description":"Match model ids and labels. Replaces the short list."}});
        }
        "task_status" | "task_cancel" => {
            props["taskId"] = string.clone();
            required.push("taskId");
            if name == "task_cancel" {
                props["reason"] = json!({"type":"string","maxLength":2000});
                props["clientRequestId"] = json!({"type":"string","maxLength":256});
            }
        }
        "t3_queue" => {
            props["action"] = json!({"type":"string","enum":queue::ACTIONS});
            for key in ["threadId", "queuedRunId", "targetRunId", "text"] {
                props[key] = string.clone();
            }
            props["beforeRunId"] = json!({"type":["string","null"]});
            props["limit"] = json!({"type":"integer","minimum":1,"maximum":100});
            props["cursor"] = json!({"type":"integer","minimum":0});
            required.push("action");
        }
        "t3_thread_interrupt" => {
            props["threadId"] = string.clone();
            props["runId"] = string.clone();
            props["reason"] = json!({"type":"string","maxLength":2000});
            props["clientRequestId"] = string.clone();
            props["stop"] = json!({"type":"boolean","description":"Stop the thread as its Stop button does instead: interrupt its running turn whichever run that is and hold its queued messages. `runId` is then not used."});
            required.push("threadId");
        }
        "t3_thread_wait" => {
            props["threadId"] = string.clone();
            props["runId"] = string;
            props["timeoutMs"] = integer;
            for k in ["untilOutput", "untilDelegatedWorkSettled"] {
                props[k] = json!({"type":"boolean"})
            }
            required.push("threadId");
        }
        _ => {
            props["limit"] = integer.clone();
            props["cursor"] = integer;
            if name == "t3_thread_list" {
                props["projectId"] = string.clone();
                props["titleContains"] = string.clone();
                props["statuses"] = json!({"type":"array","items":string});
                for k in ["snoozed", "settled", "allProjects", "includeSubagents"] {
                    props[k] = json!({"type":"boolean"})
                }
            }
        }
    }
    json!({"type":"object","properties":props,"required":required})
}

/// A link reaches a thread only within its own modes, then only its own link's, in Node's order.
fn assert_link_target(db: &Connection, principal: &McpPrincipal, thread: &str) -> Result<(), String> {
    let coded = |(code, message): (&str, String)| json!({"code":code,"message":message}).to_string();
    if principal.peer_link && let Some(target) = configure::load(db, thread).map_err(coded)? {
        let limits = configure::limits(principal, None);
        return configure::assert_within(db, principal, thread, &target, limits).map_err(coded);
    }
    link_origin::assert_same_link(db, principal, thread)
}
pub(crate) fn may_receive_move(principal: &McpPrincipal) -> bool {
    principal.scopes.iter().any(|s| s == "orchestration:operate")
}
pub(crate) const READ_ONLY_ATTACHMENT: &str =
    "This tool changes the environment, and this MCP client was approved for read-only access.";

/// A moved thread's import is the largest call: 4 MiB of conversation, then its prompt, which
/// escaping can take near 1 MiB. Node sets no limit here.
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;

/// `environment` is this server's descriptor.
pub(crate) async fn handle(authority: Arc<Authority>, principal: McpPrincipal, environment: Value, request: Request) -> Response {
    let dir = authority.dir();
    if request.method() != Method::POST {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let media = request
        .headers()
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next();
    if media != Some("application/json") {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let origin = crate::serve::mcp_public_origin(request.headers());
    let exposure = tool_search::Mode::parse(
        request.headers().get("t3-tool-exposure").and_then(|h| h.to_str().ok()),
    );
    let Ok(bytes) = to_bytes(request.into_body(), MAX_REQUEST_BYTES).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let Ok(msg) = serde_json::from_slice::<Value>(&bytes) else {
        return rpc_error(Value::Null, -32700, "Parse error");
    };
    let id = msg["id"].clone();
    if msg["jsonrpc"] != "2.0" || !msg["method"].is_string() {
        return rpc_error(id, -32600, "Invalid Request");
    }
    let method = msg["method"].as_str().unwrap();
    if msg.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let params = &msg["params"];
    let result = match method {
        "initialize" => {
            let result = json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"t3-code","version":env!("CARGO_PKG_VERSION")}});
            if principal.peer_link {
                let mut response = Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response();
                if let Ok(session) = principal.session_id.parse() {
                    response.headers_mut().insert("mcp-session-id", session);
                }
                return response;
            }
            result
        }
        "ping" => json!({}),
        "tools/list" => {
            let mut tools = listed(dir, &principal);
            if principal.thread_id.is_some()
                && let Some(mode) = exposure
            {
                tools.extend(tool_search::listings());
                tools.retain(|tool| {
                    let name = tool["name"].as_str().unwrap_or_default();
                    authority.tool_exposure.is_listed(&principal.session_id, name, mode)
                });
            }
            json!({"tools":tools})
        }
        "tools/call" => {
            let unwrapped;
            let params = if params["name"] == tool_search::CALL {
                if principal.thread_id.is_none() {
                    return rpc_error(id, -32602, "tool_call requires an active T3 thread session.");
                }
                unwrapped = match tool_search::unwrap(params) {
                    Ok(call) => call,
                    Err(message) => return rpc_error(id, -32602, &message),
                };
                &unwrapped
            } else {
                params
            };
            if params["name"] == tool_search::SEARCH {
                let result = search_tools(&authority, &principal, exposure, &params["arguments"]);
                return match result {
                    Ok(result) => search_reply(id, exposure, result),
                    Err(message) => rpc_error(id, -32602, &message),
                };
            }
            let tool = params["name"].as_str().unwrap_or("").to_owned();
            // Node hides these from a client outside a thread, so it cannot find them, and does
            // not register a thread's own status for such a client.
            if (!TOOLS.iter().any(|(name, _)| *name == tool) && !pull_requests::serves(&tool) && !issue_tools::serves(&tool)
                && !(preview_tabs::serves(&tool) && principal.thread_id.is_some()))
                || ((links::TOOLS.contains(&tool.as_str()) || tool == "t3_thread_handoff") && !crate::environment_cli::enabled(dir))
                || (matches!(tool.as_str(), "t3_worktree_status" | "send_to_user" | "create_threads" | "delegate_task" | "task_status" | "task_cancel" | "request_secret") && principal.thread_id.is_none())
                || (tool == "t3_thread_import" && !principal.peer_link)
            {
                return rpc_error(
                    id,
                    -32602,
                    &format!("Tool '{}' not found", params["name"].as_str().unwrap_or("")),
                );
            }
            let args = params["arguments"].clone();
            // This tool's refusals carry their own code.
            let plain = pull_requests::serves(&tool);
            let preview = tool == "html_preview";
            let coded = plain || preview || issue_tools::serves(&tool)
                || preview_tabs::serves(&tool)
                || matches!(
                    tool.as_str(),
                    "t3_thread_send_attachments"
                        | "t3_thread_organize"
                        | "html_render"
                        | "t3_theme_read"
                        | "t3_theme_set"
                        | "t3_environment_read"
                        | "t3_environment_preferences_update"
                        | "t3_environment_links"
                        | "t3_environment_link"
                        | "t3_environment_unlink"
                        | "t3_mcp_servers_read"
                        | "t3_mcp_server_update"
                        | "t3_thread_launch"
                        | "t3_thread_send"
                        | "t3_worktree_status"
                        | "t3_worktree_list"
                        | "t3_project_read"
                        | "t3_project_create"
                        | "t3_project_update"
                        | "t3_project_delete"
                        | "t3_project_clone"
                        | "t3_thread_interrupt"
                        | "t3_workflow_stop"
                        | "t3_thread_configure"
                        | "t3_thread_update"
                        | "t3_pending_request"
                        | "t3_thread_transfer"
                        | "send_to_user"
                        | "list_thread_issues"
                        | "link_issue"
                        | "unlink_issue"
                        | "create_threads"
                        | "t3_thread_import"
                        | "t3_thread_handoff"
                        | "delegate_task"
                        | "orchestrator_capabilities"
                        | "request_secret"
                        | "task_status"
                        | "task_cancel"
                )
                // A forwarded call's refusal keeps the code the linked environment gave it.
                || args.get("environmentId").is_some_and(|v| !v.is_null());
            let result = tokio::task::spawn_blocking(move || {
                if !crate::environment_cli::allowed_tool(&principal,&tool,&args) {
                    return Err("Access denied.".into());
                }
                if !principal.scopes.iter().any(|s| s == "orchestration:read") {
                    return Err("Access denied.".into());
                }
                if matches!(tool.as_str(),"schedule_task"|"list_scheduled_tasks"|"delete_scheduled_task"|"run_scheduled_task_now") {
                    return crate::serve::scheduled_tasks::mcp::route(authority.dir(),&principal,&tool,&args);
                }
                // Here `environmentId` names the machine to link or forget, not where to run.
                let linking = matches!(tool.as_str(), "t3_environment_link" | "t3_environment_unlink" | "t3_thread_handoff");
                if !linking {
                    if let Some(target) = forward::target(authority.dir(), &args)? {
                        if !forward::FORWARDED.contains(&tool.as_str()) {
                            return Err("Linked environment routing is unavailable.".into());
                        }
                        let done = forward::call(authority.dir(), &principal, &tool, &target, &args)?;
                        return if tool == "t3_thread_send" {
                            let session = &principal.session_id;
                            crate::provider_jobs::follow_up(authority.dir(), session, &target, &args, done)
                        } else {
                            Ok(done)
                        };
                    }
                }
                // Naming this environment is the same as naming none.
                let mut args = args;
                if let Some(fields) = args.as_object_mut().filter(|_| !linking) {
                    fields.remove("environmentId");
                }
                if matches!(tool.as_str(), "t3_attachment_prepare_upload" | "t3_attachment_discard") {
                    if !may_receive_move(&principal) {
                        return Err(READ_ONLY_ATTACHMENT.into());
                    }
                    return attachments::mcp_call(
                        &authority, &principal, tool == "t3_attachment_prepare_upload", &args, origin.as_deref(),
                    );
                }
                let dir = authority.dir().to_owned();
                if tool == "t3_thread_send_attachments" {
                    if !principal.scopes.iter().any(|s| s == "orchestration:operate") {
                        return Err(READ_ONLY_ATTACHMENT.into());
                    }
                    if crate::serve::scheduled_tasks::mcp::plan_caller(&dir, &principal.session_id)? {
                        return Err("Plan mode cannot use this native thread mutation.".into());
                    }
                    return crate::provider_jobs::send_attachments::send(&dir, &args, &principal)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_thread_organize" {
                    if !principal.scopes.iter().any(|s| s == "orchestration:operate") {
                        return Err(READ_ONLY_ATTACHMENT.into());
                    }
                    let plan = crate::serve::scheduled_tasks::mcp::plan_caller(&dir, &principal.session_id)?;
                    let server = authority.clone();
                    let close = move |thread: &str| server.close_idle_terminals(thread);
                    return crate::provider_jobs::organize::mcp_call(&dir, &args, &principal, plan, close)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "send_to_user" {
                    return configure::send_to_user(&dir, &principal, &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_thread_configure" {
                    return configure::call(&dir, &principal, &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_pending_request" {
                    return requests::call(&dir, &principal, &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_thread_transfer" {
                    return transfer::call(&dir, &principal, &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "create_threads" {
                    return crate::provider_jobs::create_threads(&dir, &principal, &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                let delegation = match tool.as_str() {
                    "orchestrator_capabilities" => Some(crate::provider_jobs::orchestrator_capabilities(&dir, &principal, &args)),
                    "delegate_task" => Some(crate::provider_jobs::delegate_task(&dir, &principal, &args)),
                    "task_status" => Some(crate::provider_jobs::task_status(&dir, &principal, &args)),
                    "task_cancel" => Some(crate::provider_jobs::task_cancel(&dir, &principal, &args)),
                    "request_secret" => Some(crate::provider_jobs::secret_request::request(&dir, &principal, &args)),
                    _ => None,
                };
                if let Some(result) = delegation {
                    return result.map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_thread_import" {
                    return crate::provider_jobs::thread_import(&dir, &principal, &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_thread_update" {
                    return configure::update(&dir, &principal, &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if preview {
                    if principal.thread_id.is_none() {
                        return Err("Access denied.".into());
                    }
                    let theme = principal.thread_id.as_deref().and_then(|thread| authority.html_preview_themes.latest(thread));
                    return html_render::preview(&dir, &principal, &args, theme.as_ref())
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if matches!(tool.as_str(), "t3_project_read" | "t3_project_create" | "t3_project_update" | "t3_project_delete" | "t3_project_clone") {
                    return project::call(&authority, &principal, &tool, &args);
                }
                if matches!(tool.as_str(), "t3_worktree_status" | "t3_worktree_list") {
                    return worktree::call(&authority, &principal, &tool, &args);
                }
                // Only a thread's agent can render, read-only runs included.
                if tool == "html_render" {
                    return html_render::call(&dir, &principal, &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if preview_tabs::serves(&tool) {
                    return preview_tabs::call(&authority, &principal, &tool, &args);
                }
                if pull_requests::serves(&tool) {
                    if !pull_requests::reads(&tool) && !principal.scopes.iter().any(|s| s == "orchestration:operate") {
                        return Err(READ_ONLY_ATTACHMENT.into());
                    }
                    return pull_requests::call(&dir, &principal, &tool, &args);
                }
                if issue_tools::serves(&tool) {
                    if !issue_tools::reads(&tool) && !principal.scopes.iter().any(|s| s == "orchestration:operate") {
                        return Err(READ_ONLY_ATTACHMENT.into());
                    }
                    return issue_tools::call(&dir, principal.thread_id.as_deref(), &tool, &args, &|tag, payload| {
                        crate::serve::issues::rpc::handle(&dir, tag, payload)
                    })
                    .map_err(|error| error.to_string());
                }
                if matches!(tool.as_str(), "link_issue" | "unlink_issue") {
                    if !principal.scopes.iter().any(|s| s == "orchestration:operate") {
                        return Err(READ_ONLY_ATTACHMENT.into());
                    }
                    let plan = crate::serve::scheduled_tasks::mcp::plan_caller(&dir, &principal.session_id)?;
                    return crate::provider_jobs::issue_links::mcp_call(
                        &dir, &tool, &args, &principal, plan, crate::serve::issues::read_metadata,
                    )
                    .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "list_thread_issues" {
                    return crate::provider_jobs::issue_links::thread_issues(&dir, principal.thread_id.as_deref(), &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_theme_read" {
                    return crate::theme_cli::mcp::read(&dir, &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_environment_read" {
                    return Ok(environment::read(&dir, &environment));
                }
                if tool == "t3_environment_preferences_update" {
                    let check = || access::writes_environment(&dir, &principal);
                    return environment::update_preferences(&dir, &args, check)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_environment_links" {
                    return links::links(&dir, &principal, &environment["environmentId"])
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_environment_link" {
                    let check = || access::writes_environment(&dir, &principal);
                    return crate::provider_jobs::link_request::request(&dir, &principal.session_id, &args, check)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_thread_handoff" {
                    return crate::provider_jobs::thread_handoff::propose(&dir, &principal, &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_environment_unlink" {
                    let check = || access::writes_environment(&dir, &principal);
                    return links::unlink(&dir, &args, check)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_mcp_servers_read" {
                    return mcp_servers::read(&dir, &args)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_mcp_server_update" {
                    let check = || access::writes_environment(&dir, &principal);
                    return mcp_servers::update(&dir, &args, principal.thread_id.as_deref(), check)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_theme_set" {
                    let check = || access::writes_environment(&dir, &principal);
                    return crate::theme_cli::mcp::set(&dir, &args, check)
                        .map_err(|(code, message)| json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_workflow" {
                    return workflow_call(&dir, &principal, &args, Some(&authority.workflows));
                }
                if matches!(tool.as_str(),"t3_thread_launch"|"t3_thread_send"){
                    if !principal.scopes.iter().any(|s|s=="orchestration:operate"){return Err("Access denied.".into())}
                    if crate::serve::scheduled_tasks::mcp::plan_caller(&dir, &principal.session_id)? {
                        return Err("Plan mode cannot use this native thread mutation.".into());
                    }
                    if tool == "t3_thread_send" && let Some(thread) = args["threadId"].as_str() {
                        let db = Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
                            .map_err(|e| e.to_string())?;
                        assert_link_target(&db, &principal, thread)?;
                    }
                    return crate::provider_jobs::submit(&dir,&tool,&args,&principal)
                }
                if tool == "t3_thread_interrupt" {
                    if !principal.scopes.iter().any(|s| s == "orchestration:operate") {
                        return Err(READ_ONLY_ATTACHMENT.into());
                    }
                    if crate::serve::scheduled_tasks::mcp::plan_caller(&dir, &principal.session_id)? {
                        return Err("Plan mode cannot use this native thread mutation.".into());
                    }
                    if let Some(thread) = args["threadId"].as_str() {
                        let db = Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
                            .map_err(|e| e.to_string())?;
                        assert_link_target(&db, &principal, thread)?;
                    }
                    if args["stop"] == true {
                        return interrupt::stop(&dir, &principal, &args).map_err(|e| e.to_string());
                    }
                    return crate::provider_jobs::interrupt::mcp_call(&dir, &principal, &args);
                }
                if tool == "t3_workflow_stop" {
                    if !principal.scopes.iter().any(|s| s == "orchestration:operate") {
                        return Err(READ_ONLY_ATTACHMENT.into());
                    }
                    let (Some(thread), Some(subagent)) = (args["threadId"].as_str(), args["subagentId"].as_str()) else {
                        return Err(json!({"code":"invalid_params","message":"threadId and subagentId are required."}).to_string());
                    };
                    let db = Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
                        .map_err(|e| e.to_string())?;
                    link_origin::assert_same_link(&db, &principal, thread)?;
                    let reason = crate::provider_jobs::stop_workflow::stop_workflow(&dir, thread, subagent);
                    let code = if reason == "unavailable" { "orchestration_error" } else { "invalid_request" };
                    let message = crate::provider_jobs::stop_workflow::message(reason);
                    return Err(json!({"code":code,"message":message}).to_string());
                }
                if tool == "t3_submit_output" {
                    return crate::provider_jobs::submit_output(&dir, &principal, &args).map_err(|e| e.to_string());
                }
                if tool == "t3_thread_search" {
                    return search::call(&dir, &principal, &args).map_err(|e| e.to_string());
                }
                if tool == "t3_queue" {
                    return queue::call(&dir, &principal, &args).map_err(|e| e.to_string());
                }
                if tool == "t3_thread_wait" {
                    return threads::wait(&dir, &principal, &args).map_err(|e| e.to_string());
                }
                if tool == "t3_submit_output" {
                    return crate::provider_jobs::submit_output(&dir, &principal, &args)
                        .map_err(|error| error.to_string());
                }
                if tool != "t3_project_list" {
                    return threads::read(&dir, &tool, &args).map_err(|e| e.to_string());
                }
                let number = |key: &str, default: usize| -> Result<usize, String> {
                    match args.get(key) {
                        None => Ok(default),
                        Some(v) => v
                            .as_u64()
                            .and_then(|n| usize::try_from(n).ok())
                            .ok_or_else(|| format!("Invalid {key}")),
                    }
                };
                let limit = number("limit", 20)?.clamp(1, 100);
                let cursor = number("cursor", 0)?;
                let db = Connection::open_with_flags(
                    dir.join("statev2.sqlite"),
                    OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .map_err(|e| e.to_string())?;
                let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
                let mut page = crate::project_cli::list_page(&tx, cursor, limit).map_err(|e| e.to_string())?;
                for listed in page["projects"].as_array_mut().into_iter().flatten() {
                    *listed = project::with_saved_settings(&dir, listed.take());
                    // A linked environment matches a moving thread's repository against these.
                    if let Some(root) = listed["workspaceRoot"].as_str()
                        && let Some(identity) = crate::serve::repository_identity(Path::new(root))
                    {
                        listed["repositoryIdentity"] = identity;
                    }
                }
                Ok(page)
            })
            .await;
            match result {
                Ok(Ok(data)) if preview => data,
                Ok(Ok(data)) => {
                    json!({"structuredContent":data,"content":[{"type":"text","text":data.to_string()}]})
                }
                // Node refuses an upload its schema rejects as invalid parameters.
                Ok(Err(e)) if e == attachments::INVALID_UPLOAD => return rpc_error(id, -32602, &e),
                Ok(Err(e)) => {
                    let code = if e == READ_ONLY_ATTACHMENT { "capability_denied" } else { "invalid_request" };
                    let error = coded
                        .then(|| serde_json::from_str::<Value>(&e).ok())
                        .flatten()
                        .filter(|error| error["code"].is_string())
                        .unwrap_or_else(|| json!({"code":code,"message":e}));
                    if error["code"] == "invalid_params" {
                        return rpc_error(id, -32602, error["message"].as_str().unwrap_or_default());
                    }
                    if preview {
                        let message = error["message"].as_str().unwrap_or("HTML preview failed.");
                        json!({
                            "isError":true,
                            "structuredContent":{"error":{"_tag":"OrchestratorMcpFailure",
                                "operation":"preview","failureCount":1,"message":message}},
                            "content":[{"type":"text","text":message}],
                        })
                    } else {
                        // Node's pull request tools answer with the message alone.
                        let text = match error["message"].as_str() {
                            Some(message) if plain => message.to_owned(),
                            _ => error.to_string(),
                        };
                        json!({"isError":true,"content":[{"type":"text","text":text}]})
                    }
                }
                Err(_) => return rpc_error(id, -32603, "Internal error"),
            }
        }
        _ => return rpc_error(id, -32601, "Method not found"),
    };
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}
/// Every tool this caller lists when it defers nothing.
fn listed(dir: &Path, principal: &McpPrincipal) -> Vec<Value> {
    let links_on = crate::environment_cli::enabled(dir);
    TOOLS.iter().chain(issue_tools::TOOLS).chain(pull_requests::TOOLS).chain(preview_tabs::TOOLS).filter(|(name,_)|
        (!(matches!(*name, "t3_submit_output" | "t3_worktree_status" | "html_render" | "html_preview" | "send_to_user" | "create_threads" | "delegate_task" | "task_status" | "task_cancel") || preview_tabs::serves(name))
            || principal.thread_id.is_some())
            && (links_on || !(links::TOOLS.contains(name) || *name == "t3_thread_handoff"))
            // A linked environment's handoff calls this; nothing else is offered it.
            && (*name != "t3_thread_import" || principal.peer_link)
            && crate::environment_cli::allowed_tool(principal,name,&json!({}))
    ).map(|(name,description)|{
        let mut tool = json!({"name":name,"description":description,"inputSchema":tool_schema(name)});
        // Claude Code defers MCP tools behind ToolSearch; this one loads from the first request.
        if matches!(*name, "send_to_user" | "request_secret") {
            tool["_meta"] = json!({"anthropic/alwaysLoad":true});
        }
        tool
    }).collect()
}

fn search_tools(
    authority: &Authority,
    principal: &McpPrincipal,
    mode: Option<tool_search::Mode>,
    args: &Value,
) -> Result<Value, String> {
    if principal.thread_id.is_none() {
        let error = json!({"code":"thread_credential_required","message":"tool_search acts as the calling T3 thread, so it needs an agent running inside T3 Code. This MCP client signed in from outside a thread."});
        return Ok(json!({"isError":true,"content":[{"type":"text","text":error.to_string()}]}));
    }
    let query = args["query"]
        .as_str()
        .filter(|query| query.encode_utf16().count() <= 500)
        .ok_or("tool_search needs a `query` of at most 500 characters.")?;
    if !principal.scopes.iter().any(|s| s == "orchestration:read") {
        return Ok(json!({"isError":true,"content":[{"type":"text","text":"Access denied."}]}));
    }
    let data = tool_search::search(
        &authority.tool_exposure,
        &principal.session_id,
        mode,
        query,
        &listed(authority.dir(), principal),
    );
    Ok(json!({"structuredContent":data,"content":[{"type":"text","text":data.to_string()}]}))
}

/// Where a search added tools to the session's list, Node says so ahead of the answer, on the
/// same stream. A proxying client keeps its fixed list.
fn search_reply(id: Value, mode: Option<tool_search::Mode>, result: Value) -> Response {
    let listed = !matches!(mode, Some(tool_search::Mode::Proxy))
        && result["structuredContent"]["tools"].as_array().is_some_and(|tools| !tools.is_empty());
    let reply = json!({"jsonrpc":"2.0","id":id,"result":result});
    if !listed {
        return Json(reply).into_response();
    }
    let changed = json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"});
    (
        [("content-type", "text/event-stream")],
        format!("data: {changed}\n\ndata: {reply}\n\n"),
    )
        .into_response()
}

fn rpc_error(id: Value, code: i32, message: &str) -> Response {
    Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})).into_response()
}

pub(crate) const WORKFLOWS_OFF: &str = "Workflows are off on this server. Turn them on in its Settings → Labs → Workflows, or without a desktop, set \"workflowsEnabled\": true in userdata/settings.json in its T3 home (~/.t3 by default).";
#[cfg(test)]
fn workflow(dir: &Path, user: &McpPrincipal, args: &Value) -> Result<Value, String> {
    workflow_call(dir, user, args, None)
}
fn workflow_call(dir: &Path, user: &McpPrincipal, args: &Value, host: Option<&Host>) -> Result<Value, String> {
    let action = args["action"].as_str().ok_or("Missing workflow action")?;
    let read = matches!(action, "store" | "read" | "list" | "questions");
    if !user.scopes.iter().any(|s| s == "orchestration:read")
        || (!read
            && (user.runtime_mode_ceiling != "full-access"
                || !user.scopes.iter().any(|s| s == "orchestration:operate")
                || crate::serve::scheduled_tasks::mcp::plan_caller(dir, &user.session_id)?))
    {
        return Err("Access denied.".into());
    }
    if action == "read" {
        let id = args["runId"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or("This action needs `runId`.")?;
        return workflow_run_detail(dir, id);
    }
    let flags = if read || action == "withdraw" {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let mut db = workflow_db(dir, flags)?;
    if action == "list" {
        return list_workflow_runs(&db, args);
    }
    if action == "questions" {
        let kind = args.get("kind").map(|value| {
            value.as_str().filter(|s| !s.trim().is_empty()).ok_or("Invalid workflow question kind")
        }).transpose()?;
        return workflow_questions(&db, kind, None);
    }
    if action == "withdraw" {
        let id = args["runId"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or("This action needs `runId`.")?;
        let wait = args["wait"]
            .as_str()
            .filter(|wait| !wait.trim().is_empty())
            .ok_or("This action needs `wait`.")?;
        if args.get("reason").is_some_and(|reason| !reason.is_string()) {
            return Err("Invalid workflow reason".into());
        }
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        let mut detail = query_workflow_run_detail(&tx, id)?;
        let open: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM workflow_waits
                 WHERE run_id = ?1 AND name = ?2 AND request_json IS NOT NULL AND signalled_at IS NULL)",
                params![id, wait],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if open {
            drop(tx);
            if let Some(host) = host
                && let Some(result) = host.call(dir, json!({
                    "action": action, "runId": id, "wait": wait,
                    "reason": args.get("reason"), "by": "a person",
                }))?
            {
                let mut detail = workflow_run_detail(dir, id)?;
                detail["withdrawal"] = result["withdrawal"].clone();
                return Ok(detail);
            }
            return Err("Withdrawing an open question requires the workflow engine to wake its run.".into());
        }
        detail["withdrawal"] = "not_open".into();
        return Ok(detail);
    }
    if let Some(host) = host {
        let required = |key: &str, trim: bool| {
            args[key].as_str()
                .filter(|value| !value.trim().is_empty())
                .map(|value| if trim { value.trim() } else { value })
                .ok_or_else(|| format!("This action needs `{key}`."))
        };
        let call = match action {
            "start" => Some(json!({
                "action": action, "workflow": required("workflow", true)?,
                "idempotencyKey": required("idempotencyKey", true)?,
                "input": args.get("input").cloned().unwrap_or_else(|| json!({})),
            })),
            "cancel" | "resume" => {
                let id = required("runId", true)?;
                let reason = args.get("reason").map(|value| value.as_str().ok_or("Invalid workflow reason")).transpose()?;
                Some(json!({"action": action, "runId": id, "reason": reason}))
            }
            "signal" => {
                let by_run = args.get("runId").is_some() || args.get("wait").is_some();
                let by_channel = args.get("workflow").is_some() || args.get("channel").is_some();
                let address = match (by_run, by_channel) {
                    (true, false) => json!({"runId": required("runId", true)?, "wait": required("wait", false)?}),
                    (false, true) => json!({"workflow": required("workflow", true)?, "channel": required("channel", false)?}),
                    _ => return Err("Address a signal with `runId` and `wait`, or with `workflow` and `channel`.".into()),
                };
                let signal_id = if args.get("signalId").is_some() {
                    required("signalId", true)?.to_owned()
                } else {
                    uuid::Uuid::new_v4().to_string()
                };
                Some(json!({"action": action, "address": address, "signalId": signal_id,
                    "value": args.get("value").ok_or("This action needs `value`.")?}))
            }
            "hooks" => Some(json!({"action": action})),
            _ => None,
        };
        if let Some(call) = call
            && let Some(result) = host.call(dir, call.clone())?
        {
            if matches!(action, "signal" | "hooks") {
                return Ok(result);
            }
            let id = result["runId"].as_str().or_else(|| call["runId"].as_str())
                .ok_or("Workflow engine returned no run ID")?;
            return workflow_run_detail(dir, id);
        }
    }
    let kept: bool = db
        .query_row("SELECT EXISTS(SELECT 1 FROM workflow_runs)", [], |r| {
            r.get(0)
        })
        .map_err(|e| e.to_string())?;
    if kept && action == "cancel" {
        let id = args["runId"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or("This action needs `runId`.")?;
        let reason = args
            .get("reason")
            .map(|value| value.as_str().ok_or("Invalid workflow reason"))
            .transpose()?;
        cancel_workflow_tree(&mut db, id, reason)?;
        return workflow_run_detail(dir, id);
    }
    if !kept && crate::workflow_host::definitions(dir).map_err(|e| e.to_string())?.1.is_empty() {
        return match action {
            "store" => Ok(json!({"entries": []})),
            "hooks" => Ok(json!({"hooks": []})),
            _ => Err("This server defines no workflows yet. Add a file to the workflows folder of its T3 home.".into()),
        };
    }
    if !matches!(action, "store" | "store_set" | "store_delete") {
        return Err(format!(
            "The standalone workflow engine does not yet support {action} for existing runs."
        ));
    }
    let key = match args.get("key") {
        None if action == "store" => "",
        Some(Value::String(s)) if !s.trim().is_empty() => s.as_str(),
        _ => return Err("This action needs a non-blank store key.".into()),
    };
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    if action == "store_set" {
        let value = args
            .get("value")
            .ok_or("This action needs `value`.")?
            .to_string();
        tx.execute("INSERT INTO workflow_store(key,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now')) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at",params![key,value]).map_err(|e|e.to_string())?;
    } else if action == "store_delete" {
        tx.execute("DELETE FROM workflow_store WHERE key=?1", [key])
            .map_err(|e| e.to_string())?;
    }
    let entries = {
        let mut query=tx.prepare("SELECT key,value_json FROM workflow_store WHERE key>=?1 AND instr(key,?1)=1 ORDER BY key").map_err(|e|e.to_string())?;
        let rows = query
            .query_map([key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;
        let mut entries = Vec::new();
        for row in rows {
            let (key, raw) = row.map_err(|e| e.to_string())?;
            let value: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            entries.push(json!({"key":key,"value":value}));
        }
        entries
    };
    tx.commit().map_err(|e| e.to_string())?;
    Ok(json!({"entries":entries}))
}

pub(crate) fn workflow_cancel(
    dir: &Path,
    id: &str,
    reason: Option<&str>,
    host: Option<&Host>,
) -> Result<(), String> {
    if let Some(host) = host
        && host.call(dir, json!({"action": "cancel", "runId": id, "reason": reason}))?.is_some()
    {
        return Ok(());
    }
    let mut db = workflow_db(dir, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    cancel_workflow_tree(&mut db, id, reason)
}

fn cancel_workflow_tree(db: &mut Connection, id: &str, reason: Option<&str>) -> Result<(), String> {
    // Take the write lock before reading the tree so concurrent calls cannot cancel it twice.
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let exists: bool = tx
        .query_row("SELECT EXISTS(SELECT 1 FROM workflow_runs WHERE run_id = ?1)", [id], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if !exists {
        return Err(format!("Workflow run {id} was not found."));
    }
    let runs = {
        let mut statement = tx.prepare(
            "WITH RECURSIVE tree(run_id, engine_tag) AS (
                SELECT run_id, engine_tag FROM workflow_runs WHERE run_id = ?1 AND ended_at IS NULL
                UNION
                SELECT child.run_id, child.engine_tag FROM workflow_runs child
                JOIN tree ON child.parent_run_id = tree.run_id WHERE child.ended_at IS NULL
             )
             SELECT run_id, engine_tag, EXISTS(
                SELECT 1 FROM workflow_steps s WHERE s.run_id = tree.run_id
                AND s.status = 'running' AND s.thread_id IS NOT NULL
             ) FROM tree",
        ).map_err(|e| e.to_string())?;
        statement
            .query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)))
            .map_err(|e| e.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| e.to_string())?
    };
    if runs.iter().any(|(_, _, has_agent)| *has_agent) {
        return Err("Workflow cancellation needs the workflow engine to stop an active agent turn.".into());
    }
    if !runs.is_empty() {
        let has_journal_table: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'cluster_messages')",
                [],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if has_journal_table {
            // Closing the workflow rows alone would leave the Effect execution replayable.
            let mut journal = tx
                .prepare(
                    "SELECT EXISTS(SELECT 1 FROM cluster_messages WHERE entity_id = ?1
                     AND entity_type IN (?2, 'Workflow/-/DurableClock'))",
                )
                .map_err(|e| e.to_string())?;
            for (run, tag, _) in &runs {
                let has_journal: bool = journal
                    .query_row(params![run, format!("Workflow/{tag}")], |row| row.get(0))
                    .map_err(|e| e.to_string())?;
                if has_journal {
                    return Err("Workflow cancellation requires a compatible executor for this run's journal.".into());
                }
            }
        }
    }
    let at: String = tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    for (run, _, _) in runs {
        tx.execute(
            "UPDATE workflow_runs SET status = 'cancelled', detail = ?2, result_json = 'null',
             pauses = 0, updated_at = ?3, ended_at = ?3 WHERE run_id = ?1",
            params![run, reason, at],
        ).map_err(|e| e.to_string())?;
        // Leave the original input and onEnd checkpoint for a compatible executor's cleanup.
        tx.execute(
            "UPDATE workflow_steps SET status = 'failed', detail = 'cancelled', ended_at = ?2
             WHERE run_id = ?1 AND status = 'running' AND name != 'onEnd'",
            params![run, at],
        ).map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM workflow_waits WHERE run_id = ?1", [&run])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM workflow_pool_places WHERE run_id = ?1", [&run])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM workflow_run_result_previews WHERE run_id = ?1", [&run])
            .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())
}

pub(crate) fn workflows_enabled(dir: &Path) -> bool {
    fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|s| crate::theme_cli::parse_settings(&s))
        .is_some_and(|settings| settings["workflowsEnabled"] == true)
}

fn workflow_db(dir: &Path, flags: OpenFlags) -> Result<Connection, String> {
    if !workflows_enabled(dir) {
        return Err(WORKFLOWS_OFF.into());
    }
    open_workflow_db(dir, flags)
}

fn open_workflow_db(dir: &Path, flags: OpenFlags) -> Result<Connection, String> {
    let db = Connection::open_with_flags(dir.join("statev2.sqlite"), flags)
        .map_err(|e| e.to_string())?;
    db.busy_timeout(Duration::from_secs(5)).map_err(|e| e.to_string())?;
    db.set_prepared_statement_cache_capacity(200);
    db.execute_batch(
        "PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -65536;
         PRAGMA mmap_size = 268435456;",
    )
    .map_err(|e| e.to_string())?;
    Ok(db)
}

#[derive(Default)]
pub(crate) struct WorkflowFeed {
    db: Option<Connection>,
    runs: Option<(i64, Arc<Value>)>,
    counts: Option<(i64, Arc<Value>)>,
}

impl WorkflowFeed {
    pub(crate) fn read(
        &mut self,
        dir: &Path,
        runs: bool,
        counts: bool,
    ) -> Result<[Option<Arc<Value>>; 2], String> {
        const DISABLED: i64 = -1;
        let enabled = workflows_enabled(dir);
        let (db, version) = if enabled {
            if self.db.is_none() {
                self.db = Some(open_workflow_db(dir, OpenFlags::SQLITE_OPEN_READ_ONLY)?);
            }
            let db = self.db.as_ref().unwrap().unchecked_transaction().map_err(|e| e.to_string())?;
            // shortcut: unrelated commits can refresh the list until workflows publish change events.
            let version = db
                .query_row("PRAGMA data_version", [], |row| row.get(0))
                .map_err(|e| e.to_string())?;
            (Some(db), version)
        } else {
            self.db = None;
            // A reopened connection can reuse a previous data_version number.
            self.runs = self.runs.take().filter(|(version, _)| *version == DISABLED);
            self.counts = self.counts.take().filter(|(version, _)| *version == DISABLED);
            (None, DISABLED)
        };
        if runs && self.runs.as_ref().is_none_or(|(seen, _)| *seen != version) {
            let value = match &db {
                Some(db) => json!({"workflows":[],"runs":query_workflow_runs(db, None, None, None, None, true)?["runs"],
                                    "questions":workflow_questions(db, None, None)?["questions"]}),
                None => json!({"workflows":[],"runs":[],"questions":[]}),
            };
            self.runs = Some((version, Arc::new(value)));
        }
        if counts && self.counts.as_ref().is_none_or(|(seen, _)| *seen != version) {
            let (needs_you, active, total) = match &db {
                Some(db) => db.query_row(
                    "SELECT
                        (SELECT count(*) FROM workflow_waits WHERE request_json IS NOT NULL AND signalled_at IS NULL)
                          + (SELECT count(*) FROM workflow_runs WHERE status = 'paused'),
                        (SELECT count(*) FROM workflow_runs WHERE ended_at IS NULL),
                        (SELECT count(*) FROM workflow_runs)",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                ).map_err(|e| e.to_string())?,
                None => (0, 0, 0),
            };
            let value = json!({"needsYou":needs_you,"active":active,"total":total});
            let value = match self.counts.take() {
                Some((_, previous)) if *previous == value => previous,
                _ => Arc::new(value),
            };
            self.counts = Some((version, value));
        }
        if let Some(db) = db {
            db.commit().map_err(|e| e.to_string())?;
        }
        Ok([
            self.runs.as_ref().map(|(_, value)| value.clone()),
            self.counts.as_ref().map(|(_, value)| value.clone()),
        ])
    }
}

fn workflow_questions(db: &Connection, kind: Option<&str>, run_ids: Option<&str>) -> Result<Value, String> {
    let mut query = db.prepare(
        "WITH questions AS (
            SELECT w.*, CASE WHEN json_type(w.request_json, '$.kind') = 'text'
                              THEN json_extract(w.request_json, '$.kind') END AS kind
            FROM workflow_waits w
            WHERE w.request_json IS NOT NULL AND w.signalled_at IS NULL
              AND (?2 IS NULL OR w.run_id IN (SELECT value FROM json_each(?2)))
        )
        SELECT json_patch(json_object(
            'runId', w.run_id, 'name', w.name, 'request', json(w.request_json), 'askedAt', w.opened_at,
            'thread', CASE WHEN s.thread_id IS NOT NULL
                           THEN json_object('threadId', s.thread_id, 'environmentId', s.environment_id) END
        ), CASE WHEN w.kind IS NULL THEN '{}' ELSE json_object('kind', w.kind) END)
        FROM questions w
        LEFT JOIN workflow_steps s ON s.rowid = (
            SELECT rowid FROM workflow_steps WHERE run_id = w.run_id AND thread_id IS NOT NULL
            ORDER BY started_at DESC, rowid DESC LIMIT 1
        )
        WHERE ?1 IS NULL OR w.kind = ?1
        ORDER BY w.opened_at"
    ).map_err(|e| e.to_string())?;
    let rows = query.query_map(params![kind, run_ids], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
    let questions: Vec<Value> = rows.map(|r| {
        serde_json::from_str(&r.map_err(|e| e.to_string())?).map_err(|e| e.to_string())
    }).collect::<Result<_, _>>()?;
    Ok(json!({"questions": questions}))
}

fn list_workflow_runs(db: &Connection, args: &Value) -> Result<Value, String> {
    let filter = |key| match args.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(Some)
            .ok_or_else(|| format!("Invalid workflow {key}")),
    };
    let status = filter("status")?;
    if status.is_some_and(|s| {
        !matches!(s, "running" | "waiting" | "paused" | "completed" | "stopped" | "skipped" | "cancelled")
    }) {
        return Err("Invalid workflow status".into());
    }
    let tag = filter("tag")?;
    let subject = filter("subject")?;
    query_workflow_runs(db, status, tag, subject, None, false)
}

fn query_workflow_runs(
    db: &Connection,
    status: Option<&str>,
    tag: Option<&str>,
    subject: Option<&str>,
    identity: Option<(&str, &str)>,
    preview: bool,
) -> Result<Value, String> {
    let (kind, key) = identity.unzip();
    let result = if preview {
        "COALESCE((SELECT preview_json FROM workflow_run_result_previews p WHERE p.run_id = r.run_id), r.result_json)"
    } else {
        "r.result_json"
    };
    let mut query = db.prepare(&format!(
        "WITH filtered AS NOT MATERIALIZED (
            SELECT r.rowid AS ordinal, run_id, workflow, version, title, status, detail,
                {result} AS result_json, pauses, parent_run_id, parent_wait, started_at, updated_at,
                ended_at, tags_json, subject_json,
                status = 'skipped' AND parent_run_id IS NULL AS skipped
            FROM workflow_runs r
            WHERE (?1 IS NULL OR status = ?1)
              AND (?2 IS NULL OR EXISTS (SELECT 1 FROM json_each(r.tags_json) WHERE value = ?2))
              AND ((?3 IS NULL AND ?4 IS NULL) OR subject_url = ?3 OR subject_key = ?3
                OR (subject_kind = ?4 AND subject_key = ?5) OR EXISTS (
                  SELECT 1 FROM workflow_run_references ref WHERE ref.run_id = r.run_id
                    AND ref.kind IN ('issue', 'pullRequest')
                    AND (ref.url = ?3 OR ref.key = ?3 OR (ref.kind = ?4 AND ref.key = ?5))
              ))
        )
        SELECT * FROM (SELECT * FROM filtered WHERE ?1 IS NOT NULL OR NOT skipped
                       ORDER BY started_at DESC, ordinal DESC LIMIT 500)
        UNION
        SELECT * FROM (SELECT * FROM filtered WHERE ?1 IS NULL AND skipped
                       ORDER BY started_at DESC, ordinal DESC LIMIT 500)
        UNION
        SELECT * FROM filtered WHERE ?1 IS NULL AND (
            status = 'paused' OR run_id IN (SELECT run_id FROM workflow_waits
                                           WHERE request_json IS NOT NULL AND signalled_at IS NULL)
        )
        ORDER BY started_at DESC, ordinal DESC"
    )).map_err(|e| e.to_string())?;
    let mut rows = query
        .query(params![status, tag, subject, kind, key])
        .map_err(|e| e.to_string())?;
    let mut runs = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        runs.push(workflow_summary(row, preview)?);
    }
    Ok(json!({"runs": runs}))
}

pub(crate) const INVALID_WORKFLOW_SUBJECT: &str = "Invalid workflow subject.";

pub(crate) fn workflows_about(dir: &Path, input: &Value) -> Result<Value, String> {
    let subject = input["subject"].as_str().ok_or(INVALID_WORKFLOW_SUBJECT)?;
    let issue = input.get("issue").map(issue_key).transpose()?;
    let pull_request = input.get("pullRequest")
        .map(|reference| pull_request_key(reference, subject))
        .transpose()?;
    let identity = issue.as_deref().map(|key| ("issue", key))
        .or_else(|| pull_request.as_deref().map(|key| ("pullRequest", key)));
    let db = workflow_db(dir, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut matches = query_workflow_runs(&tx, None, None, Some(subject), identity, false)?;
    let run_ids: Vec<_> = matches["runs"].as_array().unwrap().iter().map(|r| &r["runId"]).collect();
    let mut questions = workflow_questions(&tx, None, Some(&json!(run_ids).to_string()))?;
    matches["questions"] = questions["questions"].take();
    tx.commit().map_err(|e| e.to_string())?;
    Ok(matches)
}

fn reference_field<'a>(reference: &'a Value, field: &str) -> Result<&'a str, &'static str> {
    reference[field].as_str().filter(|value| !value.is_empty() && value.trim() == *value)
        .ok_or(INVALID_WORKFLOW_SUBJECT)
}

fn reference_host(reference: &Value) -> Result<&str, &'static str> {
    if reference.get("host").is_some() { reference_field(reference, "host") } else { Ok("") }
}

fn issue_key(issue: &Value) -> Result<String, &'static str> {
    reference_field(issue, "projectId")?;
    let tracker = reference_field(issue, "tracker")?;
    if tracker.len() > 64 || !tracker.as_bytes()[0].is_ascii_lowercase()
        || !tracker.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err(INVALID_WORKFLOW_SUBJECT);
    }
    Ok(json!([tracker, reference_host(issue)?, reference_field(issue, "scope")?.to_lowercase(),
        reference_field(issue, "key")?]).to_string())
}

fn pull_request_key(pull_request: &Value, subject: &str) -> Result<String, &'static str> {
    reference_field(pull_request, "projectId")?;
    let host = reference_host(pull_request)?.to_lowercase();
    let number = pull_request["number"].as_u64().filter(|n| (1..(1 << 53)).contains(n))
        .ok_or(INVALID_WORKFLOW_SUBJECT)?;
    let repository = canonical_repository_path(reference_field(pull_request, "repository")?);
    let authority = url::Url::parse(subject).ok().and_then(|url| {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let (path, id) = url.path().strip_prefix('/')?.rsplit_once('/')?;
        let (repo, route) = path.rsplit_once('/')?;
        let hostname = url.host_str()?;
        let forgejo = route == "pulls" && !matches!(hostname, "git.cafe" | "staging.git.cafe");
        let azure = route == "pullrequest" && repo.contains("/_git/") && url.port().is_some();
        if !(forgejo || azure) || !repo.contains('/') || id.parse::<u64>().ok() != Some(number)
            || canonical_repository_path(repo) != repository
        {
            return None;
        }
        Some(url[url::Position::BeforeHost..url::Position::AfterPort].to_ascii_lowercase())
    });
    let host = authority.as_deref().unwrap_or(&host);
    let canonical = crate::migrations::canonical_repository_key(&format!("{host}/{repository}"));
    let (host, repository) = canonical.split_once('/').unwrap();
    let (host, repository) = match host {
        "altssh.gitlab.com" => ("gitlab.com", repository),
        "ssh.bitbucket.org" | "altssh.bitbucket.org" if repository.split('/').count() == 2 => {
            ("bitbucket.org", repository)
        }
        "source.tanstack.com" => (host, repository.strip_prefix("%40").unwrap_or(repository)),
        _ => (host, repository),
    };
    Ok(json!([host, repository, number]).to_string())
}

fn listed_line(text: &str, kept: usize) -> String {
    let whitespace = |c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}');
    let line = text
        .trim_matches(whitespace)
        .split(['\r', '\n'])
        .next()
        .unwrap()
        .trim_matches(whitespace);
    if line.encode_utf16().take(kept + 1).count() <= kept {
        return line.to_owned();
    }
    let mut remaining = kept - 1;
    for (index, ch) in line.char_indices() {
        let Some(next) = remaining.checked_sub(ch.len_utf16()) else {
            return format!("{}…", &line[..index]);
        };
        remaining = next;
    }
    unreachable!("the line exceeds the preview limit")
}

fn shorten_workflow_result(result: Value) -> Value {
    const LINE: usize = 300;
    match result {
        Value::String(text) => json!(listed_line(&text, LINE)),
        Value::Array(_) => json!(listed_line(&result.to_string(), LINE)),
        Value::Object(ref object) if !object.is_empty() => {
            // JavaScript enumerates array-index keys first, then the other keys in insertion order.
            let (label, value) = object
                .iter()
                .min_by_key(|(label, _)| {
                    label.parse::<u32>().ok()
                        .filter(|n| n.to_string() == **label)
                        .unwrap_or(u32::MAX)
                })
                .unwrap();
            let text = match value {
                Value::String(text) => std::borrow::Cow::Borrowed(text.as_str()),
                value => std::borrow::Cow::Owned(value.to_string()),
            };
            let room = LINE.saturating_sub(label.encode_utf16().count() + 2);
            if room == 0 || label.contains(['\r', '\n']) {
                json!(listed_line(&format!("{label}: {text}"), LINE))
            } else {
                json!({label: listed_line(&text, room)})
            }
        }
        value => value,
    }
}

fn workflow_summary(row: &rusqlite::Row<'_>, preview: bool) -> Result<Value, String> {
    let text = |field| row.get::<_, Option<String>>(field).map_err(|e| e.to_string());
    let number = |field| row.get::<_, i64>(field).map_err(|e| e.to_string());
    let decode_json = |raw: Option<&str>| -> Result<Value, String> {
        raw
            .map(serde_json::from_str)
            .transpose()
            .map(|value| value.unwrap_or(Value::Null))
            .map_err(|e| e.to_string())
    };
    let decode = |field| decode_json(text(field)?.as_deref());
    let result_json = text("result_json")?;
    let mut result = decode_json(result_json.as_deref())?;
    if preview && result_json.is_some_and(|raw| raw.len() > 2_000) {
        // shortcut: legacy previews live in the feed snapshot until the native engine can cache them on write.
        result = shorten_workflow_result(result);
    }
    let ended_at = text("ended_at")?;
    // shortcut: unfinished runs are retired until this server can load workflow definitions.
    let mut run = json!({
        "runId": text("run_id")?, "workflow": text("workflow")?, "version": number("version")?,
        "title": text("title")?, "status": text("status")?, "detail": text("detail")?,
        "result": result, "pauses": number("pauses")?,
        "retired": ended_at.is_none(), "resumesAt": null,
        "parentRunId": text("parent_run_id")?, "parentStep": text("parent_wait")?,
        "startedAt": text("started_at")?, "updatedAt": text("updated_at")?, "endedAt": ended_at,
    });
    let tags = decode("tags_json")?;
    if tags != json!([]) {
        run["tags"] = tags;
    }
    let subject = decode("subject_json")?;
    if !subject.is_null() {
        run["subject"] = subject;
    }
    Ok(run)
}

pub(crate) fn workflow_run_detail(dir: &Path, id: &str) -> Result<Value, String> {
    let db = workflow_db(dir, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    let detail = query_workflow_run_detail(&tx, id)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(detail)
}

fn query_workflow_run_detail(db: &Connection, id: &str) -> Result<Value, String> {
    let run = {
        let mut query = db.prepare(
            "SELECT run_id, workflow, version, title, status, detail, result_json, pauses,
                    parent_run_id, parent_wait, started_at, updated_at, ended_at, tags_json,
                    subject_json FROM workflow_runs WHERE run_id = ?1"
        ).map_err(|e| e.to_string())?;
        let mut rows = query.query([id]).map_err(|e| e.to_string())?;
        let row = rows.next().map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Workflow run {id} was not found."))?;
        workflow_summary(row, false)?
    };
    let query_json = |sql| -> Result<Vec<Value>, String> {
        let mut query = db.prepare(sql).map_err(|e| e.to_string())?;
        let rows = query.query_map([id], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.map(|row| {
            serde_json::from_str(&row.map_err(|e| e.to_string())?).map_err(|e| e.to_string())
        }).collect()
    };
    let steps = query_json(
        "WITH steps AS (
            SELECT s.*,
                   back.seq IS NOT NULL AS is_returning,
                   CASE WHEN s.kind = 'queue' AND (s.status = 'running' OR back.seq IS NOT NULL)
                   THEN (
                       SELECT count(*) FROM workflow_pool_places me
                       JOIN workflow_pool_places other ON other.pool = me.pool
                       AND ((other.state = 'returning' AND (me.state = 'queued'
                           OR (me.state = 'returning' AND other.run_id != me.run_id
                               AND (SELECT min(seq) FROM workflow_pool_places
                                    WHERE run_id = other.run_id AND state = 'returning')
                                 < (SELECT min(seq) FROM workflow_pool_places
                                    WHERE run_id = me.run_id AND state = 'returning'))))
                           OR (other.state = 'queued' AND me.state = 'queued' AND other.seq < me.seq))
                       JOIN workflow_runs r ON r.run_id = other.run_id AND r.status != 'paused'
                       WHERE me.run_id = s.run_id AND me.name = s.name
                   ) END AS ahead
            FROM workflow_steps s
            LEFT JOIN workflow_pool_places back ON s.kind = 'queue' AND back.run_id = s.run_id
                AND back.name = s.name AND back.state = 'returning'
            WHERE s.run_id = ?1 ORDER BY s.started_at, s.rowid
        )
        SELECT json_patch(json_object(
            'name', name, 'kind', kind, 'status', CASE WHEN is_returning THEN 'running' ELSE status END,
            'attempts', attempts, 'detail', detail, 'threadId', thread_id,
            'environmentId', environment_id, 'result', json(result_json), 'said', said,
            'startedAt', started_at, 'endedAt', CASE WHEN NOT is_returning THEN ended_at END
        ), CASE WHEN ahead IS NULL THEN '{}' ELSE json_object('ahead', ahead) END) FROM steps"
    )?;
    let references = query_json(
        "SELECT json_object('kind', kind, 'key', key, 'address', json(address_json),
                            'title', title, 'url', url, 'state', state,
                            'steps', json(steps_json), 'origin', origin)
         FROM workflow_run_references WHERE run_id = ?1 ORDER BY rowid"
    )?;
    // The runs it directly invoked, including ones the list leaves out.
    let children = {
        let mut query = db.prepare(
            "SELECT run_id, workflow, version, title, status, detail, result_json, pauses,
                    parent_run_id, parent_wait, started_at, updated_at, ended_at, tags_json,
                    subject_json FROM workflow_runs WHERE parent_run_id = ?1
             ORDER BY started_at, rowid"
        ).map_err(|e| e.to_string())?;
        let mut rows = query.query([id]).map_err(|e| e.to_string())?;
        let mut children = Vec::new();
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            children.push(workflow_summary(row, false)?);
        }
        children
    };
    let mut detail = json!({"run": run, "steps": steps, "references": references});
    if !children.is_empty() {
        detail["children"] = children.into();
    }
    Ok(detail)
}

#[cfg(test)]
mod workflow_tests {
    use super::*;

    fn state() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        crate::serve::bootstrap(dir.path()).unwrap();
        fs::write(dir.path().join("settings.json"), r#"{"workflowsEnabled":true}"#).unwrap();
        let db = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        (dir, db)
    }

    #[test]
    fn workflow_definition_probe_accepts_a_file_or_directory() {
        let dir = tempfile::tempdir().unwrap();
        let definition = dir.path().join("release-v2.mts");
        fs::write(dir.path().join(".draft.ts"), "").unwrap();
        fs::write(dir.path().join("draft copy.js"), "").unwrap();
        fs::create_dir(dir.path().join("folder.ts")).unwrap();
        assert!(crate::workflow_host::definition_files(dir.path()).unwrap().1.is_empty());
        assert!(crate::workflow_host::definition_files(&definition).unwrap().1.is_empty());
        fs::write(&definition, "").unwrap();
        assert!(!crate::workflow_host::definition_files(dir.path()).unwrap().1.is_empty());
        assert!(!crate::workflow_host::definition_files(&definition).unwrap().1.is_empty());
    }

    fn add(db: &Connection, id: &str, status: &str, parent: Option<&str>, started: &str) {
        db.execute(
            "INSERT INTO workflow_runs (run_id, workflow, idempotency_key, version, engine_tag,
                title, status, tags_json, parent_run_id, started_at, updated_at)
             VALUES (?1, 'review', ?1, 1, 'review-v1', ?1, ?2, '[\"bulk\"]', ?3, ?4, ?4)",
            params![id, status, parent, started],
        )
        .unwrap();
    }

    fn operator() -> McpPrincipal {
        McpPrincipal {
            peer_link: false,
            link_expires_at: None,
            session_id: "test".into(),
            thread_id: None,
            scopes: vec!["orchestration:read".into(), "orchestration:operate".into()],
            runtime_mode_ceiling: "full-access".into(),
            schedule_write: true,
            plan_only: false,
        }
    }

    #[test]
    fn cancellation_closes_unfinished_descendants_waits_and_pool_places() {
        let (dir, db) = state();
        add(&db, "parent", "paused", None, "2026-01-01");
        add(&db, "child", "running", Some("parent"), "2026-01-01");
        add(&db, "unrelated", "running", None, "2026-01-01");
        db.execute_batch(
            "INSERT INTO workflow_waits (run_id, name, workflow, token, schema_json, request_json, opened_at)
             VALUES ('child', 'ask', 'review', 'token', '{}', '{}', '2026-01-01');
             INSERT INTO workflow_pool_places (pool, size, run_id, name, state)
             VALUES ('review', 1, 'child', 'slot', 'held');
             INSERT INTO workflow_steps (run_id, name, kind, status, started_at)
             VALUES ('child', 'ask', 'wait', 'running', '2026-01-01');",
        ).unwrap();
        let request = json!({"action":"cancel","runId":"parent","reason":"obsolete"});
        let result = workflow(dir.path(), &operator(), &request).unwrap();
        assert_eq!(result["run"]["status"], "cancelled");
        assert_eq!(result["run"]["detail"], "obsolete");
        let persisted_result: Option<String> = db
            .query_row(
                "SELECT result_json FROM workflow_runs WHERE run_id = 'parent'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(persisted_result.as_deref(), Some("null"));
        let child = workflow_run_detail(dir.path(), "child").unwrap();
        assert_eq!(child["run"]["status"], "cancelled");
        assert_eq!(child["steps"][0]["status"], "failed");
        assert_eq!(workflow_run_detail(dir.path(), "unrelated").unwrap()["run"]["status"], "running");
        for table in ["workflow_waits", "workflow_pool_places"] {
            let count: i64 = db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)).unwrap();
            assert_eq!(count, 0);
        }
        assert_eq!(workflow(dir.path(), &operator(), &request).unwrap(), result);
    }

    #[test]
    fn cancellation_refuses_a_live_agent_target_before_touching_the_tree() {
        let (dir, db) = state();
        add(&db, "parent", "paused", None, "2026-01-01");
        add(&db, "child", "running", Some("parent"), "2026-01-01");
        db.execute_batch(
            "INSERT INTO workflow_steps (run_id, name, kind, status, thread_id, turn_id, started_at)
             VALUES ('child', 'agent', 'agent', 'running', 'thread', 'turn', '2026-01-01');",
        ).unwrap();
        let request = json!({"action":"cancel","runId":"parent"});
        let mut user = operator();
        user.scopes.pop();
        assert_eq!(workflow(dir.path(), &user, &request).unwrap_err(), "Access denied.");
        assert!(workflow(dir.path(), &operator(), &request).unwrap_err().contains("active agent"));
        assert_eq!(workflow_run_detail(dir.path(), "parent").unwrap()["run"]["status"], "paused");
    }

    #[test]
    fn workflow_cancellation_leaves_a_node_journal_and_its_run_tree_intact() {
        let (dir, db) = state();
        add(&db, "parent", "waiting", None, "2026-01-01");
        add(&db, "child", "waiting", Some("parent"), "2026-01-01");
        db.execute_batch(
            "UPDATE workflow_runs SET engine_tag = 'review@1' WHERE run_id = 'child';
             CREATE TABLE cluster_messages (entity_type TEXT, entity_id TEXT);
             INSERT INTO cluster_messages VALUES ('Workflow/review@1', 'child');
             INSERT INTO workflow_waits (run_id, name, workflow, token, schema_json, request_json, opened_at)
             VALUES ('child', 'review', 'review', 'token', '{}', '{}', '2026-01-01');",
        ).unwrap();

        let request = json!({"action":"cancel","runId":"parent"});
        assert!(workflow(dir.path(), &operator(), &request).unwrap_err().contains("journal"));
        assert!(workflow_cancel(dir.path(), "parent", Some("obsolete"), None).unwrap_err().contains("journal"));
        for run_id in ["parent", "child"] {
            assert_eq!(workflow_run_detail(dir.path(), run_id).unwrap()["run"]["status"], "waiting");
        }
        assert_eq!(workflow_questions(&db, None, None).unwrap()["questions"][0]["runId"], "child");

        // Other journal entities must not break cancellation of projection-only runs.
        add(&db, "other", "paused", None, "2026-01-01");
        workflow_cancel(dir.path(), "other", None, None).unwrap();
        assert_eq!(workflow_run_detail(dir.path(), "other").unwrap()["run"]["status"], "cancelled");
    }

    #[test]
    fn workflow_withdraw_only_answers_when_no_open_question_can_be_woken() {
        let (dir, db) = state();
        add(&db, "run", "waiting", None, "2026-01-01");
        db.execute_batch(
            "INSERT INTO workflow_waits (run_id, name, workflow, token, schema_json, request_json, opened_at, signalled_at)
             VALUES ('run', 'open', 'review', 'open', '{}', '{}', '2026-01-01', NULL),
                    ('run', 'closed', 'review', 'closed', '{}', '{}', '2026-01-01', '2026-01-02'),
                    ('run', 'plain', 'review', 'plain', '{}', NULL, '2026-01-01', NULL);",
        ).unwrap();
        for wait in ["missing", "closed", "plain"] {
            let request = json!({"action":"withdraw","runId":"run","wait":wait});
            let result = workflow(dir.path(), &operator(), &request).unwrap();
            assert_eq!(result["withdrawal"], "not_open");
            assert_eq!(result["run"]["runId"], "run");
        }
        let request = json!({"action":"withdraw","runId":"run","wait":"open"});
        let mut reader = operator();
        reader.scopes.pop();
        assert_eq!(workflow(dir.path(), &reader, &request).unwrap_err(), "Access denied.");
        assert!(workflow(dir.path(), &operator(), &request).unwrap_err().contains("workflow engine"));
        assert_eq!(workflow_questions(&db, None, None).unwrap()["questions"][0]["name"], "open");
    }

    #[tokio::test]
    async fn mcp_cancellation_reports_the_persisted_outcome() {
        let (dir, db) = state();
        add(&db, "run", "paused", None, "2026-01-01");
        let body = json!({
            "id": 1, "jsonrpc": "2.0", "method": "tools/call",
            "params": {"name": "t3_workflow", "arguments": {
                "action": "cancel", "runId": " run ", "reason": "superseded"
            }}
        });
        let request = Request::builder()
            .method(Method::POST)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let authority = Arc::new(
            Authority::new(dir.path(), "test".into(), "http://127.0.0.1".into()).unwrap(),
        );
        let response = handle(authority, operator(), json!({}), request).await;
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(response["result"]["structuredContent"]["run"]["status"], "cancelled", "{response}");
        assert_eq!(workflow_run_detail(dir.path(), "run").unwrap()["run"]["detail"], "superseded");
    }

    /// A moved thread's import carries 4 MiB of conversation and a 120,000-unit prompt on top,
    /// which escaping can make six times as long.
    #[tokio::test]
    async fn a_full_thread_import_is_not_too_large() {
        let (dir, _db) = state();
        let body = json!({
            "id": 1, "jsonrpc": "2.0", "method": "ping",
            "params": {"messages": "a".repeat(4 * 1024 * 1024), "continuationPrompt": "\u{1}".repeat(120_000)}
        });
        let request = Request::builder()
            .method(Method::POST)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let authority = Arc::new(
            Authority::new(dir.path(), "test".into(), "http://127.0.0.1".into()).unwrap(),
        );
        let response = handle(authority, operator(), json!({}), request).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    fn ids(value: &Value) -> Vec<&str> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|run| run["runId"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn a_filtered_list_keeps_older_runs_that_need_a_person() {
        let (_dir, db) = state();
        add(&db, "old-paused", "paused", None, "2026-01-01");
        add(&db, "old-asking", "running", None, "2026-01-01");
        add(&db, "old-done", "completed", None, "2026-01-01");
        db.execute(
            "INSERT INTO workflow_waits (run_id, name, workflow, token, schema_json, request_json, opened_at)
             VALUES ('old-asking', 'ok', 'review', 't', '{}', '{}', '2026-01-01')",
            [],
        )
        .unwrap();
        for n in 0..500 {
            add(&db, &format!("new-{n}"), "completed", None, "2026-02-01");
        }
        let listed = list_workflow_runs(&db, &json!({"tag":"bulk"})).unwrap();
        let listed = ids(&listed["runs"]);
        assert!(listed.contains(&"old-paused") && listed.contains(&"old-asking"));
        assert!(!listed.contains(&"old-done"));
        assert_eq!(listed.len(), 502);
        let completed = list_workflow_runs(&db, &json!({"status":"completed"})).unwrap();
        assert_eq!(ids(&completed["runs"]).len(), 500);
    }

    #[test]
    fn workflow_feed_previews_large_results_and_reuses_cached_previews() {
        let (dir, db) = state();
        add(&db, "legacy", "completed", None, "2026-01-01");
        add(&db, "cached", "completed", None, "2026-01-02");
        add(&db, "small", "completed", None, "2025-12-31");
        let large = json!({"summary": format!("  {}😀x\n{}", "x".repeat(289), "y".repeat(2_000)), "other": true});
        db.execute(
            "UPDATE workflow_runs SET result_json = ?1, subject_url = 'https://example.com' WHERE run_id != 'small'",
            [large.to_string()],
        ).unwrap();
        let small = json!("é".repeat(999));
        db.execute("UPDATE workflow_runs SET result_json = ?1 WHERE run_id = 'small'", [small.to_string()]).unwrap();
        db.execute(
            "INSERT INTO workflow_run_result_previews (run_id, preview_json) VALUES ('cached', ?1)",
            [json!("already cached").to_string()],
        ).unwrap();

        let [feed, _] = WorkflowFeed::default().read(dir.path(), true, false).unwrap();
        let feed = feed.unwrap();
        assert_eq!(feed["runs"][0]["result"], "already cached");
        assert_eq!(feed["runs"][1]["result"], json!({"summary": format!("{}…", "x".repeat(289))}));
        assert_eq!(feed["runs"][2]["result"], small);
        assert_eq!(list_workflow_runs(&db, &json!({})).unwrap()["runs"][0]["result"], large);
        assert_eq!(workflow_run_detail(dir.path(), "legacy").unwrap()["run"]["result"], large);
        assert_eq!(
            workflows_about(dir.path(), &json!({"subject": "https://example.com"})).unwrap()["runs"][0]["result"],
            large,
        );
    }

    #[test]
    fn run_details_summarize_the_runs_it_invoked() {
        let (dir, db) = state();
        add(&db, "parent", "completed", None, "2026-01-01");
        add(&db, "second", "completed", Some("parent"), "2026-01-03");
        add(&db, "first", "running", Some("parent"), "2026-01-02");
        add(&db, "grandchild", "completed", Some("first"), "2026-01-04");
        let detail = workflow_run_detail(dir.path(), "parent").unwrap();
        assert_eq!(ids(&detail["children"]), ["first", "second"]);
        assert_eq!(detail["children"][0]["parentRunId"], "parent");
        let leaf = workflow_run_detail(dir.path(), "second").unwrap();
        assert!(leaf.get("children").is_none(), "{leaf}");
    }
}
