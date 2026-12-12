mod v2;

use super::{Tree, claude_input::detected_mime, title_json};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::Read,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use url::Url;

pub(crate) fn model(value: &Value) -> Result<(&str, &str), String> {
    value
        .as_str()
        .and_then(|value| value.trim().split_once('/'))
        .filter(|(provider, model)| !provider.is_empty() && !model.is_empty())
        .ok_or_else(|| "OpenCode title model must use the provider/model format".into())
}

pub(crate) fn connection_settings(config: &Value) -> Result<(Option<Url>, &str), String> {
    let mut endpoint = None;
    if let Some(raw) = config["serverUrl"]
        .as_str()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        let url = Url::parse(raw).map_err(|_| "Invalid OpenCode server URL")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("Invalid OpenCode server URL".into());
        }
        endpoint = Some(url);
    }
    let password = match &config["serverPassword"] {
        Value::Null => "",
        Value::String(password)
            if password != "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}" =>
        {
            password
        }
        _ => return Err("OpenCode title generation requires private password resolution".into()),
    };
    Ok((endpoint, password))
}

#[derive(Clone)]
struct Server {
    url: Url,
    directory: String,
    authorization: String,
    http: ureq::Agent,
}

impl Server {
    fn http_request(
        &self,
        method: &str,
        path: &str,
        accept: &str,
        timeout: Duration,
    ) -> ureq::Request {
        let mut url = self.url.clone();
        url.set_path(&format!("{}{path}", self.url.path().trim_end_matches('/')));
        url.query_pairs_mut()
            .append_pair("directory", &self.directory);
        self.http
            .request(method, url.as_str())
            .set("Accept", accept)
            .set("Authorization", &self.authorization)
            .timeout(timeout)
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let request = self.http_request(method, path, "application/json", timeout);
        let response = if let Some(body) = body {
            request
                .set("Content-Type", "application/json")
                .send_string(&body.to_string())
        } else {
            request.call()
        }
        .map_err(|error| match error {
            ureq::Error::Status(status, _) => {
                format!("OpenCode title request failed (HTTP {status})")
            }
            _ => "Could not reach the OpenCode title server".to_string(),
        })?;
        if response.status() == 204 {
            return Ok(Value::Null);
        }
        serde_json::from_reader(response.into_reader().take(4 * 1024 * 1024))
            .map_err(|_| "OpenCode returned an invalid title response".into())
    }
}

pub(crate) fn generate(
    mut command: Command,
    cwd: &Path,
    config: &Value,
    selection: &Value,
    prompt: &str,
    images: &[PathBuf],
    stop: &AtomicBool,
) -> Result<Value, String> {
    let (provider, model) = model(&selection["model"])?;
    let (url, configured_password) = connection_settings(config)?;
    let external = url.is_some();
    let mut process = None;
    let (url, password) = if let Some(url) = url {
        (url, configured_password.to_owned())
    } else {
        let port = TcpListener::bind(("127.0.0.1", 0))
            .and_then(|listener| listener.local_addr())
            .map_err(|_| "Could not allocate an OpenCode title server port")?
            .port();
        let password = if configured_password.is_empty() {
            command
                .get_envs()
                .find(|(key, _)| *key == "OPENCODE_SERVER_PASSWORD")
                .and_then(|(_, value)| value.and_then(std::ffi::OsStr::to_str).map(str::to_owned))
                .or_else(|| std::env::var("OPENCODE_SERVER_PASSWORD").ok())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string())
        } else {
            configured_password.to_owned()
        };
        command
            .current_dir(cwd)
            .args(["serve", "--hostname=127.0.0.1", &format!("--port={port}")])
            .env("OPENCODE_SERVER_PASSWORD", &password)
            .env("OPENCODE_PASSWORD", &password)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        process =
            Some(Tree::new(&mut command).map_err(|_| "Could not start OpenCode title server")?);
        (
            Url::parse(&format!("http://127.0.0.1:{port}")).unwrap(),
            password,
        )
    };
    let server = Server {
        url,
        directory: cwd.to_string_lossy().into_owned(),
        authorization: format!("Basic {}", STANDARD.encode(format!("opencode:{password}"))),
        http: ureq::AgentBuilder::new().redirects(0).build(),
    };
    let startup = Instant::now() + Duration::from_secs(20);
    loop {
        if stop.load(Ordering::Acquire) || Instant::now() >= startup {
            return Err("OpenCode title server startup was stopped or timed out".into());
        }
        let probe_timeout = Duration::from_secs(2);
        let info = server.request("GET", "/api/info", None, probe_timeout);
        if info.is_ok_and(|value| {
            value["pid"].is_u64()
                && value["version"]
                    .as_str()
                    .and_then(|version| version.split('.').next())
                    .and_then(|major| major.parse::<u32>().ok())
                    .is_some_and(|major| major >= 2)
        }) {
            return v2::generate(
                &server,
                (provider, model),
                selection,
                prompt,
                if external { &[] } else { images },
                stop,
            );
        }
        let health = server.request("GET", "/global/health", None, probe_timeout);
        if health
            .as_ref()
            .is_ok_and(|value| value["healthy"] == true && value["version"].is_string())
        {
            break;
        }
        let Some(process) = process.as_mut() else {
            return Err("Could not verify the OpenCode title server".into());
        };
        if process
            .try_wait()
            .map_err(|_| "Could not check the OpenCode title server")?
            .is_some()
        {
            return Err("OpenCode title server exited during startup".into());
        }
        thread::sleep(Duration::from_millis(50));
    }

    let request_timeout = Duration::from_secs(5);
    let session = server.request(
        "POST",
        "/session",
        Some(&json!({
            "title":"T3 Code generateThreadTitle",
            "permission":[{"permission":"*","pattern":"*","action":"deny"},
                          {"permission":"read","pattern":"*","action":"allow"}]
        })),
        request_timeout,
    )?;
    let session = session_id(&session["id"])?;
    let path = format!("/session/{session}");
    let result = (|| {
        if stop.load(Ordering::Acquire) {
            return Err("OpenCode title generation was stopped".into());
        }
        let mut parts = vec![json!({"type":"text","text":prompt})];
        for image in images {
            let mut head = [0; 12];
            let Ok(mut file) = File::open(image) else {
                continue;
            };
            if file
                .metadata()
                .is_ok_and(|info| info.len() <= 20 * 1024 * 1024)
                && let Ok(count) = file.read(&mut head)
                && let Some(mime) = detected_mime(&head[..count])
                && let Ok(url) = Url::from_file_path(image)
            {
                parts.push(json!({"type":"file","mime":mime,"url":url.as_str(),"filename":image.file_name()}));
            }
        }
        let mut body = json!({"model":{"providerID":provider,"modelID":model},"parts":parts});
        if let Some(agent) = crate::provider_jobs::model_option(selection, "agent") {
            body["agent"] = agent.into();
        }
        if let Some(variant) = crate::provider_jobs::model_option(selection, "variant")
            .filter(|variant| *variant != "t3:default")
        {
            let catalog = server
                .request("GET", "/provider", None, request_timeout)
                .ok();
            let models = catalog
                .as_ref()
                .and_then(|value| value["all"].as_array())
                .and_then(|all| all.iter().find(|value| value["id"] == provider));
            let known_model = models.and_then(|entry| entry["models"].get(model));
            if known_model.is_none_or(|entry| entry["variants"].get(variant).is_some()) {
                body["variant"] = variant.into();
            }
        }
        let server = server.clone();
        let message = format!("{path}/message");
        let timeout = Duration::from_secs(180);
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let _ = send.send(server.request("POST", &message, Some(&body), timeout));
        });
        while !stop.load(Ordering::Acquire) {
            match receive.recv_timeout(Duration::from_millis(100)) {
                Ok(response) => {
                    let response = response?;
                    if !response["info"]["error"].is_null() {
                        return Err("OpenCode title generation failed".into());
                    }
                    let text: String = response["parts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|part| part["type"] == "text")
                        .filter_map(|part| part["text"].as_str())
                        .collect();
                    return title_json(&text);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Err("OpenCode title generation was stopped".into())
    })();
    if result.is_err() {
        let _ = server.request("POST", &format!("{path}/abort"), None, request_timeout);
    }
    let _ = server.request("DELETE", &path, None, request_timeout);
    result
}

fn session_id(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .filter(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        })
        .ok_or_else(|| "OpenCode returned an invalid title session or request ID".into())
}
