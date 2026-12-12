use rusqlite::Connection;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use tempfile::tempdir;
#[test]
fn live_project_calls_use_revocable_local_bearer() {
    use std::{
        net::TcpListener,
        process::{Child, Stdio},
        time::{Duration, Instant},
    };
    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let home = tempdir().unwrap();
    let base = home.path();
    let port = TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(["serve", "--base-dir"])
            .arg(base)
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--no-browser",
            ])
            .env("PATH", "")
            .env("HOME", base)
            .env("USERPROFILE", base)
            .env("T3CODE_HOME", base)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let end = Instant::now() + Duration::from_secs(25);
    while !base.join("userdata/server-runtime.json").exists() {
        assert!(Instant::now() < end && server.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(30))
    }
    let workspace = base.join("live");
    fs::create_dir(&workspace).unwrap();
    let path = workspace.to_str().unwrap();
    ok(run(base, &["add", path]));
    ok(run(base, &["rename", path, "Live"]));
    ok(run(base, &["remove", path]));
    let db = Connection::open(base.join("userdata/statev2.sqlite")).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM auth_sessions WHERE subject='cli' AND revoked_at IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        3
    );
    ok(run(base, &["add", path]));
    let id: String = db
        .query_row(
            "SELECT project_id FROM projection_projects WHERE deleted_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let request = serde_json::json!({
        "operation": "instructions", "projectId": id, "expectedRevision": 0, "text": "Live project"
    });
    for path in ["/api/projects/design", "/api/design/turn"] {
        let response = ureq::post(&format!("http://127.0.0.1:{port}{path}"))
            .set("Content-Type", "application/json")
            .send_string(&serde_json::json!({"projectId":id,"action":"status"}).to_string());
        assert!(matches!(response, Err(ureq::Error::Status(401, _))));
    }
    let url = format!("http://127.0.0.1:{port}/api/projects/coordinate");
    let response = ureq::post(&url)
        .set("Content-Type", "application/json")
        .send_string(&request.to_string());
    assert!(matches!(response, Err(ureq::Error::Status(401, _))));
    use std::io::Write;
    let coordinate = |request: serde_json::Value| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(["project", "coordinate", "--base-dir"])
            .arg(base)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(request.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let overview = coordinate(serde_json::json!({"operation": "overview", "projectId": id}));
    assert_eq!(overview["revision"], 0);
    assert_eq!(coordinate(request)["instructions"], "Live project");
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM auth_sessions WHERE subject='cli' AND revoked_at IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        6,
    );
    let cli = |args: &[&str]| {
        let raw = ok(Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(args)
            .current_dir(&workspace)
            .env("T3CODE_HOME", base)
            .output()
            .unwrap());
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()
    };
    fs::write(
        workspace.join("export.json"),
        include_str!(
            "../../vendor/designflare/tests/fixtures/legacy/extraction-synthetic.sample.json"
        ),
    )
    .unwrap();
    let operate = cli(&[
        "auth",
        "session",
        "issue",
        "--scope",
        "orchestration:operate",
        "--json",
    ]);
    let limited = ureq::post(&format!("http://127.0.0.1:{port}/api/projects/design"))
        .set(
            "Authorization",
            &format!("Bearer {}", operate["token"].as_str().unwrap()),
        )
        .set("Content-Type", "application/json")
        .send_string(
            &serde_json::json!({"action":"import","projectId":id,"sourceFile":"export.json"})
                .to_string(),
        );
    assert!(matches!(limited, Err(ureq::Error::Status(403, _))));
    assert!(!workspace.join("DESIGN.md").exists());
    let imported = cli(&["design", "import", "export.json"]);
    assert_eq!(
        cli(&["design", "status"])["selection"],
        serde_json::Value::Null
    );
    assert_eq!(
        cli(&[
            "design",
            "select",
            "DESIGN.md",
            "--tokens",
            "design.tokens.json"
        ])["selection"],
        imported
    );
    assert_eq!(cli(&["design", "status"])["selection"], imported);
    assert_eq!(
        cli(&["design", "clear"])["selection"],
        serde_json::Value::Null
    );
}
#[test]
fn force_records_thread_cancellations_and_cleanup_before_parent() {
    let home = tempdir().unwrap();
    let base = home.path();
    let root = base.join("force");
    fs::create_dir(&root).unwrap();
    ok(run(base, &["add", root.to_str().unwrap()]));
    let db = Connection::open(base.join("userdata/statev2.sqlite")).unwrap();
    let id: String = db
        .query_row("SELECT project_id FROM projection_projects", [], |r| {
            r.get(0)
        })
        .unwrap();
    db.execute("INSERT INTO orchestration_v2_projection_threads(thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,payload_json,provider_instance_id) VALUES('th',?1,'Example','codex','full-access','default','2026-01-01','2026-01-01',json_object('id','th','projectId',?1,'providerInstanceId','codex'),'codex')",[&id]).unwrap();
    db.execute("INSERT INTO orchestration_v2_projection_runs(run_id,thread_id,ordinal,provider,status,requested_at,payload_json,provider_instance_id) VALUES ('run','th',0,'codex','running','2026-01-01','{\"id\":\"run\",\"status\":\"running\",\"providerInstanceId\":\"codex\"}','codex')",[]).unwrap();
    // An automation bound to the thread, with a webhook delivery, goes with it; one that is not stays.
    for (task, thread) in [("bound", Some("th")), ("unbound", None)] {
        db.execute("INSERT INTO scheduled_tasks(task_id,title,prompt,enabled,schedule_json,project_id,thread_id,workspace_strategy_json,model_selection_json,runtime_mode,interaction_mode,created_by,creation_source,created_at,updated_at,last_run_status,run_count,thread_mode) VALUES(?1,'T','P',1,'{\"type\":\"webhook\",\"signature\":null}',?2,?3,'{\"type\":\"root\"}','{\"instanceId\":\"codex\",\"model\":\"m\"}','full-access','default','user','web','2026-01-01','2026-01-01','never',0,'continue')",rusqlite::params![task,id,thread]).unwrap();
        db.execute("INSERT INTO scheduled_task_webhook_deliveries(delivery_id,task_id,received_at,method,query,headers_json,body,body_bytes,body_truncated,outcome,signature_verified,missing_fields_json) VALUES(?1,?1,'2026-01-01','POST','','{}','',0,0,'accepted',0,'[]')",[task]).unwrap();
    }
    assert!(!run(base, &["remove", &id]).status.success());
    ok(run(base, &["remove", &id, "--force"]));
    let left: String = db.query_row("SELECT group_concat(task_id) FROM (SELECT task_id FROM scheduled_tasks UNION ALL SELECT 'delivery:'||delivery_id FROM scheduled_task_webhook_deliveries ORDER BY 1)",[],|r|r.get(0)).unwrap();
    assert_eq!(left, "delivery:unbound,unbound");
    let status: String = db
        .query_row(
            "SELECT status FROM orchestration_v2_projection_runs",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "cancelled");
    let events:String=db.query_row("SELECT group_concat(event_type,',') FROM (SELECT event_type FROM orchestration_events ORDER BY sequence)",[],|r|r.get(0)).unwrap();
    assert_eq!(
        events,
        "project.created,thread.deleted,run.updated,project.deleted"
    );
    assert_eq!(db.query_row("SELECT COUNT(*) FROM orchestration_v2_effect_outbox WHERE status='pending' AND thread_id='th'",[],|r|r.get::<_,i64>(0)).unwrap(),4);
    assert_eq!(db.query_row("SELECT result_sequence FROM orchestration_command_receipts WHERE command_type='thread.delete'",[],|r|r.get::<_,i64>(0)).unwrap(),3)
}
fn run(base: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .arg("project")
        .args(args)
        .env("T3CODE_HOME", base)
        .env("HOME", base)
        .env("USERPROFILE", base)
        .env("PATH", "")
        .env_remove("T3CODE_LOG_LEVEL")
        .output()
        .unwrap()
}
fn ok(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}
#[test]
fn blank_project_arguments_use_the_node_error_stream() {
    let home = tempdir().unwrap();
    let workspace = home.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let path = workspace.to_str().unwrap();
    let cold_home = tempdir().unwrap();
    let cold = run(cold_home.path(), &["rename", " ", "New"]);
    assert_eq!(cold.status.code(), Some(1));
    assert!(cold.stderr.is_empty(), "{cold:?}");
    let stdout = String::from_utf8(cold.stdout).unwrap();
    assert!(stdout.contains("INFO (#31): Running database migrations"));
    assert!(stdout.contains("... 27 more items\n  ]\n}\n"));
    assert!(stdout.contains("ERROR (#2): ProjectIdentifierEmptyError"));

    let added = ok(run(home.path(), &["add", path]));
    assert!(added.contains("INFO (#31): Migrations ran successfully"));

    for (args, diagnostic, frame) in [
        (
            &["add", " \u{feff}", "--track", " "][..],
            "ProjectPathEmptyError: Project path cannot be empty.",
            "at Object.handle",
        ),
        (
            &["add", path, "--track", " ", "--title", " "],
            "ProjectTrackedFolderEmptyError: --track folder path cannot be empty.",
            "at Object.handle",
        ),
        (
            &["rename", " ", "New"],
            "ProjectIdentifierEmptyError: Project identifier cannot be empty.",
            "at projectRenameMutation",
        ),
        (
            &["remove", " "],
            "ProjectIdentifierEmptyError: Project identifier cannot be empty.",
            "at projectRemoveMutation",
        ),
        (
            &["rename", path, " "],
            "ProjectTitleEmptyError: Project title cannot be empty.",
            "at resolveProjectTitle",
        ),
    ] {
        let output = run(home.path(), args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(!stdout.contains("INFO (#31)"), "{stdout}");
        assert!(
            stdout.contains(&format!("] ERROR (#2): {diagnostic}\n")),
            "{stdout}"
        );
        assert!(stdout.contains(frame), "{stdout}");
    }
    assert!(ok(run(home.path(), &["rename", path, "workspace"])).contains("already named"));
}

#[test]
fn project_upgrade_logs_the_reference_migrations() {
    let home = tempdir().unwrap();
    let userdata = home.path().join("userdata");
    fs::create_dir(&userdata).unwrap();
    let database = userdata.join("statev2.sqlite");
    let migrated = Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .arg("__migrate-database")
        .arg(&database)
        .args(["125", "setup"])
        .output()
        .unwrap();
    assert!(migrated.status.success(), "{migrated:?}");

    let workspace = home.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let output = ok(run(home.path(), &["add", workspace.to_str().unwrap()]));
    assert!(output.contains("Upgrading database (1 of 2) { migration: '126_ScheduledTaskPendingOutcome', progress: '1 of 2' }"));
    assert!(output.contains("Upgrading database (2 of 2) { migration: '127_ScheduledRunPromptIndex', progress: '2 of 2' }"));
    assert!(output.contains(concat!(
        "Migrations ran successfully {\n",
        "  migrations: [ '126_ScheduledTaskPendingOutcome', '127_ScheduledRunPromptIndex' ]\n",
        "}\nAdded project ",
    )));
}

#[test]
fn add_rename_restore_and_remove_use_original_events_and_receipts() {
    let home = tempdir().unwrap();
    let base = home.path();
    let workspace = base.join("workspace");
    let extra = base.join("external");
    fs::create_dir_all(workspace.join("packages/inside/.git")).unwrap();
    fs::create_dir(&extra).unwrap();
    let path = workspace.to_str().unwrap();
    let track = extra.to_str().unwrap();
    let output = ok(run(
        base,
        &["add", path, "--track", track, "--title", "  Sample "],
    ));
    assert!(
        output.contains("It also covers 2 other folders."),
        "{output}"
    );
    let db = Connection::open(base.join("userdata/statev2.sqlite")).unwrap();
    let (id, raw): (String, String) = db
        .query_row(
            "SELECT project_id,tracked_folders_json FROM projection_projects",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let folders: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(folders[0]["discovered"], true);
    assert_eq!(folders[1]["path"], track);
    assert!(!run(base, &["add", path]).status.success());
    assert!(ok(run(base, &["rename", &id, "New title"])).contains("to New title."));
    assert!(ok(run(base, &["rename", path, "New title"])).contains("already named"));
    db.execute("UPDATE projection_projects SET archived_at=updated_at", [])
        .unwrap();
    assert!(ok(run(base, &["add", path])).contains("Unarchived project"));
    assert!(ok(run(base, &["remove", &id])).contains("Removed project"));
    assert!(!run(base, &["rename", &id, "gone"]).status.success());
    let events:Vec<(String,i64,String)>=db.prepare("SELECT e.event_type, e.stream_version,r.command_type FROM orchestration_events e JOIN orchestration_command_receipts r ON r.result_sequence=e.sequence AND r.command_id=e.command_id WHERE application_event_version=2 ORDER BY sequence").unwrap().query_map([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap().collect::<Result<_,_>>().unwrap();
    assert_eq!(
        events,
        vec![
            ("project.created".into(), 0, "project.create".into()),
            (
                "project.meta-updated".into(),
                1,
                "project.meta.update".into()
            ),
            (
                "project.meta-updated".into(),
                2,
                "project.meta.update".into()
            ),
            ("project.deleted".into(), 3, "project.delete".into())
        ]
    );
}
#[test]
fn no_changes_commit_after_rejected_tracking_or_failed_event() {
    let home = tempdir().unwrap();
    let workspace = home.path().join("repo");
    fs::create_dir(&workspace).unwrap();
    let path = workspace.to_str().unwrap();
    assert!(
        !run(home.path(), &["add", path, "--track", path])
            .status
            .success()
    );
    let db = Connection::open(home.path().join("userdata/statev2.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER reject_event BEFORE INSERT ON orchestration_events BEGIN SELECT RAISE(ABORT,'forced test error'); END;").unwrap();
    assert!(!run(home.path(), &["add", path]).status.success());
    for table in [
        "projection_projects",
        "orchestration_events",
        "orchestration_command_receipts",
    ] {
        assert_eq!(
            db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        )
    }
}
#[test]
fn a_blank_project_is_refused_instead_of_meaning_the_current_folder() {
    let home = tempdir().unwrap();
    for args in [
        &["list", "--project", "  "][..],
        &["list", "--project="],
        &["start", " ", "hello"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .arg("thread")
            .args(args)
            .arg("--base-dir")
            .arg(home.path())
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).trim_end(),
            "The project cannot be empty.",
            "{args:?}"
        );
    }
}
#[test]
fn a_registered_server_without_its_database_does_not_get_a_new_one() {
    let home = tempdir().unwrap();
    let state = home.path().join("userdata");
    let workspace = home.path().join("workspace");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir(&workspace).unwrap();
    fs::write(state.join("server-runtime.json"), "{}").unwrap();
    let output = run(home.path(), &["add", workspace.to_str().unwrap()]);
    assert!(!output.status.success(), "{output:?}");
    let database = state.join("statev2.sqlite");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim_end(),
        format!(
            "Appz Studio's database is not at {}. The server may be restarting.",
            database.display()
        )
    );
    assert!(!database.exists());
}
