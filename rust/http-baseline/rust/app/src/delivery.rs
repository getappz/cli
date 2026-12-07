use crate::original::{Original, proxy};
use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[path = "../../../../app/src/serve/attachments/delivery_store.rs"]
mod store;

const MCP: &str = "/mcp";
const LIST: &str = "/api/delivered-files";
const DOWNLOAD: &str = "/api/delivered-files/download";
const TOOL: &str = "present_files";

fn mcp_message(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice(bytes).ok().or_else(|| {
        std::str::from_utf8(bytes)
            .ok()?
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
            .find(|msg| {
                msg.get("id").is_some()
                    && (msg.get("result").is_some() || msg.get("error").is_some())
            })
    })
}

async fn node_request(
    original: Original,
    source: &Parts,
    method: Method,
    path: &str,
    payload: Option<Value>,
) -> Response {
    let mut request =
        Request::new(payload.map_or_else(Body::empty, |json| Body::from(json.to_string())));
    *request.uri_mut() = path.parse().expect("static local path");
    *request.method_mut() = method;
    *request.headers_mut() = source.headers.clone();
    for header in [
        header::CONTENT_LENGTH,
        header::ACCEPT_ENCODING,
        header::CONTENT_ENCODING,
        header::TRANSFER_ENCODING,
    ] {
        request.headers_mut().remove(header);
    }
    request
        .headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    request.headers_mut().insert(
        header::ACCEPT,
        "application/json, text/event-stream".parse().unwrap(),
    );
    if let Some(peer) = source
        .extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
    {
        request.extensions_mut().insert(*peer);
    }
    proxy(State(original), request).await
}

async fn caller_thread(original: Original, parts: &Parts) -> Option<String> {
    let arguments = json!({"limit":1});
    let probe_id = "t3-delivery-caller";
    for params in [
        json!({"name":"t3_thread_list","arguments":arguments}),
        json!({"name":"tool_call","arguments":{"name":"t3_thread_list","arguments":arguments}}),
    ] {
        let response = node_request(
            original.clone(),
            parts,
            Method::POST,
            MCP,
            Some(json!({"jsonrpc":"2.0","id":probe_id,"method":"tools/call","params":params})),
        )
        .await;
        if !response.status().is_success() {
            return None;
        }
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.ok()?;
        let result = mcp_message(&bytes)?;
        if result["id"] != probe_id {
            return None;
        }
        if let Some(thread) = result
            .pointer("/result/structuredContent/currentThreadId")
            .and_then(Value::as_str)
        {
            return Some(thread.to_owned());
        }
    }
    None
}

fn present(dir: &Path, thread: &str, args: &Value) -> Result<Value, String> {
    let db = rusqlite::Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|_| "Could not read the caller's turn")?;
    let run = db.query_row("SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status='running' ORDER BY ordinal DESC LIMIT 1", [thread], |row| row.get::<_, String>(0))
        .map_err(|_| "Files can only be delivered from an active turn")?;
    store::present(dir, &run, Some(thread), args)
}

async fn mcp(original: Original, dir: PathBuf, request: Request, next: Next) -> Response {
    if request.headers().contains_key(header::ORIGIN) {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, 4 * 1024 * 1024).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let replay = || Request::from_parts(parts.clone(), Body::from(bytes.clone()));
    let Ok(message) = serde_json::from_slice::<Value>(&bytes) else {
        return next.run(replay()).await;
    };
    match message["method"].as_str() {
        Some("tools/list") if message.get("id").is_some() => {
            if caller_thread(original, &parts).await.is_none() {
                return next.run(replay()).await;
            }
            let mut list_request = replay();
            list_request.headers_mut().remove(header::ACCEPT_ENCODING);
            let answer = next.run(list_request).await;
            if !answer.status().is_success() {
                return answer;
            }
            let (headers, body) = answer.into_parts();
            let Ok(bytes) = to_bytes(body, 4 * 1024 * 1024).await else {
                return StatusCode::BAD_GATEWAY.into_response();
            };
            let Some(mut reply) = mcp_message(&bytes) else {
                return Response::from_parts(headers, Body::from(bytes));
            };
            let Some(tools) = reply
                .pointer_mut("/result/tools")
                .and_then(Value::as_array_mut)
            else {
                return Response::from_parts(headers, Body::from(bytes));
            };
            tools.push(json!({"name":TOOL,"description":"Deliver a finished file from the current turn's workspace to the user.","inputSchema":{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative file path"}},"required":["path"]}}));
            let mut response = Json(reply).into_response();
            if let Some(session) = headers.headers.get("mcp-session-id") {
                response
                    .headers_mut()
                    .insert("mcp-session-id", session.clone());
            }
            response
        }
        Some("tools/call") if message["params"]["name"] == TOOL && message.get("id").is_some() => {
            let thread = caller_thread(original, &parts).await;
            let result = if let Some(thread) = thread {
                let args = message["params"]["arguments"].clone();
                tokio::task::spawn_blocking(move || present(&dir, &thread, &args))
                    .await
                    .unwrap_or_else(|_| Err("Could not deliver the file".into()))
            } else {
                Err("File delivery requires a current provider thread".into())
            };
            let result = match result {
                Ok(file) => {
                    json!({"structuredContent":file,"content":[{"type":"text","text":"File delivered."}]})
                }
                Err(error) => json!({"isError":true,"content":[{"type":"text","text":error}]}),
            };
            Json(json!({"jsonrpc":"2.0","id":message["id"],"result":result})).into_response()
        }
        _ => next.run(replay()).await,
    }
}

async fn files(original: Original, dir: PathBuf, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    let response = node_request(original, &parts, Method::GET, "/api/auth/session", None).await;
    let Ok(bytes) = to_bytes(response.into_body(), 64 * 1024).await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let Some(session) = mcp_message(&bytes).filter(|state| state["authenticated"] == true) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !["permissions", "scopes"].iter().any(|key| {
        session[*key]
            .as_array()
            .is_some_and(|scopes| scopes.iter().any(|scope| scope == "orchestration:read"))
    }) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let query: std::collections::HashMap<_, _> =
        url::form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let Some(thread) = query
        .get("threadId")
        .filter(|id| !id.is_empty() && id.len() <= 512)
        .cloned()
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if parts.uri.path() == DOWNLOAD {
        let Some(id) = query
            .get("id")
            .filter(|id| {
                id.starts_with("delivered-")
                    && id.len() <= 64
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
            .cloned()
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Some((_, ext)) = id.rsplit_once('-') else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let file = dir.join("attachments").join(format!("{id}.{ext}"));
        let exists = tokio::task::spawn_blocking(move || {
            store::index(&dir).and_then(|db| {
                db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM delivered_files WHERE thread_id=?1 AND id=?2)",
                    [&thread, &id],
                    |row| row.get::<_, bool>(0),
                )
            })
        })
        .await;
        if !matches!(exists, Ok(Ok(true)))
            || !tokio::fs::symlink_metadata(&file)
                .await
                .is_ok_and(|metadata| metadata.is_file())
        {
            return StatusCode::NOT_FOUND.into_response();
        }
        let Ok(file) = tokio::fs::File::open(file).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        return (
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CACHE_CONTROL, "no-store"),
                (header::CONTENT_DISPOSITION, "attachment"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            Body::from_stream(tokio_util::io::ReaderStream::new(file)),
        )
            .into_response();
    }
    let result = tokio::task::spawn_blocking(move || {
        let db = store::index(&dir)?;
        let mut query = db.prepare("SELECT id, run_id, run_ordinal, name, size_bytes FROM delivered_files WHERE thread_id=?1 ORDER BY run_ordinal DESC, rowid DESC LIMIT 200")?;
        let rows = query.query_map([&thread], |row| {
            let id = row.get::<_, String>(0)?;
            let params = url::form_urlencoded::Serializer::new(String::new()).append_pair("threadId", &thread).append_pair("id", &id).finish();
            Ok(json!({"id":id,"runId":row.get::<_,String>(1)?,"runOrdinal":row.get::<_,i64>(2)?,"name":row.get::<_,String>(3)?,"sizeBytes":row.get::<_,i64>(4)?,"downloadUrl":format!("{DOWNLOAD}?{params}")}))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    }).await;
    match result {
        Ok(Ok(files)) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"files":files})),
        )
            .into_response(),
        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub async fn handle(
    State((original, dir)): State<(Original, PathBuf)>,
    request: Request,
    next: Next,
) -> Response {
    match (request.method(), request.uri().path()) {
        (&Method::POST, MCP) => mcp(original, dir, request, next).await,
        (&Method::GET, LIST | DOWNLOAD) => files(original, dir, request).await,
        _ => next.run(request).await,
    }
}
