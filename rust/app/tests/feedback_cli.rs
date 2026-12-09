use std::{fs, process::Command};

#[test]
fn reads_local_reports_only_when_feedback_is_enabled() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("userdata");
    fs::create_dir(&dir).unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(["feedback", "list", "--json"])
            .env("PATH", "")
            .env("T3CODE_HOME", home.path())
            .env(
                "T3CODE_DEV_MANAGED_POLICY_PATH",
                home.path().join("no-policy"),
            )
            .output()
            .unwrap()
    };
    let off = run();
    assert!(!off.status.success());
    assert!(String::from_utf8_lossy(&off.stderr).starts_with("Agent feedback is off."));
    let path = dir.join("statev2.sqlite");
    assert!(!path.exists());
    fs::write(
        dir.join("settings.json"),
        r#"{"agentFeedback":{"mode":"on-request"}}"#,
    )
    .unwrap();
    let empty = run();
    assert!(empty.status.success(), "{:?}", empty.stderr);
    assert_eq!(empty.stdout, b"[]\n");
    assert!(!path.exists());
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE agent_feedback (id,thread_id,created_at,kind,subject,expected,actual,workaround,user_requested,trace,source,sent);
    INSERT INTO agent_feedback VALUES ('one',NULL,'2026-01-02','bug','general','ok','failed','',1,NULL,'cli',0);
    INSERT INTO agent_feedback SELECT 'two',thread_id,created_at,kind,subject,expected,actual,workaround,0,trace,source,1 FROM agent_feedback;").unwrap();
    let rows = run();
    assert!(rows.status.success(), "{:?}", rows.stderr);
    let reports: serde_json::Value = serde_json::from_slice(&rows.stdout).unwrap();
    assert_eq!(reports[0]["id"], "two");
    assert_eq!(reports[0]["sent"], true);
    assert_eq!(reports[1]["userRequested"], true);
    assert!(reports[1]["trace"].is_null());
}
