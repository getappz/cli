use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

fn run(home: &Path, args: &[&str], input: Option<Value>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_t3"));
    cmd.args(args)
        .env("T3CODE_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    if let Some(value) = input {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(value.to_string().as_bytes())
            .unwrap();
    }
    child.wait_with_output().unwrap()
}

fn request(home: &Path, project: &str, mut operation: Value) -> Output {
    operation["projectId"] = json!(project);
    run(home, &["project", "coordinate"], Some(operation))
}

fn success(output: Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

struct OwnedServer(std::process::Child);

impl OwnedServer {
    fn start(root: &Path) -> Self {
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut server = Self(
            Command::new(env!("CARGO_BIN_EXE_t3"))
                .env("T3CODE_HOME", root)
                .env("T3CODE_TAURI_OWNER_PIPE", "1")
                .args([
                    "serve",
                    "--host",
                    "127.0.0.1",
                    "--port",
                    &port.to_string(),
                    "--no-browser",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let path = root.join("userdata/server-runtime.json");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        loop {
            if fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|runtime| runtime["pid"] == server.0.id())
            {
                return server;
            }
            assert!(std::time::Instant::now() < deadline && server.0.try_wait().unwrap().is_none());
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }

    fn close_owner(mut self) {
        drop(self.0.stdin.take());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success());
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "sidecar survived closure of its desktop owner pipe"
            );
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }
}

impl Drop for OwnedServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn add_project(root: &Path, name: &str) -> String {
    let workspace = root.join(name);
    fs::create_dir(&workspace).unwrap();
    let output = run(root, &["project", "add", workspace.to_str().unwrap()], None);
    assert!(output.status.success(), "{output:?}");
    Connection::open(root.join("userdata/statev2.sqlite"))
        .unwrap()
        .query_row(
            "SELECT project_id FROM projection_projects WHERE title=?1",
            [name],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn desktop_owner_eof_releases_the_server_for_a_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let first = OwnedServer::start(temp.path());
    first.close_owner();
    OwnedServer::start(temp.path()).close_owner();
}

#[test]
fn scheduled_occurrence_recovers_once_and_waits_for_approval() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let project = add_project(root, "Scheduled");
    let other = add_project(root, "Other");
    let workspace = root.join("Scheduled");
    fs::write(workspace.join("workspace"), "Scheduled").unwrap();
    for args in [
        &["init", "-qb", "main"][..],
        &["add", "workspace"],
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        let output = Command::new("git")
            .current_dir(&workspace)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let provider = root.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    assert!(
        Command::new("rustc")
            .args(["--edition", "2024"])
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scheduled_worker.rs"))
            .arg("-o")
            .arg(&provider)
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        root.join("userdata/settings.json"),
        json!({"providerInstances":{"codex":{"config":{"binaryPath":provider}}}}).to_string(),
    )
    .unwrap();
    let due = success(request(
        root,
        &project,
        json!({"operation":"scheduleTask",
        "expectedRevision":0,"dueAt":"2026-01-01T09:00:00+01:00","text":"Inspect the scheduled report"}),
    ));
    assert_eq!(
        due["scheduledTasks"][0]["dueAt"],
        "2026-01-01T08:00:00.000Z"
    );
    let canceled = success(request(
        root,
        &project,
        json!({"operation":"scheduleTask",
        "expectedRevision":1,"dueAt":"2026-01-01T08:30:00Z","text":"Cancel before the server starts"}),
    ));
    let id = &canceled["scheduledTasks"][1]["id"];
    assert!(
        !request(
            root,
            &other,
            json!({"operation":"cancelSchedule","expectedRevision":0,"scheduleId":id})
        )
        .status
        .success()
    );
    success(request(
        root,
        &project,
        json!({"operation":"cancelSchedule","expectedRevision":2,"scheduleId":id}),
    ));
    let server = OwnedServer::start(root);
    let overview = || success(request(root, &project, json!({"operation":"overview"})));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let task = loop {
        let state = overview();
        if let Some(task) = state["tasks"].as_array().and_then(|tasks| tasks.first()) {
            assert_eq!(state["tasks"].as_array().unwrap().len(), 1);
            assert_eq!(task["status"], "pending");
            assert_eq!(task["text"], "Inspect the scheduled report");
            assert_eq!(task["id"], due["scheduledTasks"][0]["id"]);
            assert_eq!(task["scheduledFor"], "2026-01-01T08:00:00.000Z");
            break task.clone();
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    server.close_owner();
    let replacement = OwnedServer::start(root);
    assert_eq!(overview()["tasks"], json!([task]));
    assert_eq!(
        success(request(root, &other, json!({"operation":"overview"})))["tasks"],
        json!([])
    );
    let db = Connection::open(root.join("userdata/statev2.sqlite")).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM native_provider_jobs", [], |row| row
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        0
    );
    let approval = json!({"operation":"launch","expectedRevision":4,
        "idempotencyKey":"scheduled-approval","taskId":task["id"],"providerInstanceId":"codex","model":"fixture-model"});
    let launched = success(request(root, &project, approval.clone()));
    assert_eq!(success(request(root, &project, approval)), launched);
    let run = launched["runId"].as_str().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let (state, error): (String, Option<String>) = db
            .query_row(
                "SELECT state,error FROM native_provider_jobs WHERE run_id=?1",
                [run],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        if state == "completed" {
            break;
        }
        assert!(
            state != "failed" && std::time::Instant::now() < deadline,
            "{state}: {error:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
    replacement.close_owner();
}

#[test]
fn persists_project_context_and_rejects_stale_or_cross_project_links() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    for name in ["Project A", "Project B"] {
        let workspace = root.join(name);
        fs::create_dir(&workspace).unwrap();
        let output = run(root, &["project", "add", workspace.to_str().unwrap()], None);
        assert!(output.status.success(), "{output:?}");
    }
    let db = Connection::open(root.join("userdata/statev2.sqlite")).unwrap();
    let project = |name: &str| -> String {
        db.query_row(
            "SELECT project_id FROM projection_projects WHERE title=?1",
            [name],
            |row| row.get(0),
        )
        .unwrap()
    };
    let (a, b) = (project("Project A"), project("Project B"));
    let old_store = Connection::open(root.join("userdata/project-coordination.sqlite")).unwrap();
    old_store
        .execute_batch(include_str!("../src/project_coordination/schema.sql"))
        .unwrap();
    old_store
        .execute(
            "INSERT INTO project_coordination(project_id,state_json) VALUES (?1,?2)",
            rusqlite::params![
                a,
                json!({
                    "revision":0,"instructions":"Prior project instructions","decisions":[],
                    "tasks":[],"coordinator":null,"updatedAt":null,
                })
                .to_string()
            ],
        )
        .unwrap();
    for (id, project) in [("thread-a", &a), ("thread-b", &b)] {
        db.execute("INSERT INTO orchestration_v2_projection_threads(thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,payload_json,provider_instance_id) VALUES(?1,?2,'Example','codex','full-access','default','2026-01-01','2026-01-01','{}','codex')",[id,project]).unwrap();
    }
    let read = || json!({"operation":"overview"});
    assert_eq!(
        success(request(root, &a, read()))["instructions"],
        "Prior project instructions"
    );
    let change = success(request(
        root,
        &a,
        json!({"operation":"instructions","expectedRevision":0,"text":"Use fixture providers"}),
    ));
    assert_eq!(change["revision"], 1);
    assert_eq!(
        old_store
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap(),
        4
    );
    let decision = success(request(
        root,
        &a,
        json!({"operation":"remember","expectedRevision":1,"text":"Inspect the worker receipt","sourceThreadId":"thread-a"}),
    ));
    let id = decision["decisions"][0]["id"].as_str().unwrap();
    assert!(!request(root,&a,json!({"operation":"remember","expectedRevision":2,"text":"Other project","sourceThreadId":"thread-b"})).status.success());
    assert!(
        !request(
            root,
            &a,
            json!({"operation":"instructions","expectedRevision":1,"text":"Stale"})
        )
        .status
        .success()
    );
    assert!(
        !request(
            root,
            &b,
            json!({"operation":"forget","expectedRevision":0,"decisionId":id})
        )
        .status
        .success()
    );
    let task = success(request(
        root,
        &a,
        json!({"operation":"createTask","expectedRevision":2,"text":"Inspect worktree"}),
    ));
    let task_id = task["tasks"][0]["id"].as_str().unwrap();
    assert!(!request(root,&b,json!({"operation":"updateTask","expectedRevision":0,"taskId":task_id,"status":"completed"})).status.success());
    assert!(!request(root,&a,json!({"operation":"updateTask","expectedRevision":3,"taskId":task_id,"status":"completed","threadId":"thread-b"})).status.success());
    success(request(
        root,
        &a,
        json!({"operation":"updateTask","expectedRevision":3,"taskId":task_id,"status":"completed","threadId":"thread-a"}),
    ));
    success(request(
        root,
        &a,
        json!({"operation":"selectCoordinator","expectedRevision":4,"threadId":"thread-a","providerInstanceId":"codex"}),
    ));
    let reopened = success(request(root, &a, read()));
    assert_eq!(reopened["instructions"], "Use fixture providers");
    assert_eq!(reopened["tasks"][0]["status"], "completed");
    assert_eq!(reopened["tasks"][0]["threadId"], "thread-a");
    assert_eq!(reopened["decisions"][0]["sourceThreadId"], "thread-a");
    assert_eq!(reopened["coordinator"]["providerInstanceId"], "codex");
    assert_eq!(success(request(root, &b, read()))["decisions"], json!([]));
    success(request(
        root,
        &a,
        json!({"operation":"editDecision","expectedRevision":5,"decisionId":id,"text":"Inspect the worker receipt before review"}),
    ));
    assert!(
        !request(
            root,
            &a,
            json!({"operation":"editDecision","expectedRevision":5,"decisionId":id,"text":"Stale"})
        )
        .status
        .success()
    );
    assert_eq!(
        success(request(root, &a, read()))["decisions"][0]["text"],
        "Inspect the worker receipt before review"
    );
    success(request(
        root,
        &a,
        json!({"operation":"forget","expectedRevision":6,"decisionId":id}),
    ));
    assert_eq!(success(request(root, &a, read()))["decisions"], json!([]));
    assert_eq!(project("Project A"), a);
    assert_eq!(
        db.query_row(
            "SELECT project_id FROM orchestration_v2_projection_threads WHERE thread_id='thread-a'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        a
    );

    let attachment = "thread-a-99b83888-991b-40fc-8e14-0ee0e5151fda-txt";
    let files = root.join("userdata/attachments");
    fs::create_dir(&files).unwrap();
    fs::write(
        files.join(format!("{attachment}.txt")),
        b"fixture reference",
    )
    .unwrap();
    db.execute(
        "INSERT INTO orchestration_v2_projection_messages
         (message_id,thread_id,role,streaming,created_at,updated_at,payload_json)
         VALUES ('reference-message','thread-a','user',0,'2026','2026',?1)",
        [
            json!({"attachments":[{"id":attachment,"name":"Notes.txt","type":"file",
           "mimeType":"text/plain","sizeBytes":17}]})
            .to_string(),
        ],
    )
    .unwrap();
    let add = |revision| {
        json!({"operation":"addReference","expectedRevision":revision,
        "sourceThreadId":"thread-a","attachmentId":attachment})
    };
    db.execute(
        "INSERT INTO orchestration_v2_projection_runtime_requests
        (runtime_request_id,thread_id,node_id,kind,status,created_at,payload_json)
        VALUES ('review-request','thread-a','review-node','approval','pending','2026-01-01','{}')",
        [],
    )
    .unwrap();
    db.execute("UPDATE orchestration_v2_projection_threads SET payload_json=?1 WHERE thread_id='thread-a'",
        [json!({"pullRequests":[{"url":"https://github.com/example/repo/pull/1"},{"url":"javascript:bad"}]}).to_string()]).unwrap();
    let overview = success(request(root, &a, read()));
    assert_eq!(overview["referenceSources"][0]["attachmentId"], attachment);
    assert_eq!(overview["tasks"][0]["pendingReview"]["kind"], "approval");
    assert_eq!(
        overview["tasks"][0]["pullRequests"],
        json!([{"url":"https://github.com/example/repo/pull/1"}])
    );
    db.execute("UPDATE orchestration_v2_projection_runtime_requests SET status='resolved' WHERE runtime_request_id='review-request'", []).unwrap();
    assert!(success(request(root, &a, read()))["tasks"][0]["pendingReview"].is_null());
    assert!(!request(root, &b, add(0)).status.success());
    let saved = success(request(root, &a, add(7)));
    let reference = saved["references"][0]["id"].as_str().unwrap();
    assert!(
        success(request(root, &b, read()))["references"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let listed = success(request(root, &a, read()));
    assert_eq!(listed["references"][0]["name"], "Notes.txt");
    assert_eq!(listed["referenceSources"], json!([]));
    let path = listed["references"][0]["downloadPath"].as_str().unwrap();
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    struct Server(std::process::Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_t3"))
            .env("T3CODE_HOME", root)
            .args([
                "serve",
                "--no-browser",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let end = std::time::Instant::now() + std::time::Duration::from_secs(25);
    while !root.join("userdata/server-runtime.json").is_file() {
        assert!(std::time::Instant::now() < end && server.0.try_wait().unwrap().is_none());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let auth = success(run(
        root,
        &[
            "auth",
            "session",
            "issue",
            "--json",
            "--scope",
            "orchestration:read",
        ],
        None,
    ));
    let head = format!("Bearer {}", auth["token"].as_str().unwrap());
    let url = |path: &str| format!("http://127.0.0.1:{port}{path}");
    let download = |path: &str| ureq::get(&url(path)).set("Authorization", &head).call();
    assert!(matches!(
        ureq::get(&url(path)).call(),
        Err(ureq::Error::Status(404, _))
    ));
    assert_eq!(
        download(path).unwrap().into_string().unwrap(),
        "fixture reference"
    );
    assert!(matches!(
        download(&format!("/api/projects/references/{b}/{reference}")),
        Err(ureq::Error::Status(404, _))
    ));
    let ticket: Value = ureq::post(&url("/api/projects/coordinate"))
        .set("Authorization", &head)
        .set("Content-Type", "application/json")
        .send_string(
            &json!({"operation":"referenceLink","projectId":a,"referenceId":reference}).to_string(),
        )
        .unwrap()
        .into_string()
        .map(|body| serde_json::from_str(&body).unwrap())
        .unwrap();
    let ticket = ticket["relativeUrl"].as_str().unwrap();
    assert_eq!(
        ureq::get(&url(ticket))
            .call()
            .unwrap()
            .into_string()
            .unwrap(),
        "fixture reference"
    );
    db.execute(
        "UPDATE orchestration_v2_projection_threads SET project_id=?1 WHERE thread_id='thread-a'",
        [&b],
    )
    .unwrap();
    assert!(matches!(
        ureq::get(&url(ticket)).call(),
        Err(ureq::Error::Status(404, _))
    ));
    db.execute(
        "UPDATE orchestration_v2_projection_threads SET project_id=?1 WHERE thread_id='thread-a'",
        [&a],
    )
    .unwrap();
    success(request(
        root,
        &a,
        json!({"operation":"removeReference","expectedRevision":8,"referenceId":reference}),
    ));
    assert!(matches!(
        ureq::get(&url(ticket)).call(),
        Err(ureq::Error::Status(404, _))
    ));
    assert!(matches!(download(path), Err(ureq::Error::Status(404, _))));
}
