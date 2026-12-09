use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::{
    process::Command,
    sync::{Arc, Mutex},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_call_negotiates_a_session_handles_ping_and_releases_it() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    async fn handle(
        State(seen): State<Arc<Mutex<Vec<String>>>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        assert_eq!(headers["authorization"], "Bearer fixture");
        let method = body["method"].as_str().unwrap_or("reply");
        seen.lock().unwrap().push(method.into());
        if method == "initialize" {
            return (
                [("mcp-session-id", "one")],
                Json(json!({"id":body["id"],"result":{"protocolVersion":"2025-06-18"}})),
            )
                .into_response();
        }
        assert_eq!(headers["mcp-session-id"], "one");
        assert_eq!(headers["mcp-protocol-version"], "2025-06-18");
        if method == "tools/call" {
            assert_eq!(
                body["params"],
                json!({"name":"example","arguments":{"a":1}})
            );
            let reply = json!({"id":body["id"],"result":{"structuredContent":{"done":true},"content":[{"type":"text","text":"{\"done\":true}"},{"type":"text","text":"more"}]}});
            return (
                [("content-type", "text/event-stream")],
                format!("data: {{\"id\":1,\"method\":\"ping\"}}\n\ndata: {reply}\n\n"),
            )
                .into_response();
        }
        if method == "reply" {
            assert_eq!(body["result"], json!({}));
        }
        StatusCode::ACCEPTED.into_response()
    }
    let app = Router::new()
        .route(
            "/mcp",
            post(handle).delete(|State(seen): State<Arc<Mutex<Vec<String>>>>| async move {
                seen.lock().unwrap().push("delete".into());
                StatusCode::NO_CONTENT
            }),
        )
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(["acp-mcp-call", "example", r#"{"a":1}"#])
            .env("PATH", "")
            .env("T3_ACP_MCP_ENDPOINT", endpoint)
            .env("T3_ACP_MCP_AUTHORIZATION", "Bearer fixture")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"structuredContent":{"done":true},"content":[{"type":"text","text":"more"}]})
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "initialize",
            "notifications/initialized",
            "tools/call",
            "reply",
            "delete"
        ]
    );
    server.abort();
}
