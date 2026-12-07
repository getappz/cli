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
        2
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
}
