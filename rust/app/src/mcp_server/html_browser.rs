//! Headless Chrome for `html_render` heights and `html_preview`, as
//! `apps/server/src/htmlRender/headlessChrome.ts`.
//!
//! Chrome is driven over a pipe only this process holds, never a debugging port, and every request
//! goes through [`proxy`], which refuses local addresses.

mod install;
mod proxy;

pub(super) use install::{executable, installed};

use crate::provider_run::Tree;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, PipeReader, PipeWriter, Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::Semaphore};

const PAGE_ORIGIN: &str = "http://t3-page.localhost";
const PAGE_URL: &str = "http://t3-page.localhost/page.html";
const VIEWPORT_HEIGHT: u64 = 800;
const MAX_CAPTURE_HEIGHT: u64 = 4_000;
const MAX_CONSOLE_MESSAGES: usize = 20;
const MAX_CONSOLE_TEXT_CHARS: usize = 500;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);
const MEASURE_TIMEOUT: Duration = Duration::from_secs(6);
/// Waits for fonts and two paint frames to capture late layout.
const SETTLE: &str = "document.fonts.ready.then(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true)))))";
/// scrollHeight is at least the viewport height; use the root box for shorter pages.
const MEASURE: &str = "(() => { const root = document.documentElement; return root.scrollHeight > root.clientHeight ? root.scrollHeight : root.getBoundingClientRect().height; })()";

static BROWSERS: Semaphore = Semaphore::const_new(2);

pub(super) struct Capture {
    pub(super) content_height: u64,
    pub(super) captured_height: u64,
    /// Base64 PNG.
    pub(super) png: String,
    pub(super) console: Vec<Value>,
}

/// The page's height at each width, from a fresh load, since pages may lay out only at load.
/// Call from a blocking thread of a Tokio runtime.
pub(super) fn measure(
    executable: &Path,
    html: &str,
    widths: &[u64],
    fragment: &str,
) -> Result<Vec<(u64, u64)>, String> {
    let runtime = Handle::current();
    let _permit = runtime.block_on(BROWSERS.acquire()).map_err(|_| "closed")?;
    let late = format!(
        "measuring took longer than {} seconds",
        MEASURE_TIMEOUT.as_secs()
    );
    let mut browser = Browser::launch(&runtime, executable, html, MEASURE_TIMEOUT, late)?;
    widths
        .iter()
        .map(|&width| {
            let target = browser.open_page(width, "dark")?;
            let height = browser.load(fragment)?;
            browser.call("Target.closeTarget", json!({"targetId":target}), None)?;
            Ok((width, height))
        })
        .collect()
}

/// Call from a blocking thread of a Tokio runtime.
pub(super) fn capture(
    executable: &Path,
    html: &str,
    width: u64,
    fragment: &str,
    appearance: &str,
) -> Result<Capture, String> {
    let runtime = Handle::current();
    let _permit = runtime.block_on(BROWSERS.acquire()).map_err(|_| "closed")?;
    let late = format!(
        "the page did not finish loading within {} seconds",
        CAPTURE_TIMEOUT.as_secs()
    );
    let mut browser = Browser::launch(&runtime, executable, html, CAPTURE_TIMEOUT, late)?;
    browser.open_page(width, appearance)?;
    let content_height = browser.load(fragment)?;
    let captured_height = content_height.clamp(1, MAX_CAPTURE_HEIGHT);
    let session = browser.session.clone();
    let mut shot = browser.call(
        "Page.captureScreenshot",
        json!({"format":"png","captureBeyondViewport":true,
            "clip":{"x":0,"y":0,"width":width,"height":captured_height,"scale":1}}),
        Some(&session),
    )?;
    let Value::String(png) = shot["data"].take() else {
        return Err(failure("Page.captureScreenshot returned no image"));
    };
    let mut console = std::mem::take(&mut browser.console);
    if browser.omitted > 0 {
        console.push(json!({"level":"warning",
            "text":format!("{} more console messages were omitted.", browser.omitted)}));
    }
    for (host, address) in browser.proxy.fake_hosts.lock().unwrap().iter() {
        console.push(json!({"level":"warning","text":clip(&format!(
            "DNS returned blocked 198.18.0.0/15 addresses, which may come from Clash or Mihomo fake-IP DNS. Inline the resource, add its host to fake-ip-filter, or switch DNS to redir-host. Affected host: {host} ({address})"
        ))}));
    }
    Ok(Capture {
        content_height,
        captured_height,
        png,
        console,
    })
}

fn failure(reason: &str) -> String {
    format!("Headless Chrome could not render the page: {reason}.")
}

struct Browser {
    /// First, so Chrome is gone before its profile directory is removed.
    tree: Tree,
    input: PipeWriter,
    messages: Receiver<Value>,
    stderr: Arc<Mutex<Vec<u8>>>,
    next_id: u64,
    deadline: Instant,
    late: String,
    /// Chrome's default context can stall Fetch interception during navigation.
    context: String,
    /// The page being driven; its target id is its main frame's id.
    session: String,
    main_frame: String,
    /// The page's HTML, base64.
    body: String,
    loaded: bool,
    console: Vec<Value>,
    omitted: usize,
    proxy: proxy::Proxy,
    _profile: tempfile::TempDir,
}

impl Drop for Browser {
    fn drop(&mut self) {
        // Signals can miss a confined browser (AppArmor in LXC), so ask it to quit first.
        self.post("Browser.close", json!({}), None);
        for _ in 0..200 {
            if !matches!(self.tree.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Browser {
    fn launch(
        runtime: &Handle,
        executable: &Path,
        html: &str,
        timeout: Duration,
        late: String,
    ) -> Result<Self, String> {
        let deadline = Instant::now() + timeout;
        let start = |_: io::Error| failure("the browser could not be started");
        let profile = tempfile::Builder::new()
            .prefix("t3-html-preview-")
            .tempdir()
            .map_err(|_| failure("a temporary directory could not be created"))?;
        let proxy =
            proxy::start(runtime).map_err(|_| failure("the preview proxy could not start"))?;
        let (chrome_reads, input) = io::pipe().map_err(start)?;
        let (output, chrome_writes) = io::pipe().map_err(start)?;
        let mut command = Command::new(executable);
        command.args([
            "--headless=new",
            "--remote-debugging-pipe",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-gpu",
            "--hide-scrollbars",
            "--mute-audio",
            "--block-new-web-contents",
            // Loopback would otherwise skip the proxy.
            "--proxy-bypass-list=<-loopback>",
            // WebRTC would otherwise send UDP, which no proxy carries.
            "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
        ]);
        command.arg(format!("--proxy-server=socks5://127.0.0.1:{}", proxy.port));
        if std::env::var("T3CODE_SERVER_BROWSER_SANDBOX").as_deref() == Ok("0") {
            command.arg("--no-sandbox");
        }
        command.arg(format!("--user-data-dir={}", profile.path().display()));
        let ends = debugging_pipe(&mut command, chrome_reads, chrome_writes).map_err(start)?;
        command
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut tree = Tree::new(&mut command).map_err(start)?;
        // Only Chrome keeps its ends, so its exit closes the pipe.
        drop(ends);
        let stderr = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut source) = tree.child_mut().stderr.take() {
            let tail = stderr.clone();
            std::thread::spawn(move || {
                let mut chunk = [0; 1024];
                while let Ok(count @ 1..) = source.read(&mut chunk) {
                    let mut tail = tail.lock().unwrap();
                    tail.extend_from_slice(&chunk[..count]);
                    let excess = tail.len().saturating_sub(2_048);
                    tail.drain(..excess);
                }
            });
        }
        let mut browser = Self {
            tree,
            input,
            messages: read_messages(output),
            stderr,
            next_id: 0,
            deadline,
            late,
            context: String::new(),
            session: String::new(),
            main_frame: String::new(),
            body: STANDARD.encode(html),
            loaded: false,
            console: Vec::new(),
            omitted: 0,
            proxy,
            _profile: profile,
        };
        let created = browser.call("Target.createBrowserContext", json!({}), None)?;
        browser.context = created["browserContextId"]
            .as_str()
            .ok_or_else(|| failure("Target.createBrowserContext returned no context"))?
            .to_owned();
        Ok(browser)
    }

    /// Opens a page and answers its target id.
    fn open_page(&mut self, width: u64, appearance: &str) -> Result<String, String> {
        let target = self.call(
            "Target.createTarget",
            json!({"url":"about:blank","browserContextId":self.context}),
            None,
        )?;
        let target = target["targetId"]
            .as_str()
            .ok_or_else(|| failure("Target.createTarget returned no target"))?
            .to_owned();
        let session = self.call(
            "Target.attachToTarget",
            json!({"targetId":target,"flatten":true}),
            None,
        )?;
        self.session = session["sessionId"]
            .as_str()
            .ok_or_else(|| failure("Target.attachToTarget returned no session"))?
            .to_owned();
        self.main_frame = target.clone();
        self.console.clear();
        self.omitted = 0;
        let session = self.session.clone();
        for (method, params) in [
            ("Page.enable", json!({})),
            ("Runtime.enable", json!({})),
            ("Log.enable", json!({})),
            (
                "Emulation.setEmulatedMedia",
                json!({"features":[{"name":"prefers-color-scheme","value":appearance}]}),
            ),
            // ICE servers can make the browser resolve names outside the proxy. Runs before page
            // scripts in every frame.
            (
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source":"delete window.RTCPeerConnection; delete window.webkitRTCPeerConnection;",
                    "runImmediately":true}),
            ),
            // Intercept T3's page and all document navigations to keep the main frame on it.
            (
                "Fetch.enable",
                json!({"patterns":[{"urlPattern":format!("{PAGE_ORIGIN}/*")},
                    {"urlPattern":"*","resourceType":"Document"}]}),
            ),
            (
                "Emulation.setDeviceMetricsOverride",
                json!({"width":width,"height":VIEWPORT_HEIGHT,"deviceScaleFactor":1,"mobile":false}),
            ),
        ] {
            self.call(method, params, Some(&session))?;
        }
        Ok(target)
    }

    /// Loads the page and answers its height.
    fn load(&mut self, fragment: &str) -> Result<u64, String> {
        let session = self.session.clone();
        self.loaded = false;
        let navigation = self.call(
            "Page.navigate",
            json!({"url":format!("{PAGE_URL}{fragment}")}),
            Some(&session),
        )?;
        if navigation["errorText"].is_string() {
            return Err(failure("the page could not be opened"));
        }
        while !self.loaded {
            let message = self.receive()?;
            self.event(&message)?;
        }
        self.call(
            "Runtime.evaluate",
            json!({"expression":SETTLE,"awaitPromise":true}),
            Some(&session),
        )?;
        let measured = self.call(
            "Runtime.evaluate",
            json!({"expression":MEASURE,"returnByValue":true}),
            Some(&session),
        )?;
        let height = measured["result"]["value"]
            .as_f64()
            .ok_or_else(|| failure("Runtime.evaluate returned no height"))?;
        Ok(height.max(0.0).ceil() as u64)
    }

    /// Sends a command without waiting for its reply.
    fn post(&mut self, method: &str, params: Value, session: Option<&str>) -> Option<u64> {
        self.next_id += 1;
        let mut message = json!({"id":self.next_id,"method":method,"params":params});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        let mut bytes = message.to_string().into_bytes();
        bytes.push(0);
        self.input.write_all(&bytes).ok().map(|()| self.next_id)
    }

    fn call(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<Value, String> {
        let id = self.post(method, params, session);
        loop {
            // A failed write means Chrome is gone, which `receive` explains.
            let mut message = self.receive()?;
            if id.is_some_and(|id| message["id"] == id) {
                if !message["error"].is_null() {
                    return Err(failure(&format!("{method} failed")));
                }
                return Ok(message["result"].take());
            }
            self.event(&message)?;
        }
    }

    fn receive(&mut self) -> Result<Value, String> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        match self.messages.recv_timeout(left) {
            Ok(message) => Ok(message),
            Err(RecvTimeoutError::Timeout) => Err(failure(&self.late)),
            Err(RecvTimeoutError::Disconnected) => {
                // Let stderr drain to recover the reason.
                std::thread::sleep(Duration::from_millis(100));
                let stderr = String::from_utf8_lossy(&self.stderr.lock().unwrap()).into_owned();
                Err(if stderr.contains("No usable sandbox") {
                    failure(
                        "Chrome's sandbox is unavailable. Run `appz-code browser setup` as root, then try again",
                    )
                } else {
                    failure("the browser exited unexpectedly")
                })
            }
        }
    }

    fn event(&mut self, message: &Value) -> Result<(), String> {
        if message["sessionId"] != self.session.as_str() {
            return Ok(());
        }
        let params = &message["params"];
        match message["method"].as_str() {
            Some("Page.loadEventFired") => self.loaded = true,
            Some("Fetch.requestPaused") => self.answer(params),
            Some(method) => {
                if let Some((level, text)) = console_message(method, params) {
                    if self.console.len() >= MAX_CONSOLE_MESSAGES {
                        self.omitted += 1;
                    } else {
                        let text = clip(&text.replace(PAGE_URL, "page.html"));
                        self.console.push(json!({"level":level,"text":text}));
                    }
                }
            }
            None => {}
        }
        Ok(())
    }

    /// Serves T3's page. Subframes may show other sites covered by Local Network Access; the main
    /// frame stays on the page.
    fn answer(&mut self, paused: &Value) {
        let url = paused["request"]["url"].as_str().unwrap_or("");
        let url = url.split('#').next().unwrap_or("");
        let id = &paused["requestId"];
        let session = self.session.clone();
        let (method, params) = if url == PAGE_URL {
            (
                "Fetch.fulfillRequest",
                json!({"requestId":id,"responseCode":200,
                    "responseHeaders":[{"name":"Content-Type","value":"text/html; charset=utf-8"}],
                    "body":self.body}),
            )
        } else if paused["resourceType"] == "Document"
            && paused["frameId"] != self.main_frame.as_str()
            && !url.starts_with(&format!("{PAGE_ORIGIN}/"))
        {
            ("Fetch.continueRequest", json!({"requestId":id}))
        } else {
            (
                "Fetch.failRequest",
                json!({"requestId":id,"errorReason":"AccessDenied"}),
            )
        };
        self.post(method, params, Some(&session));
    }
}

/// Splits Chrome's NUL-delimited JSON on its own thread, so Chrome never waits to write.
fn read_messages(output: PipeReader) -> Receiver<Value> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut output = BufReader::new(output);
        let mut frame = Vec::new();
        while let Ok(1..) = output.read_until(0, &mut frame) {
            if frame.pop() == Some(0)
                && let Ok(message) = serde_json::from_slice(&frame)
                && send.send(message).is_err()
            {
                break;
            }
            frame.clear();
        }
    });
    receive
}

/// Hands Chrome its ends of the pipe and answers what to keep open until it has started.
#[cfg(windows)]
fn debugging_pipe(
    command: &mut Command,
    reads: PipeReader,
    writes: PipeWriter,
) -> io::Result<(PipeReader, PipeWriter)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    for handle in [reads.as_raw_handle(), writes.as_raw_handle()] {
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    command.arg(format!(
        "--remote-debugging-io-pipes={},{}",
        reads.as_raw_handle() as usize,
        writes.as_raw_handle() as usize
    ));
    Ok((reads, writes))
}

/// Chrome reads commands on descriptor 3 and writes on 4.
#[cfg(unix)]
fn debugging_pipe(
    command: &mut Command,
    reads: PipeReader,
    writes: PipeWriter,
) -> io::Result<[std::os::fd::OwnedFd; 4]> {
    use std::os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    };
    // Copies above the descriptors written below, so neither overwrites the other.
    let raise = |fd: i32| -> io::Result<OwnedFd> {
        let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10) };
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(copy) })
    };
    let ends = (raise(reads.as_raw_fd())?, raise(writes.as_raw_fd())?);
    let (from, to) = (ends.0.as_raw_fd(), ends.1.as_raw_fd());
    // `dup2` is async-signal-safe and clears close-on-exec on the copy.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(from, 3) < 0 || libc::dup2(to, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // The originals stay open until the spawn, so nothing else takes descriptor 3 or 4.
    Ok([reads.into(), writes.into(), ends.0, ends.1])
}

fn console_message(method: &str, params: &Value) -> Option<(&'static str, String)> {
    let text = |value: &Value| value.as_str().unwrap_or("").to_owned();
    match method {
        "Runtime.consoleAPICalled" => {
            let level = match params["type"].as_str()? {
                "log" | "debug" | "dir" | "dirxml" | "table" | "trace" => "log",
                "info" => "info",
                "warning" => "warning",
                "error" | "assert" => "error",
                _ => return None,
            };
            let parts: Vec<String> = params["args"]
                .as_array()?
                .iter()
                .map(|object| match (&object["value"], &object["description"]) {
                    (Value::String(value), _) => value.clone(),
                    (_, Value::String(description)) => description.clone(),
                    (Value::Null, _) => text(&object["type"]),
                    (value, _) => value.to_string(),
                })
                .collect();
            Some((level, parts.join(" ")))
        }
        "Runtime.exceptionThrown" => {
            let details = &params["exceptionDetails"];
            let description = details["exception"]["description"]
                .as_str()
                .or_else(|| details["text"].as_str())?;
            Some(("error", description.to_owned()))
        }
        "Log.entryAdded" => {
            let entry = &params["entry"];
            let level = match entry["level"].as_str()? {
                "error" => "error",
                "warning" => "warning",
                _ => return None,
            };
            let message = match entry["url"].as_str() {
                Some(url) => format!("{} {url}", text(&entry["text"])),
                None => text(&entry["text"]),
            };
            Some((level, message))
        }
        _ => None,
    }
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_CONSOLE_TEXT_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::{TcpListener, UdpSocket},
        path::PathBuf,
    };

    /// `T3_TEST_CHROME` names a chrome-headless-shell.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a headless Chrome"]
    async fn a_real_browser_measures_captures_and_keeps_the_page_local() {
        let executable = PathBuf::from(std::env::var("T3_TEST_CHROME").unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_nonblocking(true).unwrap();
        let origin = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
        let stun = udp.local_addr().unwrap();
        let layout = r#"<style>body{margin:0}div{height:900px}@media(max-width:500px){div{height:1200px}}</style>
<div></div><script>console.log("seen", 7, location.hash); missing();</script>"#;
        let escape = format!(
            r#"<img src="http://{origin}/x.png"><iframe src="http://{origin}/"></iframe>
<script type="speculationrules">{{"prefetch":[{{"source":"list","urls":["http://{origin}/prefetch"]}}]}}</script>
<script>fetch("http://localhost:{port}/").catch(() => console.warn("fetch refused"));
new WebSocket("ws://{origin}/socket");
try {{ const peer = new RTCPeerConnection({{ iceServers: [{{ urls: "stun:{stun}" }}] }});
peer.createDataChannel("x"); peer.createOffer().then((offer) => peer.setLocalDescription(offer));
}} catch {{}}
window.open("http://{origin}/popup"); location.href = "http://{origin}/navigate";</script>"#,
            port = listener.local_addr().unwrap().port()
        );
        let (heights, shot, escaped) = tokio::task::spawn_blocking(move || {
            (
                measure(&executable, layout, &[375, 728], "#a=1"),
                capture(&executable, layout, 728, "#a=1", "dark"),
                capture(&executable, &escape, 728, "", "dark"),
            )
        })
        .await
        .unwrap();
        assert_eq!(heights.unwrap(), [(375, 1200), (728, 900)]);
        let shot = shot.unwrap();
        assert_eq!((shot.content_height, shot.captured_height), (900, 900));
        let png = STANDARD.decode(&shot.png).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        assert_eq!(png[16..20], 728u32.to_be_bytes());
        assert_eq!(png[20..24], 900u32.to_be_bytes());
        let console = Value::Array(shot.console).to_string();
        assert!(console.contains("seen 7 #a=1"), "{console}");
        assert!(console.contains("missing is not defined"), "{console}");
        let console = Value::Array(escaped.unwrap().console).to_string();
        assert!(console.contains("fetch refused"), "{console}");
        assert!(listener.accept().is_err(), "the page reached this machine");
        assert!(udp.recv_from(&mut [0; 64]).is_err(), "the page sent UDP");
    }
}
