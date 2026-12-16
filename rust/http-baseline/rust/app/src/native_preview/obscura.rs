use super::engine::obscura_client::{Client, configured_executable};
use super::engine::{Cdp, Result, evaluate, execute, safe_url};
use super::*;
use chromiumoxide::cdp::browser_protocol::page::GetFrameTreeParams;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

#[derive(Clone)]
pub(super) struct Backend {
    executable: PathBuf,
    slots: Arc<Semaphore>,
    tabs: Arc<Mutex<HashMap<String, Arc<Mutex<Tab>>>>>,
}

struct Tab {
    connection: Option<(Cdp, OwnedSemaphorePermit)>,
    used: Instant,
    url: String,
    title: String,
}

impl Backend {
    pub(super) fn configured() -> Option<Self> {
        let executable = configured_executable()?;
        Some(Self {
            executable,
            slots: Arc::new(Semaphore::new(8)),
            tabs: Default::default(),
        })
    }

    pub(super) async fn route(
        &self,
        state: &NativePreview,
        parts: &axum::http::request::Parts,
        msg: &Value,
    ) -> Option<Response> {
        if msg["jsonrpc"] != "2.0" || msg["method"] != "tools/call" || msg.get("id").is_none() {
            return None;
        }
        let name = msg["params"]["name"].as_str()?;
        let args = &msg["params"]["arguments"];
        if name == "preview_open" {
            let url = headless_open_url(args)?;
            let mut setup = msg.clone();
            setup["params"]["arguments"].as_object_mut()?.remove("url");
            let mut opened = match node_call(state, parts, setup).await {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            let status = &mut opened["result"]["structuredContent"];
            let Some(tab_id) = status["tabId"].as_str().map(str::to_owned) else {
                return Some(Json(opened).into_response());
            };
            if status["control"]["ownedByCaller"] != true {
                return Some(tool_error(
                    &msg["id"],
                    "Obscura requires an agent-owned Preview tab.",
                ));
            }
            if !uses_isolated_profile(status, &tab_id) {
                return Some(
                    match node_call(
                        state,
                        parts,
                        call(msg, "preview_navigate", json!({"tabId":tab_id,"url":url})),
                    )
                    .await
                    {
                        Ok(reply) => Json(reply).into_response(),
                        Err(response) => response,
                    },
                );
            }
            let mut cleanup = Some((
                state.clone(),
                parts.clone(),
                call(msg, "t3_preview_close", json!({"tabId":tab_id})),
            ));
            struct CloseOnDrop<'a>(
                &'a mut Option<(NativePreview, axum::http::request::Parts, Value)>,
            );
            impl Drop for CloseOnDrop<'_> {
                fn drop(&mut self) {
                    if let Some((state, parts, close)) = self.0.take() {
                        tokio::spawn(async move {
                            let _ = tokio::time::timeout(BUDGET, node_call(&state, &parts, close))
                                .await;
                        });
                    }
                }
            }
            let cleanup = CloseOnDrop(&mut cleanup);
            let limit = || {
                Some(tool_error(
                    &msg["id"],
                    "Close a headless Preview tab before opening another.",
                ))
            };
            let Ok(permit) = self.slots.clone().try_acquire_owned() else {
                return limit();
            };
            if self.tabs.lock().await.len() >= 128 {
                return limit();
            }
            let setup = async {
                let browser = Client::start_browser(&self.executable, |command| {
                    let mut command = tokio::process::Command::from(command);
                    #[cfg(windows)]
                    command.creation_flags(0x08000000);
                    let mut child = command.kill_on_drop(true).spawn()?;
                    Ok(move || child.try_wait())
                })
                .await?;
                let mut client = browser.create_isolated_context().await?.into_page().await?;
                client.command("Page.getFrameTree", json!({})).await?;
                client.command("Network.enable", json!({})).await?;
                let mut cdp = Cdp::Obscura(client);
                operate(
                    &mut cdp,
                    &Operation::Navigate {
                        url,
                        dom_ready: false,
                    },
                    &state.artifacts,
                )
                .await?;
                let (url, title) = current_page(&mut cdp).await?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(Tab {
                    connection: Some((cdp, permit)),
                    used: Instant::now(),
                    url,
                    title,
                })
            };
            let tab = match tokio::time::timeout(Duration::from_secs(20), setup).await {
                Ok(Ok(tab)) => tab,
                _ => {
                    return Some(tool_error(
                        &msg["id"],
                        "Could not start or navigate the Obscura browser.",
                    ));
                }
            };
            update_status(status, &tab_id, &tab);
            let tab = Arc::new(Mutex::new(tab));
            let weak = Arc::downgrade(&tab);
            tokio::spawn(async move {
                let idle = Duration::from_secs(900);
                let mut remaining = idle;
                loop {
                    tokio::time::sleep(remaining).await;
                    let Some(tab) = weak.upgrade() else {
                        break;
                    };
                    let mut tab = tab.lock().await;
                    remaining = idle.saturating_sub(tab.used.elapsed());
                    if remaining.is_zero() {
                        tab.connection.take();
                        break;
                    }
                }
            });
            self.tabs.lock().await.insert(tab_id, tab);
            cleanup.0.take();
            return Some(response(opened));
        }

        let id = args["tabId"].as_str()?;
        let tab = self.tabs.lock().await.get(id)?.clone();
        let mut tab = tab.lock().await;
        let mut status = match node_call(
            state,
            parts,
            call(msg, "preview_status", json!({"tabId":id})),
        )
        .await
        {
            Ok(value) => value,
            Err(response) => return Some(response),
        };
        let page = &mut status["result"]["structuredContent"];
        if page["tabId"] != id || page["control"]["ownedByCaller"] != true {
            return Some(tool_error(
                &msg["id"],
                "You do not own this headless Preview tab.",
            ));
        }
        if name == "preview_status" {
            if let Some((cdp, _)) = tab.connection.as_mut() {
                if let Ok(Ok((url, title))) =
                    tokio::time::timeout(Duration::from_secs(1), current_page(cdp)).await
                {
                    tab.url = url;
                    tab.title = title;
                }
            }
            update_status(page, id, &tab);
            return Some(response(status));
        }
        if name == "t3_preview_close" {
            let closed = node_call(state, parts, msg.clone()).await;
            return Some(match closed {
                Ok(closed) => {
                    if closed.get("error").is_none() && closed["result"]["isError"] != true {
                        drop(tab);
                        self.tabs.lock().await.remove(id);
                    }
                    Json(closed).into_response()
                }
                Err(response) => response,
            });
        }
        let Some(operation) = operation(msg) else {
            return Some(tool_error(
                &msg["id"],
                "This operation is unavailable on Obscura headless tabs.",
            ));
        };
        if !matches!(operation, Operation::Snapshot { .. }) {
            match node_call(
                state,
                parts,
                call(
                    msg,
                    "preview_evaluate",
                    json!({"tabId":id,"expression":"0"}),
                ),
            )
            .await
            {
                Ok(reply)
                    if reply["result"]["structuredContent"]["value"] == 0
                        && reply["result"]["isError"] != true => {}
                Ok(reply) => return Some(Json(reply).into_response()),
                Err(response) => return Some(response),
            }
        }
        tab.used = Instant::now();
        let Some((cdp, _)) = tab.connection.as_mut() else {
            return Some(tool_error(
                &msg["id"],
                "This Obscura tab expired. Close it and open a new headless Preview.",
            ));
        };
        let result =
            match tokio::time::timeout(BUDGET, operate(cdp, &operation, &state.artifacts)).await {
                Ok(Ok(Some(result))) => result,
                Ok(Err(error)) => return Some(tool_error(&msg["id"], &error.to_string())),
                _ => {
                    return Some(tool_error(
                        &msg["id"],
                        "Obscura Preview operation did not complete.",
                    ));
                }
            };
        if matches!(operation, Operation::Navigate { .. }) {
            match tokio::time::timeout(Duration::from_secs(1), current_page(cdp)).await {
                Ok(Ok((url, title))) => {
                    tab.url = url;
                    tab.title = title;
                }
                _ => {
                    return Some(tool_error(
                        &msg["id"],
                        "Unable to read Obscura navigation status.",
                    ));
                }
            }
            update_status(page, id, &tab);
            return Some(response(status));
        }
        Some(response(json!({"jsonrpc":"2.0","id":msg["id"],"result":{
            "isError":false,"structuredContent":result,"content":[{"type":"text","text":result.to_string()}]
        }})))
    }
}

fn headless_open_url(args: &Value) -> Option<&str> {
    let url = args["url"].as_str()?;
    (args["open"] == false
        && args["reuseExistingTab"] == false
        && args
            .get("profileId")
            .is_none_or(|profile| profile == "incognito")
        && safe_url(&args["url"])
        && url.trim() == url
        && url.len() <= 2048
        && args.as_object()?.keys().all(|key| {
            matches!(
                key.as_str(),
                "url" | "open" | "reuseExistingTab" | "profileId"
            )
        }))
    .then_some(url)
}

fn uses_isolated_profile(status: &Value, tab_id: &str) -> bool {
    status["tabs"].as_array().is_some_and(|tabs| {
        tabs.iter().any(|tab| {
            tab["tabId"] == tab_id
                && tab
                    .get("profileId")
                    .is_none_or(|profile| profile == "incognito")
        })
    })
}

fn call(msg: &Value, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":msg["id"],"method":"tools/call","params":{"name":name,"arguments":arguments}})
}

fn update_status(page: &mut Value, id: &str, state: &Tab) {
    page["url"] = json!(state.url);
    page["title"] = json!(state.title);
    page["loading"] = json!(false);
    if let Some(tabs) = page["tabs"].as_array_mut() {
        for tab in tabs.iter_mut().filter(|tab| tab["tabId"] == id) {
            tab["url"] = json!(state.url);
        }
    }
}

fn response(mut message: Value) -> Response {
    let result = &mut message["result"];
    if let Some(data) = result.get("structuredContent") {
        result["content"] = json!([{"type":"text","text":data.to_string()}]);
    }
    let mut response = Json(message).into_response();
    response.headers_mut().insert(
        "x-t3-preview-backend",
        axum::http::HeaderValue::from_static("obscura"),
    );
    response
}

async fn current_page(cdp: &mut Cdp) -> Result<(String, String)> {
    let url = execute(cdp, GetFrameTreeParams::default())
        .await?
        .frame_tree
        .frame
        .url;
    if !safe_url(&json!(url)) {
        return Err("Obscura left the supported HTTP(S) document.".into());
    }
    let title = evaluate(cdp, "document.title").await?;
    Ok((
        url,
        title
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(2048)
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::engine::obscura_client::{executable_name, find_executable};
    use super::*;

    #[test]
    fn finds_the_native_install_and_accepts_an_explicit_override() {
        let root = tempfile::tempdir().unwrap();
        let bundled = root
            .path()
            .join("T3 Code/tools/obscura")
            .join(executable_name());
        let override_path = root.path().join("custom.exe");
        std::fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        std::fs::write(&bundled, "").unwrap();
        std::fs::write(&override_path, "").unwrap();
        assert_eq!(
            find_executable(None, Some(root.path()), None),
            Some(bundled)
        );
        assert_eq!(
            find_executable(Some(&override_path), Some(root.path()), None),
            Some(override_path)
        );
        assert_eq!(
            find_executable(
                Some(std::path::Path::new("relative.exe")),
                Some(root.path()),
                None
            ),
            None
        );
        assert_eq!(find_executable(None, None, None), None);
    }

    #[test]
    fn explicit_incognito_profiles_use_the_isolated_obscura_context() {
        let mut args = json!({
            "url":"https://example.test/", "open":false,
            "reuseExistingTab":false, "profileId":"incognito",
        });
        assert_eq!(headless_open_url(&args), Some("https://example.test/"));
        for profile in [
            json!("default"),
            json!("Work"),
            json!("Incognito"),
            json!(""),
            json!(null),
            json!(42),
        ] {
            args["profileId"] = profile;
            assert_eq!(headless_open_url(&args), None);
        }
    }

    #[tokio::test]
    async fn resolved_persistent_defaults_stay_on_node() {
        let mut status = json!({"tabs":[
            {"tabId":"other","profileId":"incognito"},
            {"tabId":"opened","profileId":"work"},
        ]});
        assert!(!uses_isolated_profile(&status, "opened"));
        status["tabs"][1]["profileId"] = json!("default");
        assert!(!uses_isolated_profile(&status, "opened"));
        status["tabs"][1]["profileId"] = json!("incognito");
        assert!(uses_isolated_profile(&status, "opened"));
        status["tabs"][1]
            .as_object_mut()
            .unwrap()
            .remove("profileId");
        assert!(uses_isolated_profile(&status, "opened"));
        assert!(!uses_isolated_profile(&status, "missing"));

        let calls = Arc::new(Mutex::new(Vec::new()));
        let captured = calls.clone();
        let app = axum::Router::new().route(
            "/mcp",
            axum::routing::post(move |Json(input): Json<Value>| {
                let captured = captured.clone();
                async move {
                    captured.lock().await.push(input.clone());
                    let status = if input["params"]["name"] == "preview_open" {
                        json!({"tabId":"opened","control":{"ownedByCaller":true},
                            "tabs":[{"tabId":"opened","profileId":"work"}]})
                    } else {
                        json!({"tabId":"opened","url":"https://example.test/"})
                    };
                    Json(json!({"jsonrpc":"2.0","id":input["id"],"result":{
                        "structuredContent":status,"isError":false
                    }}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let state = NativePreview {
            port: None,
            obscura: None,
            artifacts: PathBuf::new(),
            original: Original::attach(port, axum::http::HeaderValue::from_static("fixture")),
        };
        let backend = Backend {
            executable: PathBuf::from("missing-obscura-fixture"),
            slots: Arc::new(Semaphore::new(1)),
            tabs: Default::default(),
        };
        let (parts, _) = Request::builder()
            .method(Method::POST)
            .header(header::CONTENT_TYPE, "application/json")
            .uri("/mcp")
            .body(Body::empty())
            .unwrap()
            .into_parts();
        let result = backend
            .route(
                &state,
                &parts,
                &json!({
                    "jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                        "name":"preview_open","arguments":{
                            "url":"https://example.test/","open":false,"reuseExistingTab":false
                        }
                    }
                }),
            )
            .await;
        stop.send(()).unwrap();
        server.await.unwrap();
        let reply: Value =
            serde_json::from_slice(&to_bytes(result.unwrap().into_body(), LIMIT).await.unwrap())
                .unwrap();
        assert_eq!(
            reply["result"]["structuredContent"]["url"],
            "https://example.test/"
        );
        let calls = calls.lock().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1]["params"],
            json!({"name":"preview_navigate","arguments":{
                "tabId":"opened","url":"https://example.test/"
            }})
        );
        assert!(backend.tabs.lock().await.is_empty());
    }

    #[test]
    fn only_explicit_new_headless_http_tabs_use_obscura() {
        let args = json!({"url":"https://example.test/","open":false,"reuseExistingTab":false});
        assert_eq!(headless_open_url(&args), Some("https://example.test/"));
        for (key, value) in [
            ("open", json!(true)),
            ("reuseExistingTab", json!(true)),
            ("url", json!("file:///tmp/test")),
            ("tabId", json!("existing")),
        ] {
            let mut rejected = args.clone();
            rejected[key] = value;
            assert_eq!(headless_open_url(&rejected), None);
        }
    }
}
