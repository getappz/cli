use super::{LINK_ACTION, items, random_secret, text};
use serde_json::Value;
use std::fmt::Write;

pub(super) fn escape(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for ch in text.chars() {
        output.push_str(match ch {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' => "&quot;",
            '\'' => "&#39;",
            _ => {
                output.push(ch);
                continue;
            }
        });
    }
    output
}

const CSS: &str = r#"
    :root{color-scheme:light dark;font:15px/1.5 system-ui,sans-serif;--border:light-dark(#d7dce3,#39414b);--panel:light-dark(#fff,#1c2129);--bg:light-dark(#f4f6f8,#15191f);--muted:light-dark(#4d5b6b,#bac4d0);--accent:light-dark(#174b84,#9ac7ff)}
    *{box-sizing:border-box} body{margin:0;background:var(--bg);color:CanvasText}
    header{border-bottom:1px solid var(--border);background:var(--panel)} .top,main{max-width:1180px;margin:auto;padding:16px 24px}.top{display:flex;align-items:center;gap:16px;flex-wrap:wrap}
    h1{font-size:1.55rem;margin:0} h2{font-size:1.1rem;margin:0 0 12px} h3{font-size:1rem;margin:0 0 6px} p{margin:0 0 12px} small,.muted{color:var(--muted)}
    nav{display:flex;gap:8px;align-items:center;flex-wrap:wrap} nav a,a.button{padding:6px 10px;border-radius:6px} nav a[aria-current]{background:var(--bg);font-weight:600}
    a{color:var(--accent)} .grid{display:grid;grid-template-columns:minmax(0,1.2fr) minmax(0,1fr);gap:16px;align-items:start}.stack{display:grid;gap:16px}
    section,article,.notice{background:var(--panel);border:1px solid var(--border);border-radius:10px;padding:16px;overflow-wrap:anywhere}.notice{margin-bottom:16px}
    article{margin:8px 0;padding:12px}.row{display:flex;align-items:center;gap:8px;flex-wrap:wrap}
    form{margin:8px 0 0}.top form,form.inline{margin:0}.fields{display:flex;gap:10px;flex-wrap:wrap}.fields label{flex:1 1 12em}
    label{display:block;font-weight:550;margin:0 0 7px} input,textarea,button,select{font:inherit;border:1px solid var(--border);border-radius:6px;background:var(--panel);color:CanvasText;padding:6px 9px}
    input,textarea,select{display:block;width:100%;margin-top:3px} textarea{resize:vertical;min-height:68px}
    input[type=checkbox]{display:inline;width:auto;margin-right:6px}
    button{cursor:pointer} button.primary{background:light-dark(#174b84,#9ac7ff);color:light-dark(white,#13243b);border-color:transparent;font-weight:600}
    :focus-visible{outline:2px solid var(--accent);outline-offset:2px} .status{border:1px solid var(--border);border-radius:5px;padding:1px 6px}
    .message{white-space:pre-wrap;margin:4px 0 0}.transcript{margin:0 0 12px}.empty{color:var(--muted)}
    @media(max-width:760px){.grid{grid-template-columns:1fr}.top,main{padding:14px}}
"#;

pub(super) fn document(body: String) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>Projects · Appz Studio</title><style>{CSS}</style></head><body>{body}</body></html>"
    )
}

fn hidden(page: &mut String, name: &str, value: &str) {
    let _ = write!(
        page,
        "<input type=\"hidden\" name=\"{name}\" value=\"{}\">",
        escape(value)
    );
}

fn form(page: &mut String, project: &str, csrf: &str, operation: &str, revision: Option<u64>) {
    page.push_str("<form method=\"post\" action=\"/action\">");
    hidden(page, "csrf", csrf);
    hidden(page, "projectId", project);
    hidden(page, "operation", operation);
    if let Some(revision) = revision {
        hidden(page, "revision", &revision.to_string());
    }
}

fn linked_thread_url(project: &str, task: &str, offset: u64) -> String {
    format!(
        "/?projectId={}&amp;view=linkedThread&amp;taskId={}&amp;offset={offset}",
        super::url_encode(project),
        super::url_encode(task)
    )
}

pub(super) fn linked_thread(
    project: &str,
    task: &str,
    offset: u32,
    result: super::Result<&Value>,
) -> String {
    let mut page = format!(
        "<header><div class=\"top\"><h1>Linked worker thread</h1>
         <a href=\"/?projectId={}\">Back to Projects</a></div></header><main>",
        super::url_encode(project)
    );
    match result {
        Ok(thread) => {
            let _ = write!(
                page,
                "<section><h2>{}</h2><small>{}</small>",
                escape(text(thread, "title")),
                escape(text(thread, "status"))
            );
            let messages = items(thread, "/messages");
            if messages.is_empty() {
                page.push_str("<p class=\"empty\">No messages on this page.</p>");
            }
            for message in messages {
                let role = if message["role"] == "user" {
                    "Request"
                } else {
                    "Worker"
                };
                let _ = write!(
                    page,
                    "<article><h3>{role}</h3><p class=\"message\">{}</p>",
                    escape(text(message, "text"))
                );
                if message["truncated"] == true {
                    page.push_str("<small>Message shortened for this view.</small>");
                }
                page.push_str("</article>");
            }
            if let Some(older) = thread["olderOffset"].as_u64() {
                let _ = write!(
                    page,
                    "<a class=\"button\" href=\"{}\">Older messages</a>",
                    linked_thread_url(project, task, older)
                );
            }
            let _ = write!(
                page,
                "<a class=\"button\" href=\"{}\">{}</a>",
                linked_thread_url(project, task, 0),
                if offset == 0 {
                    "Refresh"
                } else {
                    "Latest messages"
                }
            );
            page.push_str("</section>");
        }
        Err(message) => super::render_notice(&mut page, Some(message)),
    }
    page.push_str("</main>");
    page
}

pub(super) fn header(page: &mut String, projects: &[Value], selected: &str, csrf: &str) {
    page.push_str("<header><div class=\"top\"><h1>Projects</h1><nav aria-label=\"Projects\">");
    for project in projects {
        let id = text(project, "id");
        let current = if id == selected {
            " aria-current=\"page\""
        } else {
            ""
        };
        let _ = write!(
            page,
            "<a href=\"/?projectId={}\"{current}>{}</a>",
            super::url_encode(id),
            escape(text(project, "title"))
        );
    }
    page.push_str("</nav>");
    form(page, selected, csrf, "addProject", None);
    page.push_str("<button type=\"submit\">Add project</button></form></div></header>");
}

fn fields(page: &mut String, provider: &str, model: &str) {
    let _ = write!(
        page,
        "<div class=\"fields\"><label>Provider instance<input required name=\"provider\" maxlength=\"128\" list=\"project-providers\" value=\"{}\"></label>\
        <label>Model<input required name=\"model\" maxlength=\"128\" value=\"{}\"></label></div>",
        escape(provider),
        escape(model)
    );
    hidden(page, "key", &random_secret());
}

fn thread_button(page: &mut String, project: &str, csrf: &str, thread: &str, label: &str) {
    if thread.is_empty() {
        return;
    }
    form(page, project, csrf, LINK_ACTION, None);
    hidden(page, "threadId", thread);
    let _ = write!(page, "<button type=\"submit\">{label}</button></form>");
}

pub(super) fn render_inbox(
    page: &mut String,
    project: &str,
    csrf: &str,
    overview: &Value,
    inbox: super::Result<&Value>,
) {
    let _ = write!(
        page,
        "<section><div class=\"row\"><h2>Needs review</h2><a href=\"/?projectId={}\">Refresh</a></div>",
        super::url_encode(project)
    );
    match inbox {
        Ok(inbox) if inbox["revision"].is_u64() => {
            let entries = items(inbox, "/items");
            if entries.is_empty() {
                page.push_str("<p class=\"empty\">No runs awaiting review.</p>");
            }
            for entry in entries {
                let task = text(entry, "taskId");
                let run = text(entry, "runId");
                let _ = write!(
                    page,
                    "<article><h3>{}</h3><p class=\"message\">{}</p>",
                    escape(text(entry, "text")),
                    escape(
                        entry["output"]
                            .as_str()
                            .filter(|output| !output.is_empty())
                            .unwrap_or("No text output.")
                    ),
                );
                if items(overview, "/tasks").iter().any(|candidate| {
                    text(candidate, "id") == task && candidate["linkedWorker"].is_object()
                }) {
                    let _ = write!(
                        page,
                        "<a class=\"button\" href=\"{}\">Open linked worker thread</a>",
                        linked_thread_url(project, task, 0)
                    );
                } else {
                    thread_button(
                        page,
                        project,
                        csrf,
                        text(entry, "threadId"),
                        "Open worker thread",
                    );
                }
                if !task.is_empty() && !run.is_empty() {
                    for (outcome, label) in
                        [("accept", "Accept"), ("requestChanges", "Request changes")]
                    {
                        form(
                            page,
                            project,
                            csrf,
                            "reviewTask",
                            inbox["revision"].as_u64(),
                        );
                        hidden(page, "taskId", task);
                        hidden(page, "runId", run);
                        hidden(page, "outcome", outcome);
                        if outcome == "requestChanges" {
                            page.push_str("<label>Feedback<textarea name=\"feedback\" required maxlength=\"4096\"></textarea></label>");
                        }
                        let _ = write!(page, "<button type=\"submit\">{label}</button></form>");
                    }
                }
                page.push_str("</article>");
            }
        }
        Ok(_) => super::render_notice(page, Some("The review inbox is unavailable.")),
        Err(error) => super::render_notice(page, Some(error)),
    }
    page.push_str("</section>");
}

fn design_form(page: &mut String, project: &str, thread: &str, csrf: &str, operation: &str) {
    form(page, project, csrf, operation, None);
    hidden(page, "view", "design");
    hidden(page, "threadId", thread);
}

pub(super) fn render_design(
    page: &mut String,
    project: &Value,
    shell: &Value,
    thread_id: &str,
    csrf: &str,
    status: super::Result<&Value>,
) {
    let project_id = text(project, "id");
    let _ = write!(
        page,
        "<div class=\"row\"><h2>Design · {}</h2><a class=\"button\" href=\"/?projectId={}\">Exit Design</a></div>",
        escape(text(project, "title")),
        super::url_encode(project_id)
    );
    let selection = match status {
        Ok(selection) => selection,
        Err(error) => {
            let _ = write!(
                page,
                "<p class=\"notice\" role=\"status\">{}</p>",
                escape(error)
            );
            return;
        }
    };
    let threads: Vec<_> = items(shell, "/threads")
        .iter()
        .filter(|thread| {
            text(thread, "projectId") == project_id
                && !text(thread, "id").is_empty()
                && thread["archivedAt"].is_null()
        })
        .collect();
    let thread = threads
        .iter()
        .find(|thread| text(thread, "id") == thread_id);
    let thread_id = thread.map_or("", |thread| text(thread, "id"));
    page.push_str("<div class=\"grid\"><div class=\"stack\"><section><h2>Design system</h2>");
    if selection.is_null() {
        page.push_str("<p>No design system selected.</p>");
    }
    page.push_str(
        "<p class=\"muted\">Use paths relative to the project root on the project host.</p>",
    );
    design_form(page, project_id, thread_id, csrf, "designSelect");
    for (name, label, required) in [
        (
            "designFile",
            "Design rules",
            " required placeholder=\"DESIGN.md\"",
        ),
        ("tokensFile", "Tokens (optional)", ""),
        ("componentsFile", "Component guidance (optional)", ""),
    ] {
        let _ = write!(
            page,
            "<label>{label}<input name=\"{name}\" maxlength=\"1024\" value=\"{}\"{required}></label>",
            escape(text(selection, name))
        );
    }
    let submit = if selection.is_null() {
        "Select design system"
    } else {
        "Save selection"
    };
    let _ = write!(page, "<button type=\"submit\">{submit}</button></form>");
    if !selection.is_null() {
        design_form(page, project_id, thread_id, csrf, "designClear");
        page.push_str("<button type=\"submit\">Clear selection</button></form>");
    }
    page.push_str("</section><section><h2>Import DesignFlare export</h2>");
    design_form(page, project_id, thread_id, csrf, "designImport");
    page.push_str("<label>Path to JSON export<input name=\"sourceFile\" maxlength=\"1024\" required></label><button type=\"submit\">Import files</button></form></section></div>");

    page.push_str("<div class=\"stack\"><section><h2>Design thread</h2>");
    if threads.is_empty() {
        page.push_str("<p>Start a thread in this project to send a design request.</p>");
    } else {
        page.push_str("<form method=\"get\" action=\"/\">");
        hidden(page, "projectId", project_id);
        hidden(page, "view", "design");
        if let Some(thread) = thread {
            let _ = write!(
                page,
                "<p>Selected thread <strong>{}</strong></p>",
                escape(text(thread, "title"))
            );
        }
        page.push_str("<label>Project thread<select name=\"threadId\" required>");
        for thread in threads {
            let id = text(thread, "id");
            let selected = if id == thread_id { " selected" } else { "" };
            let _ = write!(
                page,
                "<option value=\"{}\"{selected}>{}</option>",
                escape(id),
                escape(text(thread, "title"))
            );
        }
        page.push_str("</select></label><button type=\"submit\">Select thread</button></form>");
    }
    if !thread_id.is_empty() {
        if selection.is_null() {
            page.push_str("<p>Select a design system to send a design request.</p>");
        } else {
            design_form(page, project_id, thread_id, csrf, "designSend");
            hidden(page, "key", &random_secret());
            page.push_str("<label>Design request<textarea name=\"text\" required maxlength=\"32000\"></textarea></label><button class=\"primary\" type=\"submit\">Send design request</button></form>");
        }
        design_form(page, project_id, thread_id, csrf, LINK_ACTION);
        page.push_str("<button type=\"submit\">Open thread and source diff</button></form></section><section><h2>Live preview</h2><p class=\"muted\">Start the app’s dev server and enter its local URL. For a remote project, use a locally forwarded URL.</p>");
        design_form(page, project_id, thread_id, csrf, "designOpenPreview");
        page.push_str("<label>Local preview URL<input type=\"url\" name=\"previewUrl\" placeholder=\"http://localhost:5173\" required></label><button type=\"submit\">Open preview</button></form>");
        design_form(page, project_id, thread_id, csrf, "designClosePreview");
        page.push_str("<button type=\"submit\">Close preview</button></form>");
    }
    page.push_str("</section></div></div>");
}

pub(super) fn render_project(
    page: &mut String,
    project: &Value,
    overview: &Value,
    detail: &Value,
    shell: &Value,
    csrf: &str,
) {
    let project_id = text(project, "id");
    let revision = overview["revision"].as_u64().unwrap_or(0);
    let current = &overview["coordinator"];
    let thread_id = text(current, "threadId");
    let threads: Vec<_> = items(shell, "/threads")
        .iter()
        .filter(|thread| text(thread, "projectId") == project_id)
        .collect();
    let selection = &detail["projection"]["thread"]["modelSelection"];
    let defaults = &project["defaultModelSelection"];
    let provider = selection["instanceId"]
        .as_str()
        .or(defaults["instanceId"].as_str())
        .unwrap_or("claudeAgent");
    let model = selection["model"]
        .as_str()
        .or(defaults["model"].as_str())
        .unwrap_or("");
    let _ = write!(
        page,
        "<div class=\"row\"><h2>{}</h2><a class=\"button\" href=\"/?projectId={}\">Refresh</a></div>",
        escape(text(project, "title")),
        super::url_encode(project_id)
    );
    page.push_str("<datalist id=\"project-providers\"><option value=\"claudeAgent\">Claude Code</option><option value=\"codex\">Codex</option></datalist><div class=\"grid\"><div class=\"stack\"><section><h2>Coordinator</h2>");
    let messages = items(detail, "/projection/messages");
    if messages.is_empty() {
        page.push_str("<p class=\"empty\">Send a request to start the project conversation.</p>");
    } else {
        page.push_str("<div class=\"transcript\" aria-label=\"Recent messages\">");
        for message in &messages[messages.len().saturating_sub(12)..] {
            let role = match text(message, "role") {
                "user" => "You",
                "assistant" => "Coordinator",
                _ => continue,
            };
            let message_text = text(message, "text");
            let message_text = message_text.rsplit_once("\n\nProject request:\n").map_or(
                message_text,
                |(_, request)| {
                    if role == "You" && message_text.starts_with("Project coordination context\n") {
                        request
                    } else {
                        message_text
                    }
                },
            );
            let _ = write!(
                page,
                "<article><small>{role}</small><div class=\"message\">{}</div></article>",
                escape(message_text)
            );
        }
        page.push_str("</div>");
    }
    form(page, project_id, csrf, "send", Some(revision));
    fields(page, provider, model);
    page.push_str("<label>Project request<textarea name=\"text\" required maxlength=\"32000\"></textarea></label><button class=\"primary\" type=\"submit\">Send to coordinator</button></form>");
    thread_button(page, project_id, csrf, thread_id, "Open coordinator thread");
    let mut candidates = threads
        .iter()
        .filter(|thread| {
            let id = text(thread, "id");
            !id.is_empty() && id != thread_id && !text(thread, "providerInstanceId").is_empty()
        })
        .peekable();
    if candidates.peek().is_some() {
        page.push_str("<details><summary>Use an existing coordinator thread</summary>");
        form(page, project_id, csrf, "selectCoordinator", Some(revision));
        page.push_str("<label>Coordinator thread<select name=\"coordinator\" required>");
        for thread in candidates {
            let choice =
                serde_json::json!([text(thread, "id"), text(thread, "providerInstanceId")]);
            option(page, &choice.to_string(), text(thread, "title"), false);
        }
        page.push_str(
            "</select></label><button type=\"submit\">Set coordinator</button></form></details>",
        );
    }
    page.push_str("</section><section><h2>Instructions</h2>");
    form(page, project_id, csrf, "instructions", Some(revision));
    let _ = write!(
        page,
        "<label>Standing instructions<textarea name=\"text\" maxlength=\"16000\">{}</textarea></label><button type=\"submit\">Save instructions</button></form></section>",
        escape(text(overview, "instructions"))
    );
    if overview["linkedDispatchEnabled"] == true {
        render_linked_access(page, project_id, csrf, revision, overview);
    }
    page.push_str("</div>");

    page.push_str("<div class=\"stack\"><section><h2>Tasks</h2>");
    for task in items(overview, "/tasks") {
        let task_id = text(task, "id");
        let needs_revision =
            task["taskStatus"] == "pending" && task["workerReview"]["feedback"].is_string();
        let status = if needs_revision {
            "pending"
        } else {
            text(task, "status")
        };
        let task_thread = text(task, "threadId");
        let linked = task["linkedWorker"].is_object();
        let blocked = !items(task, "/blockedBy").is_empty();
        let shell_thread = (!linked)
            .then(|| {
                items(shell, "/threads")
                    .iter()
                    .find(|t| text(t, "id") == task_thread && text(t, "projectId") == project_id)
            })
            .flatten();
        let needs_attention = task.get("pendingReview").map_or_else(
            || shell_thread.is_some_and(|t| t["pendingRuntimeRequest"].is_object()),
            Value::is_object,
        );
        let worker = shell_thread.map(|thread| &thread["modelSelection"]);
        let _ = write!(
            page,
            "<article><div class=\"row\"><h3>{}</h3><small class=\"status\">{}</small></div>",
            escape(text(task, "text")),
            escape(if needs_attention {
                "Needs approval or input"
            } else if blocked {
                "Waiting for prerequisite"
            } else if needs_revision {
                "Changes requested"
            } else {
                status
            })
        );
        let scheduled_for = text(task, "scheduledFor");
        if !scheduled_for.is_empty() {
            let due = escape(scheduled_for);
            let _ = write!(
                page,
                "<small>Scheduled for <time datetime=\"{due}\">{due}</time></small>"
            );
        }
        for pr in items(task, "/pullRequests") {
            if let Some(url) = safe_link(text(pr, "url")) {
                form(page, project_id, csrf, "openReview", None);
                hidden(page, "taskId", task_id);
                hidden(page, "reviewUrl", url.as_str());
                page.push_str("<button type=\"submit\">Open pull request</button></form>");
            }
        }
        if linked {
            let worker = &task["linkedWorker"];
            let _ = write!(
                page,
                "<small>Linked environment {}</small>",
                escape(text(worker, "environmentId"))
            );
            if let Some(output) = worker.pointer("/result/output").and_then(Value::as_str) {
                let _ = write!(page, "<p class=\"message\">{}</p>", escape(output));
            }
            form(page, project_id, csrf, "reconcileLinked", None);
            hidden(page, "taskId", task_id);
            page.push_str("<button type=\"submit\">Refresh linked worker</button></form>");
            if !task_thread.is_empty() {
                let _ = write!(
                    page,
                    "<a class=\"button\" href=\"{}\">Open linked worker thread</a>",
                    linked_thread_url(project_id, task_id, 0)
                );
            }
        } else {
            thread_button(
                page,
                project_id,
                csrf,
                task_thread,
                if needs_attention {
                    "Review in thread"
                } else {
                    "Open worker thread"
                },
            );
        }
        if !blocked
            && matches!(
                status,
                "pending" | "failed" | "interrupted" | "canceled" | "cancelled" | "blocked"
            )
        {
            if !linked {
                let operation = if needs_revision { "send" } else { "launch" };
                form(page, project_id, csrf, operation, Some(revision));
                hidden(page, "taskId", task_id);
                if needs_revision {
                    hidden(page, "text", "Revise the result using the review feedback.");
                }
                fields(
                    page,
                    worker.map_or("codex", |w| text(w, "instanceId")),
                    worker.map_or("", |w| text(w, "model")),
                );
                let label = if needs_revision {
                    "Launch revision"
                } else {
                    "Approve and launch"
                };
                let _ = write!(page, "<button type=\"submit\">{label}</button></form>");
            }
            if overview["linkedDispatchEnabled"] == true
                && overview["linkedEnvironments"]
                    .as_array()
                    .is_none_or(|choices| !choices.is_empty())
            {
                page.push_str("<details><summary>Launch on a linked host</summary>");
                form(page, project_id, csrf, "launchLinked", Some(revision));
                hidden(page, "taskId", task_id);
                fields(page, "codex", "");
                if let Some(hosts) = overview["linkedEnvironments"].as_array() {
                    page.push_str(
                        "<label>Linked environment<select name=\"environmentId\" required>",
                    );
                    for host in hosts {
                        option(
                            page,
                            text(host, "environmentId"),
                            text(host, "label"),
                            false,
                        );
                    }
                    page.push_str("</select></label>");
                } else {
                    page.push_str("<label>Linked environment ID<input required name=\"environmentId\" maxlength=\"128\"></label>");
                }
                page.push_str(concat!(
                    "<label>Target project ID<input required name=\"targetProjectId\" maxlength=\"128\"></label>",
                    "<label><input type=\"checkbox\" name=\"forwardContext\" value=\"yes\" required>Share the task, standing instructions, and recent decisions</label>",
                    "<button type=\"submit\">Approve and launch on linked host</button></form></details>"
                ));
            }
        }
        if let Some(selection) = worker {
            page.push_str("<details><summary>Send a follow-up</summary>");
            form(page, project_id, csrf, "send", Some(revision));
            hidden(page, "taskId", task_id);
            hidden(page, "provider", text(selection, "instanceId"));
            hidden(page, "model", text(selection, "model"));
            hidden(page, "key", &random_secret());
            page.push_str("<label>Worker follow-up<textarea name=\"text\" required maxlength=\"32000\"></textarea></label><button type=\"submit\">Send to worker</button></form></details>");
        }
        if !linked {
            page.push_str("<details><summary>Update task</summary>");
            form(page, project_id, csrf, "updateTask", Some(revision));
            hidden(page, "taskId", task_id);
            page.push_str("<label>Task status<select name=\"status\" required>");
            let statuses = [
                ("pending", "Pending"),
                ("running", "Running"),
                ("blocked", "Blocked"),
                ("completed", "Completed"),
                ("failed", "Failed"),
                ("canceled", "Canceled"),
            ];
            option(
                page,
                "",
                "Choose a status",
                !statuses.iter().any(|(key, _)| *key == status),
            );
            for (key, label) in statuses {
                option(page, key, label, key == status);
            }
            page.push_str("</select></label>");
            if !threads.is_empty() {
                page.push_str("<label>Worker thread<select name=\"threadId\">");
                option(page, "", "Keep current thread", true);
                for thread in &threads {
                    option(page, text(thread, "id"), text(thread, "title"), false);
                }
                page.push_str("</select></label>");
            }
            page.push_str("<button type=\"submit\">Save task</button></form></details>");
        }
        page.push_str("</article>");
    }
    form(page, project_id, csrf, "createTask", Some(revision));
    page.push_str(
        "<label>Task<textarea name=\"text\" required maxlength=\"16000\"></textarea></label>",
    );
    if !items(overview, "/tasks").is_empty() {
        page.push_str("<label>Prerequisite<select name=\"prerequisite\">");
        option(page, "", "None", true);
        for task in items(overview, "/tasks") {
            option(page, text(task, "id"), text(task, "text"), false);
        }
        page.push_str("</select></label>");
    }
    page.push_str("<button type=\"submit\">Add task</button></form>");
    if let Some(schedules) = overview["scheduledTasks"].as_array() {
        render_schedules(page, project_id, csrf, revision, schedules);
    }
    page.push_str("</section><section><h2>Shared decisions</h2>");
    for decision in items(overview, "/decisions") {
        let _ = write!(
            page,
            "<article><p class=\"message\">{}</p>",
            escape(text(decision, "text"))
        );
        page.push_str("<details><summary>Edit decision</summary>");
        form(page, project_id, csrf, "editDecision", Some(revision));
        hidden(page, "decisionId", text(decision, "id"));
        let _ = write!(
            page,
            "<label>Decision<textarea name=\"text\" required maxlength=\"16000\">{}</textarea></label><button type=\"submit\">Save decision edit</button></form></details>",
            escape(text(decision, "text"))
        );
        form(page, project_id, csrf, "forget", Some(revision));
        hidden(page, "decisionId", text(decision, "id"));
        page.push_str("<button type=\"submit\">Forget decision</button></form></article>");
    }
    if !threads.is_empty() || !thread_id.is_empty() {
        form(page, project_id, csrf, "remember", Some(revision));
        if threads.is_empty() {
            hidden(page, "sourceThreadId", thread_id);
        } else {
            page.push_str("<label>Source thread<select name=\"sourceThreadId\" required>");
            for thread in &threads {
                let id = text(thread, "id");
                option(page, id, text(thread, "title"), id == thread_id);
            }
            page.push_str("</select></label>");
        }
        page.push_str("<label>Decision<textarea name=\"text\" required maxlength=\"16000\"></textarea></label><button type=\"submit\">Save decision</button></form>");
    } else {
        page.push_str("<p class=\"empty\">Start the coordinator to save a decision with its source thread.</p>");
    }
    if !overview["referenceSources"].is_array() {
        page.push_str("</section></div></div>");
        return;
    }
    page.push_str("</section><section><h2>References</h2>");
    for reference in items(overview, "/references") {
        let id = text(reference, "id");
        let _ = write!(
            page,
            "<article><h3>{}</h3><div class=\"row\">",
            escape(text(reference, "name"))
        );
        form(page, project_id, csrf, "openReference", None);
        hidden(page, "referenceId", id);
        page.push_str("<button type=\"submit\">Download</button></form>");
        form(page, project_id, csrf, "removeReference", Some(revision));
        hidden(page, "referenceId", id);
        page.push_str("<button type=\"submit\">Remove reference</button></form></div></article>");
    }
    let sources = items(overview, "/referenceSources");
    if sources.is_empty() && items(overview, "/references").is_empty() {
        page.push_str("<p class=\"empty\">Attach a file to a project thread to add it here.</p>");
    }
    if !sources.is_empty() {
        form(page, project_id, csrf, "addReference", Some(revision));
        page.push_str("<label>Recent thread attachments <select name=\"source\" required>");
        for source in sources {
            let value =
                serde_json::json!([text(source, "sourceThreadId"), text(source, "attachmentId")]);
            let _ = write!(
                page,
                "<option value=\"{}\">{} · {}</option>",
                escape(&value.to_string()),
                escape(text(source, "name")),
                escape(text(source, "threadTitle"))
            );
        }
        page.push_str("</select></label><button type=\"submit\">Add reference</button></form>");
    }
    page.push_str("</section></div></div>");
}

fn option(page: &mut String, value: &str, label: &str, selected: bool) {
    let selected = if selected { " selected" } else { "" };
    let _ = write!(
        page,
        "<option value=\"{}\"{selected}>{}</option>",
        escape(value),
        escape(label)
    );
}

fn render_schedules(
    page: &mut String,
    project: &str,
    csrf: &str,
    revision: u64,
    schedules: &[Value],
) {
    page.push_str("<details><summary>Schedule a task</summary>");
    form(page, project, csrf, "scheduleTask", Some(revision));
    page.push_str(concat!(
        "<label>Task<textarea name=\"text\" required maxlength=\"32000\"></textarea></label>",
        "<label>Queue at (UTC)<input type=\"datetime-local\" name=\"dueAt\" required></label>",
        "<button type=\"submit\">Schedule task</button></form></details>"
    ));
    if schedules.is_empty() {
        return;
    }
    page.push_str("<details><summary>Scheduled tasks</summary>");
    for schedule in schedules {
        let due = escape(text(schedule, "dueAt"));
        let status = text(schedule, "status");
        let _ = write!(
            page,
            "<article><h3>{}</h3><time datetime=\"{due}\">{due}</time> <small>{}</small>",
            escape(text(schedule, "text")),
            escape(status)
        );
        if status == "scheduled" {
            form(page, project, csrf, "cancelSchedule", Some(revision));
            hidden(page, "scheduleId", text(schedule, "id"));
            page.push_str("<button type=\"submit\">Cancel schedule</button></form>");
        }
        page.push_str("</article>");
    }
    page.push_str("</details>");
}

fn render_linked_access(
    page: &mut String,
    project: &str,
    csrf: &str,
    revision: u64,
    overview: &Value,
) {
    page.push_str("<section><details><summary>Linked project access</summary>");
    let _ = write!(
        page,
        "<label>Project ID<input readonly value=\"{}\"></label>",
        escape(project)
    );
    let grants = items(overview, "/linkedGrants");
    for client in items(overview, "/linkedClients") {
        let id = text(client, "sessionId");
        if id.is_empty() {
            continue;
        }
        let label = client["label"].as_str().unwrap_or(id);
        let granted = grants.iter().any(|grant| grant == id);
        form(page, project, csrf, "authorizeLinked", Some(revision));
        hidden(page, "peerSessionId", id);
        hidden(page, "allowed", if granted { "no" } else { "yes" });
        let action = if granted {
            "Revoke access for"
        } else {
            "Grant access to"
        };
        let _ = write!(
            page,
            "<button type=\"submit\">{action} {}</button></form>",
            escape(label)
        );
    }
    page.push_str("</details></section>");
}

pub(super) fn safe_link(raw: &str) -> Option<tauri::Url> {
    let url = tauri::Url::parse(raw).ok()?;
    (url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}
