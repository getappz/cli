use crate::{
    DesktopState, bridge,
    sidecar::{ServerRuntime, project_request, random_secret, url_encode},
};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{collections::BTreeMap, fmt::Write};
use tauri::{
    AppHandle, Manager, Url, WebviewUrl, WebviewWindowBuilder,
    http::{Method, Request, Response, StatusCode, header},
    menu::{Menu, MenuItem, Submenu},
};

mod render;
use render::{
    document, escape, header as page_header, render_design, render_inbox, render_project, safe_link,
};

#[cfg(test)]
mod tests;

pub(super) const SCHEME: &str = "t3-projects";
pub(super) const LABEL: &str = "projects";
const MENU_ID: &str = "open-t3-projects";
const LINK_ACTION: &str = "openThread";
const COORDINATE: &str = "/api/projects/coordinate";
const DESIGN: &str = "/api/projects/design";
const DESIGN_TURN: &str = "/api/design/turn";
pub(super) const PREVIEW: &str = "design-preview";
const DESIGN_UNAVAILABLE: &str = "Design Mode requires a Rust T3 sidecar with Design support.";
const UNAVAILABLE: &str =
    "Project coordination requires a running Rust T3 server with project support.";
type Form = BTreeMap<String, String>;
type Result<T> = std::result::Result<T, &'static str>;

pub(super) struct Session(String);

impl Session {
    pub(super) fn new() -> Self {
        Self(random_secret())
    }

    fn form_key(&self, bearer: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.0.as_bytes()).expect("project form key");
        mac.update(bearer.as_bytes());
        format!("{:x}", mac.finalize().into_bytes())
    }
}

pub(super) fn install_menu(app: &AppHandle) -> tauri::Result<()> {
    let menu = Menu::default(app)?;
    let open = MenuItem::with_id(
        app,
        MENU_ID,
        "Open Projects",
        true,
        Some("CmdOrCtrl+Shift+Y"),
    )?;
    menu.append(&Submenu::with_items(app, "Projects", true, &[&open])?)?;
    app.set_menu(menu)?;
    Ok(())
}

pub(super) fn on_menu(app: &AppHandle, event: tauri::menu::MenuEvent) {
    if event.id() == MENU_ID
        && let Err(error) = open(app)
    {
        eprintln!("Could not open the project view: {error}");
    }
}

fn navigation_allowed(url: &Url) -> bool {
    matches!(
        (url.scheme(), url.host_str()),
        (SCHEME, Some("localhost")) | ("http" | "https", Some("t3-projects.localhost"))
    ) && matches!(url.path(), "/" | "/action")
}

fn open(app: &AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window(LABEL) {
        window.show()?;
        return window.set_focus();
    }
    let url = Url::parse("t3-projects://localhost/").expect("project view URL");
    let window = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::CustomProtocol(url))
        .title("Projects · Appz Studio")
        .inner_size(1100.0, 800.0)
        .min_inner_size(570.0, 420.0)
        .center()
        .on_navigation(navigation_allowed)
        .build()?;
    let app = app.clone();
    window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            close_preview(&app);
        }
    });
    Ok(())
}

fn response(status: StatusCode, body: String) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header("X-Content-Type-Options", "nosniff")
        .body(document(body).into_bytes())
        .expect("project view response headers")
}

pub(super) fn protocol(
    context: tauri::UriSchemeContext<'_, tauri::Wry>,
    request: Request<Vec<u8>>,
    responder: tauri::UriSchemeResponder,
) {
    if context.webview_label() != LABEL {
        responder.respond(response(StatusCode::FORBIDDEN, String::new()));
        return;
    }
    let app = context.app_handle().clone();
    tauri::async_runtime::spawn_blocking(move || {
        responder.respond(handle(&app, request));
    });
}

fn handle(app: &AppHandle, request: Request<Vec<u8>>) -> Response<Vec<u8>> {
    let path = request.uri().path();
    let (mut fields, post) = match (request.method(), path) {
        (&Method::GET, "/") => (
            parse_form(request.uri().query().unwrap_or_default().as_bytes()).unwrap_or_default(),
            false,
        ),
        (&Method::POST, "/action") => {
            if !request
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.split(';').next() == Some("application/x-www-form-urlencoded"))
            {
                return response(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "<main>Unsupported project form.</main>".into(),
                );
            }
            let Ok(fields) = parse_form(request.body()) else {
                return response(
                    StatusCode::BAD_REQUEST,
                    "<main>Invalid project form.</main>".into(),
                );
            };
            (fields, true)
        }
        _ => return response(StatusCode::NOT_FOUND, String::new()),
    };
    let runtime = app
        .state::<DesktopState>()
        .server
        .lock()
        .ok()
        .and_then(|runtime| runtime.clone());
    let Some(runtime) = runtime.filter(|r| r.native_rust) else {
        close_preview(app);
        return response(StatusCode::OK, unavailable_page(UNAVAILABLE));
    };
    let Some(bearer) = runtime.bearer_token.as_deref() else {
        close_preview(app);
        return response(StatusCode::OK, unavailable_page(UNAVAILABLE));
    };
    let csrf = &app.state::<Session>().form_key(bearer);
    if post && fields.get("csrf") != Some(csrf) {
        return response(
            StatusCode::FORBIDDEN,
            "<main>The project session changed. <a href=\"/\">Open Projects</a> and retry.</main>"
                .into(),
        );
    }
    // Leaving Design closes its preview; reloads and thread changes within Design keep it.
    if !post && fields.get("view").is_none_or(|view| view != "design") {
        close_preview(app);
    }
    let notice = match post.then(|| run_action(app, &runtime, &fields)) {
        Some(Ok(Some(id))) => {
            fields.insert("projectId".into(), id);
            None
        }
        Some(Err(message)) => Some(message),
        Some(Ok(None))
            if fields
                .get("operation")
                .is_some_and(|op| op == "designImport") =>
        {
            Some(
                "Created DESIGN.md and design.tokens.json. Select them to use them in Design turns.",
            )
        }
        Some(Ok(None)) if fields.get("operation").is_some_and(|op| op == "designSend") => {
            Some("Design request submitted.")
        }
        _ => None,
    };
    let selected = fields.get("projectId").map_or("", String::as_str);
    let page = if !post
        && fields
            .get("view")
            .is_some_and(|view| view == "linkedThread")
    {
        linked_thread_page(&runtime, selected, &fields)
    } else if fields.get("view").is_some_and(|view| view == "design") {
        design_page(
            &runtime,
            selected,
            fields.get("threadId").map_or("", String::as_str),
            csrf,
            notice,
        )
    } else {
        render_page(&runtime, selected, csrf, notice)
    };
    response(StatusCode::OK, page)
}

fn unavailable_page(message: &str) -> String {
    format!(
        "<main><h1>Projects</h1><p class=\"notice\" role=\"status\">{}</p><a href=\"/\">Retry</a></main>",
        escape(message)
    )
}

fn parse_form(raw: &[u8]) -> Result<Form> {
    if raw.len() > 256 * 1024 {
        return Err("Project form is too large.");
    }
    let raw = std::str::from_utf8(raw).map_err(|_| "Invalid project form.")?;
    let url =
        Url::parse(&format!("http://localhost/?{raw}")).map_err(|_| "Invalid project form.")?;
    if url.fragment().is_some() {
        return Err("Invalid project form.");
    }
    let mut result = Form::new();
    for (key, value) in url.query_pairs() {
        if result
            .insert(key.into_owned(), value.into_owned())
            .is_some()
        {
            return Err("Duplicate project form field.");
        }
    }
    Ok(result)
}

fn required<'a>(fields: &'a Form, field: &str) -> Result<&'a str> {
    fields
        .get(field)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or("A required project field is missing.")
}

fn design_payload(fields: &Form) -> Result<Value> {
    let action = match required(fields, "operation")? {
        "designSelect" => "select",
        "designClear" => "clear",
        "designImport" => "import",
        _ => return Err("Unsupported Design action."),
    };
    let mut payload = json!({"projectId":required(fields, "projectId")?, "action":action});
    if action == "select" {
        let mut selection = json!({"designFile":required(fields, "designFile")?});
        for key in ["tokensFile", "componentsFile"] {
            if let Ok(path) = required(fields, key) {
                selection[key] = json!(path);
            }
        }
        payload["selection"] = selection;
    }
    if action == "import" {
        payload["sourceFile"] = json!(required(fields, "sourceFile")?);
    }
    Ok(payload)
}

fn design_turn_payload(fields: &Form) -> Result<Value> {
    let key = required(fields, "key")?;
    Ok(json!({
        "type":"message.dispatch", "commandId":key, "messageId":format!("message-{key}"),
        "threadId":required(fields, "threadId")?, "text":required(fields, "text")?,
        "createdBy":"user", "creationSource":"web", "attachments":[],
        "dispatchMode":{"type":"queue_after_active"}, "design":true
    }))
}

fn preview_url(raw: &str, sidecar_port: u16) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| "Enter the local development server URL.")?;
    if !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        || !url.port().is_some_and(|port| port != sidecar_port)
        || !preview_navigation(&url, &url)
    {
        return Err(
            "Enter a loopback development server URL with a separate port, such as http://localhost:5173.",
        );
    }
    Ok(url)
}

fn preview_navigation(origin: &Url, target: &Url) -> bool {
    matches!(target.scheme(), "http" | "https")
        && target.origin() == origin.origin()
        && target.username().is_empty()
        && target.password().is_none()
}

pub(super) fn close_preview(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(PREVIEW) {
        let _ = window.destroy();
    }
}

fn open_preview(app: &AppHandle, url: Url) -> Result<()> {
    close_preview(app);
    let origin = url.clone();
    WebviewWindowBuilder::new(app, PREVIEW, WebviewUrl::External(url))
        .title("Design Preview · Appz Studio")
        .inner_size(1024.0, 760.0)
        .incognito(true)
        .on_navigation(move |target| preview_navigation(&origin, target))
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
        .build()
        .map_err(|_| "Could not open the Design preview.")?;
    Ok(())
}

fn coordination_payload(fields: &Form) -> Result<Value> {
    let operation = required(fields, "operation")?;
    let project = required(fields, "projectId")?;
    if operation == "reconcileLinked" {
        return Ok(
            json!({"operation":operation,"projectId":project,"taskId":required(fields,"taskId")?}),
        );
    }
    let revision = required(fields, "revision")?
        .parse::<u64>()
        .map_err(|_| "Invalid project revision.")?;
    let mut payload =
        json!({"operation":operation, "projectId":project, "expectedRevision":revision});
    match operation {
        "instructions" => {
            payload["text"] = json!(fields.get("text").ok_or("Missing instructions.")?)
        }
        "remember" => {
            payload["text"] = json!(required(fields, "text")?);
            payload["sourceThreadId"] = json!(required(fields, "sourceThreadId")?);
        }
        "editDecision" => {
            payload["decisionId"] = json!(required(fields, "decisionId")?);
            payload["text"] = json!(required(fields, "text")?);
        }
        "forget" => payload["decisionId"] = json!(required(fields, "decisionId")?),
        "createTask" => {
            payload["text"] = json!(required(fields, "text")?);
            if let Ok(prerequisite) = required(fields, "prerequisite") {
                payload["dependencyIds"] = json!([prerequisite]);
            }
        }
        "reviewTask" => {
            payload["taskId"] = json!(required(fields, "taskId")?);
            payload["runId"] = json!(required(fields, "runId")?);
            let outcome = required(fields, "outcome")?;
            match outcome {
                "accept" => {}
                "requestChanges" => payload["feedback"] = json!(required(fields, "feedback")?),
                _ => return Err("Choose a review decision."),
            }
            payload["outcome"] = json!(outcome);
        }
        "scheduleTask" => {
            let due = required(fields, "dueAt")?;
            if due.len() != 16 || !due.is_ascii() {
                return Err("Choose a date and time in UTC.");
            }
            payload["text"] = json!(required(fields, "text")?);
            payload["dueAt"] = json!(format!("{due}:00Z"));
        }
        "cancelSchedule" => payload["scheduleId"] = json!(required(fields, "scheduleId")?),
        "authorizeLinked" => {
            payload["peerSessionId"] = json!(required(fields, "peerSessionId")?);
            payload["allowed"] = match required(fields, "allowed")? {
                "yes" => json!(true),
                "no" => json!(false),
                _ => return Err("Choose whether to allow this linked host."),
            };
        }
        "selectCoordinator" => {
            let [thread, provider]: [String; 2] =
                serde_json::from_str(required(fields, "coordinator")?)
                    .map_err(|_| "Choose a coordinator thread.")?;
            payload["threadId"] = json!(thread);
            payload["providerInstanceId"] = json!(provider);
        }
        "updateTask" => {
            payload["taskId"] = json!(required(fields, "taskId")?);
            payload["status"] = json!(required(fields, "status")?);
            if let Ok(thread) = required(fields, "threadId") {
                payload["threadId"] = json!(thread);
            }
        }
        "addReference" => {
            let [thread, attachment]: [String; 2] =
                serde_json::from_str(required(fields, "source")?)
                    .map_err(|_| "Choose a thread attachment.")?;
            payload["sourceThreadId"] = json!(thread);
            payload["attachmentId"] = json!(attachment);
        }
        "removeReference" => payload["referenceId"] = json!(required(fields, "referenceId")?),
        "send" | "launch" | "launchLinked" => {
            payload["idempotencyKey"] = json!(required(fields, "key")?);
            payload["providerInstanceId"] = json!(required(fields, "provider")?);
            payload["model"] = json!(required(fields, "model")?);
            if operation == "send" {
                payload["text"] = json!(required(fields, "text")?);
                if let Some(task) = fields.get("taskId") {
                    payload["taskId"] = json!(task);
                }
            } else {
                payload["taskId"] = json!(required(fields, "taskId")?);
            }
            if operation == "launchLinked" {
                if required(fields, "forwardContext")? != "yes" {
                    return Err("Approve sharing project context with the linked host.");
                }
                payload["operation"] = json!("launch");
                payload["linkedHost"] = json!({
                    "environmentId":required(fields,"environmentId")?,
                    "projectId":required(fields,"targetProjectId")?,
                    "forwardContext":true,
                });
            }
        }
        _ => return Err("Unsupported project action."),
    }
    Ok(payload)
}

fn api(runtime: &ServerRuntime, path: &str, payload: Option<&Value>) -> Result<Value> {
    let (status, body) = project_request(runtime, path, payload).ok_or(UNAVAILABLE)?;
    let linked_thread = payload.is_some_and(|request| request["operation"] == "linkedThread");
    let linked = payload.is_some_and(|request| {
        request["linkedHost"].is_object() || request["operation"] == "reconcileLinked"
    });
    match status {
        200..=299 => serde_json::from_str(&body).map_err(|_| UNAVAILABLE),
        400 if linked_thread => {
            Err("Both hosts need Rust sidecars that support linked worker transcripts.")
        }
        403 if linked_thread => Err("The linked project has not authorized access to this worker."),
        404 if linked_thread => Err("The linked worker thread is unavailable."),
        502 if linked_thread => Err("The linked host could not be reached."),
        403 if linked => Err("The linked host or target project has not authorized this dispatch."),
        404 if linked => Err("The linked environment, target project, or worker is unavailable."),
        502 if linked => Err(
            "The linked host could not be reached. Refresh the linked worker to retry a pending dispatch.",
        ),
        401 | 403 => Err(
            "The desktop session cannot access the project server. Restart the local server to reconnect.",
        ),
        404 if matches!(path, DESIGN | DESIGN_TURN) => Err(DESIGN_UNAVAILABLE),
        400 | 422 if path == DESIGN => Err(
            "Check the project-relative file paths and the format of the selected design files.",
        ),
        400 | 422 if path == DESIGN_TURN => {
            Err("Check the selected design files and the thread, then try again.")
        }
        404 if path == COORDINATE => {
            Err("This project was removed or the sidecar does not support project coordination.")
        }
        404 => Err("The selected thread or project no longer exists."),
        400 if payload.is_some_and(|request| request["operation"] == "scheduleTask") => {
            Err("Choose a valid date and time in UTC.")
        }
        409 if path == DESIGN => Err(
            "Import could not write DESIGN.md or design.tokens.json because a destination already exists.",
        ),
        409 => Err(
            "The project changed or an agent is still working. The latest state is shown below.",
        ),
        422 => Err("The selected provider, model, or Git worktree is unavailable."),
        _ => Err("The Rust sidecar rejected the project request."),
    }
}

fn overview(runtime: &ServerRuntime, project: &str) -> Result<Value> {
    let value = api(
        runtime,
        COORDINATE,
        Some(&json!({"operation":"overview","projectId":project})),
    )?;
    if value["revision"].as_u64().is_none() {
        return Err(UNAVAILABLE);
    }
    Ok(value)
}

fn thread(runtime: &ServerRuntime, project: &str, thread: &str) -> Result<Value> {
    let data = api(
        runtime,
        &format!("/api/orchestration/threads/{}/bounded", url_encode(thread)),
        None,
    )?;
    if data["projection"]["thread"]["projectId"] != project {
        return Err("The selected thread belongs to another project.");
    }
    Ok(data)
}

fn thread_url(runtime: &ServerRuntime, environment: &str, thread: &str) -> Result<Url> {
    if environment.is_empty() || thread.is_empty() {
        return Err("The T3 thread is unavailable.");
    }
    let mut url = Url::parse(&runtime.http_base_url).map_err(|_| UNAVAILABLE)?;
    url.path_segments_mut()
        .map_err(|_| UNAVAILABLE)?
        .clear()
        .extend(["threads", environment, thread]);
    Ok(url)
}

fn open_main(app: &AppHandle, url: Url) -> Result<()> {
    let window = app
        .get_webview_window("main")
        .ok_or("The main T3 window is unavailable.")?;
    window
        .navigate(url)
        .map_err(|_| "Could not open the page in T3.")?;
    window
        .show()
        .map_err(|_| "Could not show the main T3 window.")?;
    window
        .set_focus()
        .map_err(|_| "Could not focus the main T3 window.")
}

fn run_action(app: &AppHandle, runtime: &ServerRuntime, fields: &Form) -> Result<Option<String>> {
    let operation = required(fields, "operation")?;
    if operation == "addProject" {
        // An older sidecar can expose project creation without supporting coordination.
        let (status, _) =
            project_request(runtime, COORDINATE, Some(&json!({}))).ok_or(UNAVAILABLE)?;
        if status != 400 {
            return Err(UNAVAILABLE);
        }
        let Some(folder) = bridge::pick_folder(app.clone()) else {
            return Ok(None);
        };
        let folder = std::path::Path::new(&folder);
        if !folder.is_absolute() || !folder.is_dir() {
            return Err("Choose an existing project folder.");
        }
        let project = random_secret();
        let title = folder
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Project");
        api(
            runtime,
            "/api/projects/mutate",
            Some(&json!({
                "type":"project.create","commandId":random_secret(),"projectId":project,
                "title":title,"workspaceRoot":folder,
            })),
        )?;
        return Ok(Some(project));
    }
    let project = required(fields, "projectId")?;
    match operation {
        "designSelect" | "designClear" | "designImport" => {
            api(runtime, DESIGN, Some(&design_payload(fields)?))?;
        }
        "designSend" => {
            thread(runtime, project, required(fields, "threadId")?)?;
            api(runtime, DESIGN_TURN, Some(&design_turn_payload(fields)?))?;
        }
        "designOpenPreview" => {
            thread(runtime, project, required(fields, "threadId")?)?;
            design_status(runtime, project)?;
            open_preview(
                app,
                preview_url(required(fields, "previewUrl")?, runtime.port)?,
            )?;
        }
        "designClosePreview" => close_preview(app),
        LINK_ACTION => {
            let thread_id = required(fields, "threadId")?;
            thread(runtime, project, thread_id)?;
            let environment = api(runtime, "/.well-known/t3/environment", None)?;
            let environment = environment["environmentId"].as_str().ok_or(UNAVAILABLE)?;
            open_main(app, thread_url(runtime, environment, thread_id)?)?;
        }
        "openReference" => {
            let reference = required(fields, "referenceId")?;
            let ticket = api(
                runtime,
                COORDINATE,
                Some(&json!({
                    "operation":"referenceLink","projectId":project,"referenceId":reference
                })),
            )?;
            let path = ticket["relativeUrl"]
                .as_str()
                .filter(|path| path.starts_with("/api/projects/references/"))
                .ok_or("The project reference could not be opened.")?;
            let base = Url::parse(&runtime.http_base_url).map_err(|_| UNAVAILABLE)?;
            let url = base.join(path).map_err(|_| UNAVAILABLE)?;
            if url.origin() != base.origin() {
                return Err("The project reference could not be opened.");
            }
            open_main(app, url)?;
        }
        "openReview" => {
            let task = required(fields, "taskId")?;
            let review = required(fields, "reviewUrl")?;
            let snapshot = overview(runtime, project)?;
            let recorded = items(&snapshot, "/tasks")
                .iter()
                .find(|entry| text(entry, "id") == task)
                .is_some_and(|entry| {
                    items(entry, "/pullRequests").iter().any(|pr| {
                        safe_link(text(pr, "url")).is_some_and(|url| url.as_str() == review)
                    })
                });
            if !recorded || !bridge::open_external(app.clone(), review.to_owned()) {
                return Err("The linked pull request could not be opened.");
            }
        }
        _ => {
            let request = coordination_payload(fields)?;
            api(runtime, COORDINATE, Some(&request))?;
        }
    }
    Ok(None)
}

fn linked_thread_page(runtime: &ServerRuntime, project: &str, fields: &Form) -> String {
    let task = fields.get("taskId").map_or("", String::as_str);
    let offset = fields
        .get("offset")
        .map_or("0", String::as_str)
        .parse::<u32>();
    let transcript = match offset {
        Ok(offset) if !project.is_empty() && !task.is_empty() => api(
            runtime,
            COORDINATE,
            Some(
                &json!({"operation":"linkedThread","projectId":project,"taskId":task,"offset":offset}),
            ),
        ),
        _ => Err("The linked worker thread is unavailable."),
    };
    render::linked_thread(
        project,
        task,
        offset.unwrap_or(0),
        transcript.as_ref().map_err(|e| *e),
    )
}

fn design_status(runtime: &ServerRuntime, project: &str) -> Result<Value> {
    let mut value = api(
        runtime,
        DESIGN,
        Some(&json!({"projectId":project,"action":"status"})),
    )?;
    let selection = value
        .as_object_mut()
        .and_then(|data| data.remove("selection"));
    selection
        .filter(|value| value.is_null() || value["designFile"].is_string())
        .ok_or(DESIGN_UNAVAILABLE)
}

fn design_page(
    runtime: &ServerRuntime,
    project_id: &str,
    thread_id: &str,
    csrf: &str,
    notice: Option<&str>,
) -> String {
    let shell = match api(runtime, "/api/orchestration/shell", None) {
        Ok(shell) => shell,
        Err(error) => return unavailable_page(error),
    };
    let projects = items(&shell, "/projects");
    let Some(project) = projects.iter().find(|p| {
        text(p, "id") == project_id && p["archivedAt"].is_null() && !project_id.is_empty()
    }) else {
        return unavailable_page("The selected project is unavailable.");
    };
    let mut page = String::new();
    page_header(&mut page, projects, project_id, csrf);
    page.push_str("<main>");
    render_notice(&mut page, notice);
    render_design(
        &mut page,
        project,
        &shell,
        thread_id,
        csrf,
        design_status(runtime, project_id)
            .as_ref()
            .map_err(|error| *error),
    );
    page.push_str("</main>");
    page
}

fn render_notice(page: &mut String, notice: Option<&str>) {
    if let Some(message) = notice {
        let _ = write!(
            page,
            "<p class=\"notice\" role=\"status\">{}</p>",
            escape(message)
        );
    }
}

fn render_page(
    runtime: &ServerRuntime,
    selected: &str,
    csrf: &str,
    notice: Option<&str>,
) -> String {
    let shell = match api(runtime, "/api/orchestration/shell", None) {
        Ok(shell) if shell["projects"].is_array() => shell,
        Ok(_) => return unavailable_page(UNAVAILABLE),
        Err(error) => return unavailable_page(error),
    };
    let projects: Vec<_> = items(&shell, "/projects")
        .iter()
        .filter(|p| p["archivedAt"].is_null() && !text(p, "id").is_empty())
        .cloned()
        .collect();
    let selected = projects
        .iter()
        .find(|project| text(project, "id") == selected)
        .or_else(|| projects.first());
    let mut page = String::new();
    page_header(
        &mut page,
        &projects,
        selected.map_or("", |project| text(project, "id")),
        csrf,
    );
    page.push_str("<main>");
    render_notice(&mut page, notice);
    if let Some(project) = selected {
        let id = text(project, "id");
        let _ = write!(
            page,
            "<p><a class=\"button\" href=\"/?projectId={}&amp;view=design\">Open Design</a></p>",
            url_encode(id)
        );
        match overview(runtime, id) {
            Ok(mut overview) => {
                if overview["linkedDispatchEnabled"] == true
                    && let Ok(clients) = api(runtime, "/api/auth/clients", None)
                    && let Some(clients) = clients.as_array()
                {
                    overview["linkedClients"] = json!(
                        clients
                            .iter()
                            .filter(|client| {
                                client["subject"] == "mcp-client"
                                    && client["scopes"].as_array().is_some_and(|scopes| {
                                        scopes.iter().any(|s| s == "orchestration:operate")
                                    })
                            })
                            .map(|client| json!({
                                "sessionId":client["sessionId"],
                                "label":client["client"]["label"],
                            }))
                            .collect::<Vec<_>>()
                    );
                }
                let coordinator_id = text(&overview["coordinator"], "threadId");
                let detail = if coordinator_id.is_empty() {
                    Value::Null
                } else {
                    thread(runtime, id, coordinator_id).unwrap_or_default()
                };
                let inbox = api(
                    runtime,
                    COORDINATE,
                    Some(&json!({"operation":"inbox","projectId":id})),
                );
                render_inbox(
                    &mut page,
                    id,
                    csrf,
                    &overview,
                    inbox.as_ref().map_err(|error| *error),
                );
                render_project(&mut page, project, &overview, &detail, &shell, csrf);
            }
            Err(error) => {
                let _ = write!(
                    page,
                    "<p class=\"notice\" role=\"status\">{}</p><a href=\"/?projectId={}\">Retry</a>",
                    escape(error),
                    url_encode(id)
                );
            }
        }
    } else {
        page.push_str("<p>Add a local project folder to start coordinating work.</p>");
    }
    page.push_str("</main>");
    page
}

fn items<'a>(value: &'a Value, pointer: &str) -> &'a [Value] {
    value
        .pointer(pointer)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}
