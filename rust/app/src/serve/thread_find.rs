//! In-thread find runs Node's own `ProjectionStore` search in a long-lived Node child, so match
//! positions are the ones clients highlight; a native subagent's child work is read there too.
//! Without Node these fail rather than approximating.
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{ChildStdin, Command, Stdio},
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};

// Regenerate the vendored bundle with node rust/app/tests/build_workflow_host.mjs.
const BUNDLE: &[u8] = include_bytes!("thread_find.mjs.zst");

pub(crate) enum Frame {
    Result(Value),
    Done,
    Failed(String),
}

type Sink = Box<dyn Fn(Frame) + Send>;

#[derive(Default)]
struct Pending {
    sinks: HashMap<u64, Sink>,
    stopped: bool,
}

struct Worker {
    stdin: Mutex<ChildStdin>,
    pending: Mutex<Pending>,
}

impl Worker {
    fn send(&self, line: Value) -> std::io::Result<()> {
        let mut stdin = self.stdin.lock().unwrap();
        writeln!(stdin, "{line}")?;
        stdin.flush()
    }

    fn start(dir: &Path) -> Result<Arc<Self>, String> {
        let node = crate::provider_run::binary(Path::new("node"))
            .map_err(|_| "Thread search needs Node.js, which was not found on PATH.")?;
        let script = dir.join("thread-find.mjs");
        let source = zstd::decode_all(BUNDLE).map_err(|error| error.to_string())?;
        std::fs::write(&script, source).map_err(|error| error.to_string())?;
        let mut command = Command::new(node);
        command
            .arg(&script)
            .arg(dir.join("statev2.sqlite"))
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
        let mut child = command
            .spawn()
            .map_err(|error| format!("Thread search could not start Node.js: {error}"))?;
        let stdout = child.stdout.take().expect("piped stdout");
        let worker = Arc::new(Self {
            stdin: Mutex::new(child.stdin.take().expect("piped stdin")),
            pending: Mutex::default(),
        });
        // Weak: dropping the last owner closes stdin, which ends the child.
        let owner = Arc::downgrade(&worker);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(mut reply) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let (Some(id), Some(worker)) = (reply["id"].as_u64(), owner.upgrade()) else {
                    continue;
                };
                let mut pending = worker.pending.lock().unwrap();
                if let Some(frame) = reply.get_mut("frame") {
                    let frame = Frame::Result(frame.take());
                    if let Some(sink) = pending.sinks.get(&id) {
                        sink(frame);
                    }
                } else if let Some(sink) = pending.sinks.remove(&id) {
                    sink(match reply["error"].as_str() {
                        Some(error) => Frame::Failed(error.to_owned()),
                        None => Frame::Done,
                    });
                }
            }
            if let Some(worker) = owner.upgrade() {
                let mut pending = worker.pending.lock().unwrap();
                pending.stopped = true;
                for (_, sink) in pending.sinks.drain() {
                    sink(Frame::Failed(
                        "Thread search stopped. It needs Node.js 22.16 or newer.".into(),
                    ));
                }
            }
            let _ = child.wait();
        });
        Ok(worker)
    }
}

#[derive(Default)]
pub(crate) struct Finder {
    worker: Mutex<Option<Arc<Worker>>>,
    next: std::sync::atomic::AtomicU64,
}

impl Finder {
    /// Frames reach `sink` until `Done` or `Failed`, or the search is dropped.
    pub(crate) fn search(
        &self,
        dir: &Path,
        method: Option<&str>,
        input: &Value,
        sink: impl Fn(Frame) + Send + 'static,
    ) -> Result<Search, String> {
        if let Some(thread) = input["threadId"].as_str() {
            crate::serve::shell::open(dir)
                .map_err(|error| error.to_string())
                .and_then(|db| {
                    crate::legacy_history::ensure_transcript(dir, &db, thread)
                        .map_err(|error| error.to_string())
                })?;
        }
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut slot = self.worker.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|worker| worker.pending.lock().unwrap().stopped)
        {
            *slot = None;
        }
        let worker = match slot.as_ref() {
            Some(worker) => worker.clone(),
            None => slot.insert(Worker::start(dir)?).clone(),
        };
        {
            let mut pending = worker.pending.lock().unwrap();
            if pending.stopped {
                return Err("Thread search stopped. Please retry.".into());
            }
            pending.sinks.insert(id, Box::new(sink));
        }
        let search = Search { id, worker };
        if let Err(error) = search.worker.send(match method {
            Some(method) => json!({"id":id,"method":method,"input":input}),
            None => json!({"id":id,"input":input}),
        }) {
            *slot = None;
            return Err(format!("Thread search stopped: {error}"));
        }
        Ok(search)
    }
}

pub(crate) struct Search {
    id: u64,
    worker: Arc<Worker>,
}

impl Drop for Search {
    fn drop(&mut self) {
        let unfinished = self
            .worker
            .pending
            .lock()
            .unwrap()
            .sinks
            .remove(&self.id)
            .is_some();
        if unfinished {
            let _ = self.worker.send(json!({"id":self.id}));
        }
    }
}

/// The wire form of Node's `OrchestrationV2SearchThreadError`, or for a child work read of its
/// `OrchestrationV2GetNativeChildWorkError`.
pub(super) fn error(method: Option<&str>, input: &Value, message: &str) -> Value {
    let cause = json!({"name":"Error","message":message});
    match method {
        None => json!({"_tag":"OrchestrationV2SearchThreadError","cause":cause}),
        Some(_) => json!({
            "_tag":"OrchestrationV2GetNativeChildWorkError",
            "threadId":input["threadId"],
            "cause":cause
        }),
    }
}
