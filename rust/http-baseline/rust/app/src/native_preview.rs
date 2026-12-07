mod obscura;

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chromiumoxide::{
    Command, Connection,
    cdp::{
        browser_protocol::{
            accessibility::GetFullAxTreeParams,
            dom::{GetDocumentParams, Node, ShadowRootType},
            input::{DispatchMouseEventParams, DispatchMouseEventType, MouseButton},
            page::{
                CaptureScreenshotFormat, CaptureScreenshotParams, CreateIsolatedWorldParams,
                GetFrameTreeParams, NavigateParams,
            },
        },
        js_protocol::runtime::EvaluateParams,
    },
    types::{CdpJsonEventMessage, Message},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};
use uuid::Uuid;

use crate::original::{self, Original};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
enum Cdp {
    Webview(Connection<CdpJsonEventMessage>),
    Obscura(obscura::Client),
}
const LIMIT: usize = 4 * 1024 * 1024;
const BUDGET: Duration = Duration::from_secs(8);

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

enum Operation<'a> {
    Navigate { url: &'a str, dom_ready: bool },
    Snapshot { save: bool },
    Click { args: &'a Value },
}

fn operation(msg: &Value) -> Option<Operation<'_>> {
    if msg["jsonrpc"] != "2.0" || msg["method"] != "tools/call" || msg.get("id").is_none() {
        return None;
    }
    let args = &msg["params"]["arguments"];
    if args["tabId"].as_str()?.is_empty() {
        return None;
    }
    let name = msg["params"]["name"].as_str()?;
    let allowed: &[&str] = match name {
        "preview_navigate" => &["url", "readiness"],
        "preview_snapshot" => &["save", "includeImage"],
        "preview_act" if args["action"] == "click" => &[
            "action",
            "locator",
            "selector",
            "x",
            "y",
            "button",
            "clickCount",
        ],
        _ => return None,
    };
    if args
        .as_object()?
        .keys()
        .any(|key| key != "tabId" && !allowed.contains(&key.as_str()))
    {
        return None;
    }
    match name {
        "preview_navigate" => {
            let url = args["url"].as_str()?;
            let parsed = url::Url::parse(url).ok()?;
            if url.len() > 2048 || url.trim() != url || !matches!(parsed.scheme(), "http" | "https")
            {
                return None;
            }
            let dom_ready = match args.get("readiness") {
                None => false,
                Some(value) if value == "load" => false,
                Some(value) if value == "domContentLoaded" => true,
                _ => return None,
            };
            Some(Operation::Navigate { url, dom_ready })
        }
        "preview_snapshot" => {
            if args.get("includeImage").is_some_and(|v| v != false)
                || args.get("save").is_some_and(|v| !v.is_boolean())
            {
                return None;
            }
            Some(Operation::Snapshot {
                save: args["save"] == true,
            })
        }
        _ => {
            let locator = args.get("locator").or_else(|| args.get("selector"));
            if let Some(locator) = locator {
                let css = locator.as_str()?;
                if !css
                    .strip_prefix("css=")
                    .is_some_and(|selector| !selector.trim().is_empty())
                    || css.contains(">>")
                    || css.len() > 2048
                    || (args.get("locator").is_some() && args.get("selector").is_some())
                    || args.get("x").is_some()
                    || args.get("y").is_some()
                {
                    return None;
                }
            } else if args["x"].as_f64().zip(args["y"].as_f64()).is_none() {
                return None;
            }
            if args
                .get("clickCount")
                .is_some_and(|count| !matches!(count.as_u64(), Some(1..=3)))
                || args.get("button").is_some_and(|button| {
                    !matches!(button.as_str(), Some("left" | "middle" | "right"))
                })
            {
                return None;
            }
            Some(Operation::Click { args })
        }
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
    let mut cdp = match tokio::time::timeout(
        Duration::from_secs(1),
        Connection::<CdpJsonEventMessage>::connect(endpoint),
    )
    .await
    {
        Ok(Ok(cdp)) => cdp,
        _ => return next.run(fallback()).await,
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
        message = tokio::time::timeout(BUDGET, cdp.next()) =>
            matches!(message, Ok(Some(Ok(Message::Event(event))))
                if event.method.as_ref() == "T3.previewReady"),
    };
    if !ready {
        drop(cdp);
        return next.run(fallback()).await;
    }
    let answer = {
        let operation_ref = &operation;
        let artifacts = &state.artifacts;
        let work = tokio::time::timeout(BUDGET, async move {
            operate(&mut Cdp::Webview(cdp), operation_ref, artifacts).await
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

async fn execute<T: Command>(cdp: &mut Cdp, command: T) -> Result<T::Response> {
    let cdp = match cdp {
        Cdp::Webview(cdp) => cdp,
        Cdp::Obscura(cdp) => return cdp.execute(command).await,
    };
    let id = cdp.submit_command(command.identifier(), None, serde_json::to_value(command)?)?;
    while let Some(message) = cdp.next().await {
        if let Message::Response(reply) = message? {
            if reply.id != id {
                continue;
            }
            if let Some(error) = reply.error {
                return Err(error.message.into());
            }
            return Ok(T::response_from_value(
                reply.result.ok_or("Missing CDP result")?,
            )?);
        }
    }
    Err("The native Preview connection closed.".into())
}

async fn evaluate(cdp: &mut Cdp, expression: impl Into<String>) -> Result<Value> {
    let mut request = EvaluateParams::builder()
        .expression(expression.into())
        .return_by_value(true);
    if matches!(cdp, Cdp::Webview(_)) {
        let frame = execute(cdp, GetFrameTreeParams::default())
            .await?
            .frame_tree
            .frame
            .id;
        let world = execute(
            cdp,
            CreateIsolatedWorldParams::builder()
                .frame_id(frame)
                .world_name("t3-native-preview")
                .build()?,
        )
        .await?;
        request = request.context_id(world.execution_context_id);
    }
    let reply = execute(cdp, request.build()?).await?;
    if reply.exception_details.is_some() {
        return Err("Unable to evaluate the native Preview page.".into());
    }
    Ok(reply.result.value.unwrap_or(Value::Null))
}

const METADATA: &str = r#"(() => ({
    url: location.href, title: document.title, loading: document.readyState !== 'complete',
    visibleText: (document.body?.innerText || '').slice(0, 20000),
    protected: Array.from(document.querySelectorAll('*')).some(e =>
        e.shadowRoot || e.matches('iframe,frame,input[type=password]') ||
        getComputedStyle(e).webkitTextSecurity !== 'none')
}))()"#;

async fn operate(
    cdp: &mut Cdp,
    operation: &Operation<'_>,
    artifacts: &std::path::Path,
) -> Result<Option<Value>> {
    match operation {
        Operation::Navigate { url, dom_ready } => {
            let obscura = matches!(cdp, Cdp::Obscura(_));
            let previous = if obscura {
                Value::Null
            } else {
                evaluate(cdp, "performance.timeOrigin").await?
            };
            let reply = execute(cdp, NavigateParams::new(*url)).await?;
            if reply.is_download == Some(true) {
                return Err("The navigation started a download.".into());
            }
            if let Some(error) = reply.error_text {
                return Err(error.into());
            }
            while !obscura {
                if let Ok(state) =
                    evaluate(cdp, "[performance.timeOrigin, document.readyState]").await
                {
                    if (reply.loader_id.is_none() || state[0] != previous)
                        && (state[1] == "complete" || (*dom_ready && state[1] == "interactive"))
                    {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            Ok(Some(json!({})))
        }
        Operation::Click { args } => {
            let (x, y) = if let Some(css) = args["locator"]
                .as_str()
                .or_else(|| args["selector"].as_str())
            {
                let css = css.strip_prefix("css=").unwrap_or(css);
                let css = serde_json::to_string(css)?;
                let point = evaluate(cdp, format!(r#"(() => {{
                    const elements = document.querySelectorAll({css});
                    if (elements.length !== 1) return null;
                    const e = elements[0];
                    if (e.matches(':disabled') || e.closest('[aria-disabled=true]')) return null;
                    e.scrollIntoView({{block:'center',inline:'center',behavior:'instant'}});
                    const r = e.getBoundingClientRect();
                    const x = (Math.max(r.left,0) + Math.min(r.right,innerWidth))/2;
                    const y = (Math.max(r.top,0) + Math.min(r.bottom,innerHeight))/2;
                    if (!r.width || !r.height || !e.contains(document.elementFromPoint(x,y))) return null;
                    return [x,y];
                }})()"#)).await?;
                point[0]
                    .as_f64()
                    .zip(point[1].as_f64())
                    .ok_or("The CSS locator did not resolve to one clickable element.")?
            } else {
                args["x"]
                    .as_f64()
                    .zip(args["y"].as_f64())
                    .ok_or("Missing pointer coordinates.")?
            };
            let button = match args["button"].as_str() {
                Some("right") => MouseButton::Right,
                Some("middle") => MouseButton::Middle,
                _ => MouseButton::Left,
            };
            for kind in [
                DispatchMouseEventType::MouseMoved,
                DispatchMouseEventType::MousePressed,
                DispatchMouseEventType::MouseReleased,
            ] {
                let mut command = DispatchMouseEventParams::new(kind.clone(), x, y);
                if kind != DispatchMouseEventType::MouseMoved {
                    command.button = Some(button.clone());
                    command.click_count = Some(args["clickCount"].as_i64().unwrap_or(1));
                }
                execute(cdp, command).await?;
            }
            Ok(Some(json!({})))
        }
        Operation::Snapshot { save } => {
            if let Cdp::Obscura(client) = cdp {
                return client.snapshot(*save, artifacts).await.map(Some);
            }
            let before = evaluate(cdp, METADATA).await?;
            if before["protected"] != false
                || !safe_url(&before["url"])
                || complex_document(cdp).await?
            {
                return Ok(None);
            }
            let tree = execute(cdp, GetFullAxTreeParams::default()).await?;
            let mut access = String::new();
            for node in tree.nodes.into_iter().filter(|node| !node.ignored) {
                let Some(Value::String(role)) = node.role.and_then(|role| role.value) else {
                    continue;
                };
                if access.len() > 20_000 {
                    break;
                }
                access.push_str("- ");
                access.extend(
                    role.chars()
                        .filter(|c| c.is_ascii_alphanumeric() || *c == '-'),
                );
                if let Some(Value::String(name)) = node.name.and_then(|name| name.value) {
                    access.push(' ');
                    access.push_str(&serde_json::to_string(
                        &name.chars().take(2000).collect::<String>(),
                    )?);
                }
                access.push('\n');
            }
            let after = evaluate(cdp, METADATA).await?;
            if before != after || after["protected"] != false || complex_document(cdp).await? {
                return Ok(None);
            }
            let png = execute(
                cdp,
                CaptureScreenshotParams::builder()
                    .format(CaptureScreenshotFormat::Png)
                    .build(),
            )
            .await?;
            let png = STANDARD.decode(AsRef::<str>::as_ref(&png.data))?;
            if png.len() < 24 || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
                return Err("Invalid PNG capture.".into());
            }
            let url = before["url"].as_str().ok_or("Missing page URL")?;
            if *save {
                tokio::fs::create_dir_all(artifacts).await?;
                let path = artifacts.join(format!("browser-screenshot-{}.png", Uuid::new_v4()));
                tokio::fs::write(&path, &png).await?;
                return Ok(Some(json!({"url":url,"screenshotPath":path})));
            }
            let width = u32::from_be_bytes(png[16..20].try_into()?);
            let height = u32::from_be_bytes(png[20..24].try_into()?);
            Ok(Some(
                json!({"url":url,"title":before["title"],"loading":before["loading"],
                "visibleText":before["visibleText"], "accessibilityTree":access,
                "consoleEntries":[],"networkEntries":[],"actionTimeline":[],
                "screenshot":{"mimeType":"image/png","width":width,"height":height}}),
            ))
        }
    }
}

async fn complex_document(cdp: &mut Cdp) -> Result<bool> {
    let root = execute(
        cdp,
        GetDocumentParams::builder().depth(-1).pierce(true).build(),
    )
    .await?
    .root;
    let mut pending: Vec<&Node> = vec![&root];
    while let Some(node) = pending.pop() {
        if node.content_document.is_some()
            || node
                .shadow_roots
                .iter()
                .flatten()
                .any(|root| root.shadow_root_type != Some(ShadowRootType::UserAgent))
        {
            return Ok(true);
        }
        pending.extend(node.children.iter().flatten());
    }
    Ok(false)
}

fn safe_url(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|url| url::Url::parse(url).ok())
        .is_some_and(|url| matches!(url.scheme(), "http" | "https"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn call(name: &str, arguments: Value) -> Value {
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}})
    }
    #[test]
    fn routes_supported_requests_only() {
        assert!(matches!(
            operation(&call(
                "preview_act",
                json!({"tabId":"tab","action":"click","locator":"css=button"})
            )),
            Some(Operation::Click { .. })
        ));
        assert!(
            operation(&call(
                "preview_act",
                json!({"tabId":"tab","action":"click","locator":"aria-ref=1"})
            ))
            .is_none()
        );
        assert!(
            operation(&call(
                "preview_act",
                json!({"tabId":"tab","action":"click","selector":"text=Submit"})
            ))
            .is_none()
        );
        assert!(
            operation(&call(
                "preview_navigate",
                json!({"tabId":"tab","url":"file:///secret"})
            ))
            .is_none()
        );
        assert!(
            operation(&call(
                "preview_snapshot",
                json!({"tabId":"tab","includeImage":true})
            ))
            .is_none()
        );
    }
}
