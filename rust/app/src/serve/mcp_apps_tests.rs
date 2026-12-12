use super::*;

const APP: &str = r#"{"t3McpApp":{"attachmentId":"att","server":"demo","tool":"chart","resourceUri":"ui://demo/chart"},"result":{"content":[]}}"#;

fn store(items: &[(&str, &str, &str, &str)], threads: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let db = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE orchestration_v2_projection_turn_items(turn_item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, payload_json TEXT NOT NULL);
         CREATE TABLE orchestration_v2_projection_threads(thread_id TEXT PRIMARY KEY, payload_json TEXT NOT NULL);
         CREATE TABLE mcp_app_model_context(thread_id TEXT NOT NULL, item_id TEXT NOT NULL, server TEXT NOT NULL, tool TEXT NOT NULL, text TEXT NOT NULL, updated_at TEXT NOT NULL, PRIMARY KEY(thread_id,item_id));",
    )
    .unwrap();
    for (item, thread, tool, output) in items {
        let payload = json!({"type":"dynamic_tool","providerThreadId":"pt","toolName":tool,"output":serde_json::from_str::<Value>(output).unwrap()});
        db.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES(?1,?2,?3)",
            params![item, thread, payload.to_string()],
        )
        .unwrap();
    }
    for (thread, lineage) in threads {
        db.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES(?1,?2)",
            params![
                thread,
                json!({"lineage": serde_json::from_str::<Value>(lineage).unwrap()}).to_string()
            ],
        )
        .unwrap();
    }
    dir
}

fn contexts(dir: &Path) -> Vec<(String, String, String)> {
    let db = Connection::open(dir.join("statev2.sqlite")).unwrap();
    let mut rows = db
        .prepare("SELECT thread_id,item_id,text FROM mcp_app_model_context ORDER BY thread_id")
        .unwrap();
    rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn update(dir: &Path, payload: Value) -> Result<Value, Value> {
    handle(dir, "mcpApps.updateModelContext", &payload)
}

#[test]
fn model_context_is_stored_for_the_forked_conversation_and_replaced_or_cleared() {
    let dir = store(
        &[("item", "root", "demo.chart", APP)],
        &[
            (
                "root",
                r#"{"relationshipToParent":null,"parentThreadId":null}"#,
            ),
            (
                "fork",
                r#"{"relationshipToParent":"fork","parentThreadId":"root"}"#,
            ),
        ],
    );
    let set = |content: Value| {
        update(
            dir.path(),
            json!({"threadId":"root","itemId":"item","conversationThreadId":"fork","content":content,"structuredContent":{"b":1,"a":[2]}}),
        )
    };
    assert_eq!(set(json!([{"type":"text","text":"hi"}])), Ok(Value::Null));
    assert_eq!(
        contexts(dir.path()),
        [(
            "fork".into(),
            "item".into(),
            "hi\n{\"b\":1,\"a\":[2]}".into()
        )]
    );
    set(json!([{"type":"text","text":"again"}])).unwrap();
    assert_eq!(contexts(dir.path()).len(), 1);
    assert_eq!(contexts(dir.path())[0].2, "again\n{\"b\":1,\"a\":[2]}");
    update(
        dir.path(),
        json!({"threadId":"root","itemId":"item","conversationThreadId":"fork"}),
    )
    .unwrap();
    assert!(contexts(dir.path()).is_empty());
}

#[test]
fn model_context_rejects_what_node_rejects() {
    let dir = store(
        &[
            ("item", "root", "demo.chart", APP),
            ("plain", "root", "demo.chart", r#"{"result":{}}"#),
            ("renamed", "root", "other.chart", APP),
        ],
        &[
            (
                "root",
                r#"{"relationshipToParent":null,"parentThreadId":null}"#,
            ),
            (
                "side",
                r#"{"relationshipToParent":"subagent","parentThreadId":"root"}"#,
            ),
        ],
    );
    let reason = |payload: Value| update(dir.path(), payload).unwrap_err()["reason"].clone();
    let base = |item: &str, conversation: &str| json!({"threadId":"root","itemId":item,"conversationThreadId":conversation});
    assert_eq!(reason(base("missing", "root")), "not-an-app");
    assert_eq!(reason(base("plain", "root")), "not-an-app");
    assert_eq!(reason(base("renamed", "root")), "not-an-app");
    assert_eq!(reason(base("item", "side")), "not-an-app");
    let mut image = base("item", "root");
    image["content"] = json!([{"type":"image"}]);
    assert_eq!(reason(image), "unsupported-content");
    let mut large = base("item", "root");
    large["content"] = json!([{"type":"text","text":"x".repeat(MODEL_CONTEXT_MAX_BYTES + 1)}]);
    assert_eq!(reason(large), "request-failed");
    assert!(contexts(dir.path()).is_empty());
}

#[test]
fn the_other_requests_resolve_the_app_then_report_a_stopped_session() {
    let dir = store(
        &[
            ("item", "root", "mcp__demo__chart", APP),
            ("plain", "root", "demo.chart", r#"{}"#),
        ],
        &[],
    );
    for tag in [
        "mcpApps.toolInfo",
        "mcpApps.callTool",
        "mcpApps.readResource",
    ] {
        let call = |item: &str| {
            handle(
                dir.path(),
                tag,
                &json!({"threadId":"root","itemId":item,"name":"x","uri":"ui://x"}),
            )
            .unwrap_err()
        };
        assert_eq!(
            call("item"),
            json!({"_tag":"McpAppRequestError","threadId":"root","reason":"session-stopped"}),
            "{tag}"
        );
        assert_eq!(call("plain")["reason"], "not-an-app", "{tag}");
    }
}

#[test]
fn claude_names_match_the_shared_helper() {
    assert_eq!(claude_tool_name("demo", "chart.v2"), "mcp__demo__chart_v2");
    assert_eq!(
        claude_tool_name("claude.ai My  App", "t"),
        "mcp__claude_ai_My_App__t"
    );
}
