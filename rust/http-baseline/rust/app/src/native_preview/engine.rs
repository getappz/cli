#[path = "obscura_client.rs"]
pub(crate) mod obscura_client;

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
use std::time::Duration;
use uuid::Uuid;

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(crate) enum Cdp {
    Webview(Connection<CdpJsonEventMessage>),
    Obscura(obscura_client::Client),
}
pub(crate) const BUDGET: Duration = Duration::from_secs(8);

pub(crate) enum Operation<'a> {
    Navigate { url: &'a str, dom_ready: bool },
    Snapshot { save: bool },
    Click { args: &'a Value },
}

pub(crate) fn operation(msg: &Value) -> Option<Operation<'_>> {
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

pub(crate) async fn execute<T: Command>(cdp: &mut Cdp, command: T) -> Result<T::Response> {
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

pub(crate) async fn evaluate(cdp: &mut Cdp, expression: impl Into<String>) -> Result<Value> {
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

pub(crate) async fn operate(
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
            let (x, y) = point(cdp, args).await?;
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

/// The viewport point a click or hover lands on.
pub(crate) async fn point(cdp: &mut Cdp, args: &Value) -> Result<(f64, f64)> {
    let Some(css) = args["locator"]
        .as_str()
        .or_else(|| args["selector"].as_str())
    else {
        return Ok(args["x"]
            .as_f64()
            .zip(args["y"].as_f64())
            .ok_or("Missing pointer coordinates.")?);
    };
    let css = serde_json::to_string(css.strip_prefix("css=").unwrap_or(css))?;
    let point = evaluate(
        cdp,
        format!(
            r#"(() => {{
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
            }})()"#
        ),
    )
    .await?;
    Ok(point[0]
        .as_f64()
        .zip(point[1].as_f64())
        .ok_or("The CSS locator did not resolve to one clickable element.")?)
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

pub(crate) fn safe_url(value: &Value) -> bool {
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

pub(crate) async fn connect_webview(endpoint: String) -> Result<Cdp> {
    Ok(Cdp::Webview(
        tokio::time::timeout(
            Duration::from_secs(1),
            Connection::<CdpJsonEventMessage>::connect(endpoint),
        )
        .await??,
    ))
}

pub(crate) const DIALOG_PENDING: &str =
    "A browser dialog is pending. Read preview_status and use preview_dialog first.";

fn update_dialog(dialog: &mut Value, method: &str, params: &Value) -> bool {
    match method {
        "Page.javascriptDialogOpening" => {
            *dialog = params.clone();
            true
        }
        "Page.javascriptDialogClosed" => {
            *dialog = Value::Null;
            false
        }
        _ => false,
    }
}

impl Cdp {
    pub(crate) fn dialog(&mut self) -> Option<&mut Value> {
        match self {
            Self::Webview(_) => None,
            Self::Obscura(client) => Some(client.dialog()),
        }
    }

    pub(crate) fn has_dialog(&mut self) -> bool {
        self.dialog().is_some_and(|dialog| !dialog.is_null())
    }

    pub(crate) async fn await_webview_gate(&mut self) -> bool {
        let Self::Webview(connection) = self else {
            return false;
        };
        matches!(tokio::time::timeout(BUDGET, connection.next()).await,
            Ok(Some(Ok(Message::Event(event)))) if event.method.as_ref() == "T3.previewReady")
    }
}
