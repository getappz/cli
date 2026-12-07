mod obscura;

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
mod engine;
use engine::{BUDGET, Operation, connect_webview, operate, operation};
use serde_json::{Value, json};
use std::path::PathBuf;
use uuid::Uuid;

use crate::original::{self, Original};

const LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct NativePreview {
    port: Option<u16>,
    obscura: Option<obscura::Backend>,
    artifacts: PathBuf,
    original: Original,
}

impl NativePreview {
    pub(crate) fn configured(original: Original) -> Option<Self> {
        let port = std::env::var("T3_NATIVE_PREVIEW_PORT")
            .ok()
            .and_then(|v| v.parse().ok());
        let obscura = obscura::Backend::configured();
        if port.is_none() && obscura.is_none() {
            return None;
        }
        let artifacts = PathBuf::from(std::env::var_os("T3CODE_HOME")?)
            .join("userdata")
            .join("browser-artifacts");
        Some(Self {
            port,
            obscura,
            artifacts,
            original,
        })
    }
}

pub(crate) async fn route(
    State(state): State<NativePreview>,
    request: Request,
    next: Next,
) -> Response {
    if request.method() != Method::POST
        || request.uri().path() != "/mcp"
        || request.headers().contains_key(header::ORIGIN)
        || !request.headers().contains_key(header::AUTHORIZATION)
        || !request
            .headers()
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(',')
                    .any(|part| matches!(part.trim(), "application/json" | "*/*"))
            })
        || !request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(';').next() == Some("application/json"))
    {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let Ok(body) = to_bytes(body, LIMIT).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let fallback = || Request::from_parts(parts.clone(), Body::from(body.clone()));
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return next.run(fallback()).await;
    };
    if let Some(backend) = &state.obscura {
        if let Some(response) = backend.route(&state, &parts, &msg).await {
            return response;
        }
    }
    let Some(port) = state.port else {
        return next.run(fallback()).await;
    };
    let Some(operation) = operation(&msg) else {
        return next.run(fallback()).await;
    };

    let tab = &msg["params"]["arguments"]["tabId"];
    let status = || {
        json!({"jsonrpc":"2.0","id":msg["id"],"method":"tools/call","params":{
            "name":"preview_status","arguments":{"tabId":tab}
        }})
    };
    if matches!(operation, Operation::Snapshot { .. })
        && !node_call(&state, &parts, status())
            .await
            .is_ok_and(|result| {
                let page = &result["result"]["structuredContent"];
                page["control"]["ownedByCaller"] == true && page["dialog"].is_null()
            })
    {
        return next.run(fallback()).await;
    }

    let gate = Uuid::new_v4().simple().to_string();
    let endpoint = format!("ws://127.0.0.1:{port}/{gate}");
    let Ok(mut cdp) = connect_webview(endpoint).await else {
        return next.run(fallback()).await;
    };
    let probe = json!({"jsonrpc":"2.0","id":msg["id"],"method":"tools/call","params":{
        "name":"preview_evaluate","arguments":{"tabId":tab,"expression":format!("/*t3-chromiumoxide:{gate}*/0")}
    }});
    // The Node broker validates the real caller and holds its tab-control lease while Wry
    // withholds the probe reply. The probe never runs in an attached native page.
    let auth = node_call(&state, &parts, probe);
    tokio::pin!(auth);
    let ready = tokio::select! {
        _ = &mut auth => false,
        ready = cdp.await_webview_gate() => ready,
    };
    if !ready {
        drop(cdp);
        return next.run(fallback()).await;
    }
    let answer = {
        let operation_ref = &operation;
        let artifacts = &state.artifacts;
        let work = tokio::time::timeout(BUDGET, async move {
            operate(&mut cdp, operation_ref, artifacts).await
        });
        tokio::pin!(work);
        tokio::select! {
            biased;
            response = &mut auth => return match response {
                Ok(value) => Json(value).into_response(),
                Err(response) => response,
            },
            answer = &mut work => answer,
        }
    };
    let auth = match auth.await {
        Ok(auth)
            if auth["result"]["structuredContent"]["value"] == 1
                && auth["result"]["isError"] != true =>
        {
            auth
        }
        Ok(auth) => return Json(auth).into_response(),
        Err(response) => return response,
    };
    let result = match answer {
        Ok(Ok(Some(result))) => result,
        Ok(Ok(None)) => return next.run(fallback()).await,
        Ok(Err(error)) => return tool_error(&msg["id"], &error.to_string()),
        Err(_) => return tool_error(&msg["id"], "Chromiumoxide Preview operation timed out."),
    };
    if matches!(operation, Operation::Navigate { .. }) {
        return match node_call(&state, &parts, status()).await {
            Ok(status) => native_response(status),
            Err(response) => response,
        };
    }
    let mut result = result;
    if matches!(operation, Operation::Click { .. }) {
        if let Some(icon) = auth["result"]["structuredContent"].get("toolIcon") {
            result["toolIcon"] = icon.clone();
        }
    }
    native_response(json!({"jsonrpc":"2.0","id":msg["id"],"result":{
        "isError":false,"structuredContent":result,"content":[{"type":"text","text":result.to_string()}]
    }}))
}

fn native_response(message: Value) -> Response {
    let mut response = Json(message).into_response();
    response.headers_mut().insert(
        "x-t3-preview-backend",
        axum::http::HeaderValue::from_static("chromiumoxide"),
    );
    response
}

async fn node_call(
    state: &NativePreview,
    parts: &axum::http::request::Parts,
    input: Value,
) -> std::result::Result<Value, Response> {
    let invalid = || StatusCode::BAD_GATEWAY.into_response();
    let mut request = Request::from_parts(parts.clone(), Body::from(input.to_string()));
    request.headers_mut().remove(header::CONTENT_LENGTH);
    request.headers_mut().insert(
        header::ACCEPT_ENCODING,
        axum::http::HeaderValue::from_static("identity"),
    );
    request.headers_mut().insert(
        header::ACCEPT,
        axum::http::HeaderValue::from_static("application/json, text/event-stream"),
    );
    let response = original::proxy(State(state.original.clone()), request).await;
    if !response.status().is_success() {
        return Err(response);
    }
    let bytes = to_bytes(response.into_body(), LIMIT)
        .await
        .map_err(|_| invalid())?;
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    let data = text
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap_or(text);
    serde_json::from_str(data).map_err(|_| invalid())
}

fn tool_error(id: &Value, message: &str) -> Response {
    let message: String = message.chars().take(1024).collect();
    let data = json!({"code":"invalid_request","message":message});
    Json(json!({"jsonrpc":"2.0","id":id,"result":{
        "isError":true,"content":[{"type":"text","text":data.to_string()}]
    }}))
    .into_response()
}
