use super::*;

#[test]
fn project_forms_cover_schedule_access_decisions_and_task_review() {
    let payload = |action: &str, suffix: &str| {
        let body = format!("operation={action}&projectId=home&revision=5&{suffix}");
        coordination_payload(&parse_form(body.as_bytes()).unwrap()).unwrap()
    };
    assert_eq!(
        payload("scheduleTask", "dueAt=2027-01-02T09%3A30&text=Follow+up")["dueAt"],
        "2027-01-02T09:30:00Z"
    );
    assert_eq!(payload("cancelSchedule", "scheduleId=s")["scheduleId"], "s");
    assert_eq!(
        payload("authorizeLinked", "peerSessionId=peer&allowed=yes")["allowed"],
        true
    );
    assert_eq!(
        payload("authorizeLinked", "peerSessionId=peer&allowed=no")["allowed"],
        false
    );
    assert_eq!(
        payload("editDecision", "decisionId=d&text=Changed")["text"],
        "Changed"
    );
    assert_eq!(
        payload("updateTask", "taskId=t&status=blocked&threadId=thread")["threadId"],
        "thread"
    );
    assert_eq!(
        payload(
            "selectCoordinator",
            "coordinator=%5B%22thread%22%2C%22codex%22%5D"
        )["providerInstanceId"],
        "codex"
    );
    let mut html = String::new();
    render_project(
        &mut html,
        &json!({"id":"home","title":"Home"}),
        &json!({
            "revision":5,"linkedDispatchEnabled":true,"linkedEnvironments":[{"environmentId":"env","label":"Peer Host"}],
            "linkedClients":[{"sessionId":"one","label":"Peer One"},{"sessionId":"two","label":"Peer Two"}],
            "linkedGrants":["one"],"scheduledTasks":[{"id":"s","text":"Follow up","dueAt":"2027-01-02T09:30:00.000Z","status":"scheduled"}],
            "tasks":[{"id":"t","text":"Work","status":"pending"}],"decisions":[{"id":"d","text":"Use fixtures"}],
        }),
        &Value::Null,
        &json!({"threads":[{"id":"thread","projectId":"home","providerInstanceId":"codex","title":"Existing thread"}]}),
        "csrf",
    );
    for control in [
        "Schedule task",
        "Cancel schedule",
        "Revoke access for Peer One",
        "Grant access to Peer Two",
        "Peer Host",
        "Edit decision",
        "Save task",
        "Set coordinator",
        "Source thread",
    ] {
        assert!(html.contains(control), "{control}");
    }
}
use serde_json::json;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    time::Duration,
};

#[test]
fn design_forms_send_relative_paths_and_explicit_turn_opt_in() {
    let select = parse_form(b"operation=designSelect&projectId=p&designFile=docs%2FDESIGN.md&tokensFile=&componentsFile=docs%2Fcomponents.md").unwrap();
    assert_eq!(
        design_payload(&select).unwrap(),
        json!({
            "projectId":"p","action":"select",
            "selection":{"designFile":"docs/DESIGN.md","componentsFile":"docs/components.md"}
        })
    );
    let import = parse_form(b"operation=designImport&projectId=p&sourceFile=export.json").unwrap();
    assert_eq!(
        design_payload(&import).unwrap(),
        json!({"projectId":"p","action":"import","sourceFile":"export.json"})
    );
    let send = parse_form(b"threadId=thread&text=Use+the+existing+button&key=example").unwrap();
    let turn = design_turn_payload(&send).unwrap();
    assert_eq!(turn["threadId"], "thread");
    assert_eq!(turn["design"], true);
    assert_eq!(turn["text"], "Use the existing button");
}

#[test]
fn preview_accepts_only_the_chosen_loopback_origin() {
    let url = preview_url("http://localhost:5173/screen", 3773).unwrap();
    assert!(preview_url("http://localhost:5173/other", 3773).is_ok());
    assert!(preview_navigation(
        &url,
        &Url::parse("http://localhost:5173/other").unwrap()
    ));
    for blocked in [
        "http://localhost:3773/",
        "http://localhost/",
        "http://localhost:5174/",
        "http://user:pass@localhost:5173/",
        "http://localhost.example.org:5173/",
        "https://app.t3.codes/",
        "t3-projects://localhost/",
        "file:///C:/Users/test",
    ] {
        assert!(
            !preview_navigation(&url, &Url::parse(blocked).unwrap()),
            "{blocked}"
        );
    }
    for blocked in [
        "http://127.0.0.1:3773/",
        "http://localhost/",
        "https://app.t3.codes/",
    ] {
        assert!(preview_url(blocked, 3773).is_err(), "{blocked}");
    }
}

#[test]
fn design_view_scopes_controls_to_a_project_thread_and_current_session() {
    let project = json!({"id":"home","title":"Project"});
    let shell = json!({"threads":[
        {"id":"thread","projectId":"home","title":"Screen"},
        {"id":"foreign","projectId":"other","title":"Other project thread"}
    ]});
    let selection = json!({"designFile":"docs/<rules>.md","tokensFile":"tokens.css"});
    let mut html = String::new();
    render_design(
        &mut html,
        &project,
        &shell,
        "thread",
        "csrf",
        Ok(&selection),
    );
    assert!(html.contains("docs/&lt;rules&gt;.md"));
    assert!(html.contains("Send design request"));
    assert!(html.contains("Close preview"));
    assert!(!html.contains("Other project thread"));

    html.clear();
    render_design(
        &mut html,
        &project,
        &shell,
        "foreign",
        "csrf",
        Ok(&selection),
    );
    assert!(!html.contains("Send design request"));
    html.clear();
    render_design(
        &mut html,
        &project,
        &shell,
        "thread",
        "csrf",
        Err(DESIGN_UNAVAILABLE),
    );
    assert!(html.contains(DESIGN_UNAVAILABLE));
    assert!(!html.contains("designSelect"));

    let session = Session::new();
    let old = session.form_key("old-token");
    assert_eq!(old, session.form_key("old-token"));
    assert_ne!(old, session.form_key("new-token"));
    assert!(!old.contains("old-token"));
}

#[test]
fn forms_pin_project_revision_and_only_send_allowed_fields() {
    let fields = parse_form(b"operation=launch&projectId=project-a&revision=3&taskId=task-1&provider=codex&model=fixture-model&key=approved-1&csrf=value").unwrap();
    assert_eq!(
        coordination_payload(&fields).unwrap(),
        json!({
            "operation": "launch", "projectId": "project-a", "expectedRevision": 3,
            "taskId": "task-1", "providerInstanceId":"codex", "model":"fixture-model",
            "idempotencyKey":"approved-1"
        })
    );
    assert!(parse_form(b"projectId=project-a&projectId=project-b").is_err());
    assert!(
        coordination_payload(
            &parse_form(b"operation=deleteProject&projectId=project-a&revision=3").unwrap()
        )
        .is_err()
    );
}

#[test]
fn linked_launch_requires_consent_and_remote_results_use_linked_controls() {
    let mut fields = parse_form(b"operation=launchLinked&projectId=home&revision=3&taskId=task&provider=codex&model=fixture-model&key=once&environmentId=peer&targetProjectId=remote").unwrap();
    assert!(coordination_payload(&fields).is_err());
    fields.insert("forwardContext".into(), "yes".into());
    let payload = coordination_payload(&fields).unwrap();
    assert_eq!(payload["operation"], "launch");
    assert_eq!(
        payload["linkedHost"],
        json!({"environmentId":"peer","projectId":"remote","forwardContext":true})
    );
    fields.insert("operation".into(), "reconcileLinked".into());
    assert_eq!(
        coordination_payload(&fields).unwrap(),
        json!({
            "operation":"reconcileLinked","projectId":"home","taskId":"task"
        })
    );

    let mut html = String::new();
    render_project(
        &mut html,
        &json!({"id":"home","title":"Home"}),
        &json!({
            "revision":4,"linkedDispatchEnabled":true,
            "tasks":[{"id":"task","text":"Linked task","status":"completed","threadId":"remote-thread",
                "linkedWorker":{"environmentId":"peer","projectId":"remote","result":{"output":"<script>bad</script>"}}}]
        }),
        &Value::Null,
        &json!({"threads":[{"id":"remote-thread","projectId":"home"}]}),
        "csrf",
    );
    assert!(html.contains("Refresh linked worker"));
    assert!(html.contains("&lt;script&gt;bad&lt;/script&gt;"));
    assert!(!html.contains("Open worker thread"));
    assert!(!html.contains("Send a follow-up"));
}

#[test]
fn linked_transcript_keeps_navigation_in_projects_and_escapes_messages() {
    let body = json!({
        "title": "Fixture worker",
        "status": "completed",
        "messages": [{"role":"assistant","text":"<script>worker</script>","truncated":false}],
        "olderOffset": 3,
    });
    let page = render::linked_thread("project&a", "task#b", 0, Ok(&body));
    assert!(page.contains(
        "/?projectId=project%26a&amp;view=linkedThread&amp;taskId=task%23b&amp;offset=3"
    ));
    assert!(page.contains("&lt;script&gt;worker&lt;/script&gt;"));
    assert!(!page.contains("<script>"));
    assert!(page.contains("Back to Projects"));
}

#[test]
fn project_view_lists_reference_sources_and_worker_review() {
    let mut fields = parse_form(b"operation=addReference&projectId=home&revision=3").unwrap();
    fields.insert("source".into(), r#"["thread","attachment"]"#.into());
    assert_eq!(
        coordination_payload(&fields).unwrap(),
        json!({
            "operation":"addReference","projectId":"home","expectedRevision":3,
            "sourceThreadId":"thread","attachmentId":"attachment"
        })
    );
    let mut html = String::new();
    render_project(
        &mut html,
        &json!({"id":"home","title":"Home"}),
        &json!({
            "revision":3,
            "referenceSources":[{"sourceThreadId":"thread","attachmentId":"attachment","name":"<fixture>","threadTitle":"Worker"}],
            "references":[{"id":"ref","name":"Saved notes"}],
            "tasks":[{"id":"task","text":"Review","status":"running","threadId":"thread",
                "pendingReview":{"kind":"approval"}, "pullRequests":[{"url":"https://github.com/example/repo/pull/1"}]}],
        }),
        &Value::Null,
        &Value::Null,
        "csrf",
    );
    for label in [
        "&lt;fixture&gt;",
        "Saved notes",
        "Download",
        "Needs approval or input",
        "Open pull request",
    ] {
        assert!(html.contains(label), "{label}");
    }
}

#[test]
fn renders_provider_content_as_text_and_uses_native_forms() {
    let project = json!({"id":"project-a","title":"Project <A>"});
    let overview = json!({
        "revision":3,"instructions":"<img src=x>", "decisions":[{"id":"d","text":"A & B"}],
        "tasks":[{"id":"task-1","text":"Fix <one>","status":"pending"}],
    });
    let mut html = String::new();
    render_project(
        &mut html,
        &project,
        &overview,
        &Value::Null,
        &Value::Null,
        "private-form-key",
    );
    assert!(html.contains("Project &lt;A&gt;"));
    assert!(html.contains("Fix &lt;one&gt;"));
    assert!(html.contains("A &amp; B"));
    assert!(html.contains("Approve and launch"));
    assert!(html.contains("method=\"post\""));
    assert!(!html.contains("<img"));
    assert!(!html.contains("<script"));
}

#[test]
fn older_sidecar_is_reported_without_rendering_the_bearer() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let fixture = std::thread::spawn(move || {
        for (endpoint, status, body) in [
            (
                "GET /api/orchestration/shell",
                "200 OK",
                r#"{"projects":[{"id":"p","title":"Older"}]}"#,
            ),
            ("POST /api/projects/coordinate", "404 Not Found", ""),
            (
                "GET /api/orchestration/shell",
                "200 OK",
                r#"{"projects":[{"id":"p","title":"Older"}]}"#,
            ),
            ("POST /api/projects/design", "404 Not Found", ""),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut input = BufReader::new(&mut stream);
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            assert!(line.starts_with(endpoint));
            let mut authorized = false;
            let mut length = 0;
            loop {
                line.clear();
                input.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                authorized |= line.trim_end() == "Authorization: Bearer test-token";
                if let Some(raw) = line.strip_prefix("Content-Length: ") {
                    length = raw.trim().parse().unwrap();
                }
            }
            assert!(authorized);
            let mut request = vec![0; length];
            input.read_exact(&mut request).unwrap();
            if endpoint == "POST /api/projects/coordinate" {
                assert_eq!(
                    serde_json::from_slice::<Value>(&request).unwrap(),
                    json!({"operation":"overview","projectId":"p"})
                );
            } else if endpoint == "POST /api/projects/design" {
                assert_eq!(
                    serde_json::from_slice::<Value>(&request).unwrap(),
                    json!({"action":"status","projectId":"p"})
                );
            }
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let runtime = ServerRuntime {
        port,
        http_base_url: format!("http://127.0.0.1:{port}/"),
        ws_base_url: String::new(),
        bootstrap_token: String::new(),
        bearer_token: Some("test-token".into()),
        native_rust: true,
        executable: None,
        preview_relay: false,
        #[cfg(windows)]
        environment_id: None,
    };
    let html = render_page(&runtime, "p", "form-key", None);
    assert!(html.contains("sidecar does not support project coordination"));
    assert!(!html.contains("test-token"));
    let html = design_page(&runtime, "p", "", "form-key", None);
    assert!(html.contains(DESIGN_UNAVAILABLE));
    assert!(!html.contains("test-token"));
    assert!(!html.contains("designSelect"));
    fixture.join().unwrap();
}

#[test]
fn review_forms_pin_the_run_and_require_revision_feedback() {
    let fields = parse_form(
        b"operation=reviewTask&projectId=p&revision=7&taskId=task&runId=run&outcome=accept",
    )
    .unwrap();
    assert_eq!(
        coordination_payload(&fields).unwrap(),
        json!({"operation":"reviewTask","projectId":"p","expectedRevision":7,"taskId":"task","runId":"run","outcome":"accept"})
    );
    let mut fields = fields;
    fields.insert("outcome".into(), "requestChanges".into());
    assert!(coordination_payload(&fields).is_err());
    fields.insert("feedback".into(), "Try again".into());
    assert_eq!(
        coordination_payload(&fields).unwrap()["feedback"],
        "Try again"
    );
}

#[test]
fn local_revision_continues_the_worker_and_keeps_dependents_blocked() {
    let mut html = String::new();
    render_project(
        &mut html,
        &json!({"id":"p","title":"Project"}),
        &json!({
            "revision":4,
            "tasks":[
                {"id":"first","text":"First task","threadId":"thread","status":"completed",
                    "taskStatus":"pending","workerReview":{"runId":"old","feedback":"Revise this"}},
                {"id":"next","text":"Dependent task","status":"pending","blockedBy":["first"]}
            ]
        }),
        &Value::Null,
        &Value::Null,
        "csrf",
    );
    let revision = html
        .split("</form>")
        .find(|form| form.contains("Launch revision"))
        .unwrap();
    assert!(revision.contains(r#"name="operation" value="send""#));
    assert!(revision.contains(r#"name="taskId" value="first""#));
    assert!(html.contains("Waiting for prerequisite"));
    assert!(!html.contains("Approve and launch"));
}
