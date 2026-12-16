use super::*;
use crate::provider_run::Provider;

#[test]
#[ignore = "requires a built SDK worker via T3CODE_CURSOR_SDK_WORKER; no auth or inference"]
fn real_sdk_worker_closes_without_a_session() {
    let mut worker = Connection::start(&mut worker_command().unwrap()).unwrap();
    worker.write(&json!({"id":1,"type":"close"})).unwrap();
    let frame = worker
        .receive(Instant::now() + Duration::from_secs(30), &|| true)
        .unwrap();
    assert_eq!(
        frame,
        json!({"type":"response","id":1,"ok":true,"result":null})
    );
    println!("SDK_FRAME={frame}");
}

#[test]
fn a_plan_turn_runs_the_agent_in_plan_mode_and_reports_its_plan() {
    signin::tests::fake_worker();
    let dir = tempfile::tempdir().unwrap();
    let turn = Turn {
        provider: Provider::Cursor,
        executable: PathBuf::new(),
        environment: Vec::new(),
        launch_args: Vec::new(),
        local_acp: None,
        cursor: Some(Launch { key: "test-key".into(), thread: "thread".into(), model: json!({"id":"default"}) }),
        cwd: dir.path().to_owned(),
        model: None,
        effort: None,
        service_tier: None,
        runtime_mode: "full-access".into(),
        plan: true,
        prompt: "Plan it".into(),
        resume: None,
        fork_session: false,
        resume_cursor: None,
        images: Vec::new(),
        preview_thread_id: None,
        delivery_scope: None,
        preview: None,
        skill_state_dir: None,
        user_mcp_servers: Vec::new(),
        antigravity: None,
        instance: None,
    };
    let mut items = Vec::new();
    let completed = crate::provider_run::run_exec(&turn, || true, |event| {
        if let Event::Item(item) = event {
            items.push(item.clone());
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(completed.cursor.as_deref(), Some("run-1"));
    let sent: Vec<Value> = std::fs::read_to_string(dir.path().join("requests.ndjson"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(sent[0]["options"]["mode"], "plan");
    assert_eq!(sent[1]["options"]["mode"], "plan");
    let plan = |status: &str| json!({"id":"call-1","type":"proposed_plan","status":status,"text":"# Plan"});
    assert_eq!(
        items,
        [json!({"id":"run-1","type":"run_boundary","session":"agent-1"}), plan("in_progress"), plan("completed")]
    );
}
