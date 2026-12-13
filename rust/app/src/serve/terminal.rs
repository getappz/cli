mod history;
mod provider_environment;

use super::diagnostics::process::scan_process_tree;
use crate::workspace_lease::Lease;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsString,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, mpsc},
    time::{Duration, Instant},
};

const MAX_HISTORY: usize = 512 * 1024;
const MAX_EVENTS: usize = 256;
const MAX_SESSIONS: usize = 128;
type Sessions = BTreeMap<Key, Session>;

#[derive(Clone, Debug, Ord, PartialOrd, Eq, PartialEq)]
pub(super) struct Key(String, String);

impl Key {
    fn parse(value: &Value) -> Option<Self> {
        Some(Self(
            text(&value["threadId"])?.to_owned(),
            terminal_id(&value["terminalId"])?.to_owned(),
        ))
    }

    pub(super) fn owner(&self) -> Value {
        json!({"threadId": self.0, "terminalId": self.1})
    }

    fn event(&self, kind: &str) -> Value {
        json!({"type": kind, "threadId": self.0, "terminalId": self.1})
    }

    fn error(&self, kind: &str) -> Value {
        json!({"_tag": kind, "threadId": self.0, "terminalId": self.1})
    }
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn terminal_id(value: &Value) -> Option<&str> {
    text(value).filter(|id| id.encode_utf16().count() <= 128)
}

fn optional<'a, T>(
    value: &'a Value,
    field: &str,
    decode: impl FnOnce(&'a Value) -> Option<T>,
) -> Option<Option<T>> {
    value
        .get(field)
        .map_or(Some(None), |value| decode(value).map(Some))
}

fn dimension(value: &Value, max: u64) -> Option<u16> {
    value
        .as_u64()
        .filter(|n| (1..=max).contains(n))
        .map(|n| n as u16)
}

fn env(value: &Value) -> Option<BTreeMap<String, String>> {
    let entries = value.as_object().filter(|entries| entries.len() <= 128)?;
    entries
        .iter()
        .map(|(key, value)| {
            let mut bytes = key.bytes();
            let first = bytes.next()?;
            let value = value.as_str()?;
            ((first.is_ascii_alphabetic() || first == b'_')
                && key.len() <= 128
                && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                && value.encode_utf16().count() <= 8192
                && !value.contains('\0'))
            .then(|| (key.clone(), value.to_owned()))
        })
        .collect()
}

fn invalid() -> Value {
    Value::Null
}

/// Node leases the worktree, or the folder without one, while a terminal starts. Taken before
/// the session lock: cleanup lists terminals while it holds the lease.
fn lease(input: &Value) -> Option<Lease> {
    let folder = text(&input["worktreePath"]).or_else(|| text(&input["cwd"]))?;
    Some(crate::workspace_lease::acquire(Path::new(folder)))
}

fn stamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[derive(Default)]
struct Buffer {
    history: String,
    history_start: history::Sequence,
    history_dirty: bool,
    closed: bool,
    sequence: u64,
    events: VecDeque<(u64, Value)>,
}

impl Buffer {
    fn history_tail(&self, limit: usize) -> &str {
        let mut state = self.history_start;
        let start = self
            .history
            .ceil_char_boundary(self.history.len().saturating_sub(limit));
        state.advance(&self.history.as_bytes()[..start]);
        let offset = state.ground_offset(&self.history.as_bytes()[start..]);
        &self.history[self.history.ceil_char_boundary(start + offset)..]
    }

    fn add(&mut self, mut event: Value) {
        self.sequence += 1;
        event["sequence"] = json!(self.sequence);
        self.events.push_back((self.sequence, event));
        if self.events.len() > MAX_EVENTS {
            self.events.pop_front();
        }
    }

    fn output(&mut self, key: &Key, data: &str) {
        if self.closed {
            return;
        }
        self.history_dirty = true;
        self.history.push_str(data);
        let start = self
            .history
            .ceil_char_boundary(self.history.len().saturating_sub(MAX_HISTORY));
        if start != 0 {
            self.history_start
                .advance(&self.history.as_bytes()[..start]);
            self.history.drain(..start);
        }
        let mut event = key.event("output");
        event["data"] = json!(data);
        self.add(event);
    }
}

struct Process {
    pid: u32,
    child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    input: mpsc::SyncSender<Vec<u8>>,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

impl Drop for Process {
    fn drop(&mut self) {
        #[cfg(windows)]
        drop(self.job.take());
        #[cfg(unix)]
        if self.child.try_wait().ok().flatten().is_none() {
            // Foreground jobs can have separate groups from the session leader.
            let leader = self.pid as libc::pid_t;
            let mut groups = std::collections::BTreeSet::from([leader]);
            if let Ok(tree) = scan_process_tree(self.pid) {
                for child in tree.processes.iter().filter(|child| child.depth != 0) {
                    let pid = child.raw.pid as libc::pid_t;
                    if unsafe { libc::getsid(pid) } == leader {
                        let group = unsafe { libc::getpgid(pid) };
                        if group > 0 {
                            groups.insert(group);
                        }
                    }
                }
            }
            for group in groups.into_iter().rev() {
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Session {
    cwd: String,
    worktree: Option<String>,
    env: BTreeMap<String, String>,
    stop_on_settle: bool,
    size: PtySize,
    process: Option<Process>,
    buffer: Arc<Mutex<Buffer>>,
    updated: String,
    exit_code: Option<i32>,
    exit_signal: Option<i32>,
    error: Option<String>,
    children: Vec<u32>,
    child_name: Option<String>,
}

impl Session {
    fn summary(&self, key: &Key) -> Value {
        let status = if self.process.is_some() {
            "running"
        } else if self.error.is_some() {
            "error"
        } else {
            "exited"
        };
        static NUMBERED: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
                r"(?i)^term(?:inal)?-([0-9]+)(?:-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})?$",
            )
            .unwrap()
        });
        let label = self.child_name.clone().unwrap_or_else(|| {
            NUMBERED
                .captures(&key.1)
                .map(|parts| format!("Terminal {}", &parts[1]))
                .unwrap_or_else(|| key.1.clone())
        });
        let mut units = 0;
        let label: String = label
            .chars()
            .take_while(|ch| {
                units += ch.len_utf16();
                units <= 128
            })
            .collect();
        json!({
            "threadId": key.0, "terminalId": key.1, "cwd": self.cwd, "worktreePath": self.worktree,
            "status": status, "pid": self.process.as_ref().map(|process| process.pid),
            "exitCode": self.exit_code, "exitSignal": self.exit_signal,
            "hasRunningSubprocess": !self.children.is_empty(),
            "label": label, "updatedAt": self.updated,
        })
    }

    fn snapshot(&self, key: &Key, buffer: &Buffer, max_history: usize) -> Value {
        let mut value = self.summary(key);
        value
            .as_object_mut()
            .unwrap()
            .remove("hasRunningSubprocess");
        value["history"] = json!(buffer.history_tail(max_history));
        value["sequence"] = json!(buffer.sequence);
        value["cols"] = json!(self.size.cols);
        value["rows"] = json!(self.size.rows);
        if let Some(error) = &self.error {
            value["error"] = json!(error);
        }
        value
    }

    fn refresh(&mut self, key: &Key) {
        let Some(status) = self
            .process
            .as_mut()
            .and_then(|process| process.child.try_wait().ok().flatten())
        else {
            return;
        };
        self.process.take();
        self.exit_code = Some(status.exit_code() as i32);
        self.exit_signal = status.signal().and_then(unix_signal);
        self.children.clear();
        self.child_name = None;
        self.updated = stamp();
        let mut event = key.event("exited");
        event["exitCode"] = json!(self.exit_code);
        event["exitSignal"] = json!(self.exit_signal);
        self.buffer.lock().unwrap().add(event);
    }

    fn resize(&mut self, key: &Key, size: PtySize) -> Result<(), Value> {
        if let Some(process) = &self.process
            && self.size != size
        {
            process.master.resize(size).map_err(|error| {
                let mut value = key.error("TerminalResizeError");
                value["terminalPid"] = json!(process.pid);
                value["cols"] = json!(size.cols);
                value["rows"] = json!(size.rows);
                value["cause"] = json!(error.to_string());
                value
            })?;
            self.size = size;
            let mut event = key.event("activity");
            event["label"] = self.summary(key)["label"].clone();
            event["hasRunningSubprocess"] = json!(!self.children.is_empty());
            event["cols"] = json!(size.cols);
            event["rows"] = json!(size.rows);
            self.buffer.lock().unwrap().add(event);
        }
        Ok(())
    }
}

fn unix_signal(name: &str) -> Option<i32> {
    match name {
        "Hangup" => Some(1),
        "Interrupt" => Some(2),
        "Quit" => Some(3),
        "Killed" => Some(9),
        "Terminated" => Some(15),
        _ => None,
    }
}

#[derive(Default)]
struct State {
    sessions: Sessions,
    closed: BTreeSet<Key>,
    stopped: bool,
    last_scan: Option<Instant>,
}

pub(super) struct Manager {
    pub(super) id: String,
    dir: PathBuf,
    state: Mutex<State>,
}

impl Manager {
    pub(super) fn new(dir: &Path) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            dir: dir.to_owned(),
            state: Mutex::default(),
        }
    }

    pub(super) async fn reap(authority: Option<&Arc<super::auth::Authority>>) {
        let Some(authority) = authority else {
            std::future::pending::<()>().await;
            return;
        };
        let mut timer = tokio::time::interval(Duration::from_secs(1));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let authority = authority.clone();
            if tokio::task::spawn_blocking(move || {
                let mut state = authority.terminals.state.lock().unwrap();
                for (key, session) in &mut state.sessions {
                    session.refresh(key);
                    history::flush(
                        &authority.terminals.dir,
                        key,
                        &mut session.buffer.lock().unwrap(),
                    );
                }
            })
            .await
            .is_err()
            {
                return;
            }
        }
    }

    pub(super) fn shutdown(&self) {
        let mut state = self.state.lock().unwrap();
        state.stopped = true;
        for (key, mut session) in std::mem::take(&mut state.sessions) {
            self.close_session(&key, &mut session, false);
        }
    }

    fn inspect(state: &mut State) {
        for (key, session) in &mut state.sessions {
            session.refresh(key);
        }
        if state
            .last_scan
            .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        if !state
            .sessions
            .values()
            .any(|session| session.process.is_some())
        {
            return;
        }
        let Ok(tree) = scan_process_tree(std::process::id()) else {
            return;
        };
        state.last_scan = Some(Instant::now());
        let parents: BTreeMap<_, _> = tree
            .processes
            .iter()
            .map(|process| (process.raw.pid, process.raw.ppid))
            .collect();
        for (key, session) in &mut state.sessions {
            let Some(root) = session.process.as_ref().map(|process| process.pid) else {
                continue;
            };
            let children: Vec<_> = tree
                .processes
                .iter()
                .filter(|process| {
                    process.raw.pid != root && is_descendant(process.raw.pid, root, &parents)
                })
                .collect();
            session.children = children.iter().map(|child| child.raw.pid).collect();
            let label = children.last().map(|child| {
                let name = child.raw.name.as_str();
                if cfg!(windows) && name.to_ascii_lowercase().ends_with(".exe") {
                    name[..name.len() - 4].to_owned()
                } else {
                    name.to_owned()
                }
            });
            if session.child_name != label {
                session.child_name = label;
                session.updated = stamp();
                let mut event = key.event("activity");
                event["label"] = session.summary(key)["label"].clone();
                event["hasRunningSubprocess"] = json!(!session.children.is_empty());
                session.buffer.lock().unwrap().add(event);
            }
        }
    }

    pub(super) fn summaries(&self) -> Vec<Value> {
        let mut state = self.state.lock().unwrap();
        Self::inspect(&mut state);
        let mut sessions: Vec<_> = state.sessions.iter().collect();
        sessions.sort_by(|(_, left), (_, right)| right.updated.cmp(&left.updated));
        sessions
            .into_iter()
            .map(|(key, session)| session.summary(key))
            .collect()
    }

    /// Each running terminal's folder and worktree.
    pub(super) fn running(&self) -> Vec<(String, Option<String>)> {
        let mut state = self.state.lock().unwrap();
        state
            .sessions
            .iter_mut()
            .filter_map(|(key, session)| {
                session.refresh(key);
                session.process.as_ref()?;
                Some((session.cwd.clone(), session.worktree.clone()))
            })
            .collect()
    }

    pub(super) fn owners(&self) -> BTreeMap<u32, Key> {
        let mut state = self.state.lock().unwrap();
        Self::inspect(&mut state);
        state
            .sessions
            .iter()
            .filter_map(|(key, session)| {
                Some((key, session.process.as_ref()?.pid, &session.children))
            })
            .flat_map(|(key, pid, children)| {
                std::iter::once(pid)
                    .chain(children.iter().copied())
                    .map(|pid| (pid, key.clone()))
            })
            .collect()
    }

    fn close_session(&self, key: &Key, session: &mut Session, delete_history: bool) {
        session.process.take();
        let mut buffer = session.buffer.lock().unwrap();
        buffer.closed = true;
        if !delete_history {
            history::flush(&self.dir, key, &mut buffer);
        }
        buffer.add(key.event("closed"));
    }

    pub(super) fn close_on_settle(&self, thread: &str) {
        let mut state = self.state.lock().unwrap();
        state.last_scan = None;
        Self::inspect(&mut state);
        let scan_succeeded = state.last_scan.is_some();
        let State {
            sessions, closed, ..
        } = &mut *state;
        sessions.retain(|key, session| {
            if key.0 == thread
                && (session.stop_on_settle
                    || (scan_succeeded && session.process.is_some() && session.children.is_empty()))
            {
                self.close_session(key, session, false);
                closed.insert(key.clone());
                return false;
            }
            true
        });
    }

    /// A launch inside the thread's worktree carries it, and one whose folder is gone tries again
    /// once the worktree is back.
    fn recovering<T>(
        &self,
        input: &Value,
        attempt: impl Fn(&Value) -> Result<T, Value>,
    ) -> Result<T, Value> {
        let Some(launch) = crate::provider_jobs::terminal_launch(&self.dir, input) else {
            return attempt(input);
        };
        attempt(&launch).or_else(|error| {
            if error["_tag"] == "TerminalCwdNotFoundError"
                && crate::provider_jobs::recreate_for_terminal(&self.dir, &launch)
            {
                attempt(&launch)
            } else {
                Err(error)
            }
        })
    }

    pub(super) fn rpc(&self, method: &str, input: &Value) -> Result<Value, Value> {
        if method != "terminal.open" {
            return self.apply(method, input);
        }
        self.recovering(input, |input| self.apply(method, input))
    }

    fn apply(&self, method: &str, input: &Value) -> Result<Value, Value> {
        if method == "terminal.close" {
            let thread = text(&input["threadId"]).ok_or_else(invalid)?;
            let terminal = optional(input, "terminalId", terminal_id).ok_or_else(invalid)?;
            let delete_history = optional(input, "deleteHistory", Value::as_bool)
                .ok_or_else(invalid)?
                .unwrap_or(false);
            let mut state = self.state.lock().unwrap();
            let State {
                sessions, closed, ..
            } = &mut *state;
            if let Some(id) = terminal {
                closed.insert(Key(thread.into(), id.into()));
            }
            sessions.retain(|key, session| {
                if key.0 != thread || terminal.is_some_and(|id| key.1 != id) {
                    return true;
                }
                self.close_session(key, session, delete_history);
                closed.insert(key.clone());
                false
            });
            if delete_history {
                history::delete(&self.dir, thread, terminal);
            }
            return Ok(Value::Null);
        }
        let key = Key::parse(input).ok_or_else(invalid)?;
        let _lease = (method == "terminal.open").then(|| lease(input)).flatten();
        let mut state = self.state.lock().unwrap();
        if method == "terminal.open" {
            self.open(&mut state, &key, input)?;
            let session = &state.sessions[&key];
            return Ok(session.snapshot(&key, &session.buffer.lock().unwrap(), MAX_HISTORY));
        }
        let session = state.sessions.get_mut(&key);
        if method == "terminal.resize" {
            let cols = dimension(&input["cols"], 1000).ok_or_else(invalid)?;
            let rows = dimension(&input["rows"], 500).ok_or_else(invalid)?;
            if let Some(session) = session {
                session.refresh(&key);
                session.resize(
                    &key,
                    PtySize {
                        cols,
                        rows,
                        ..session.size
                    },
                )?;
            }
            return Ok(Value::Null);
        }
        let session = session.ok_or_else(|| key.error("TerminalSessionLookupError"))?;
        session.refresh(&key);
        if method == "terminal.clear" {
            let mut buffer = session.buffer.lock().unwrap();
            buffer.history.clear();
            buffer.history_start = history::Sequence::default();
            buffer.history_dirty = true;
            history::flush(&self.dir, &key, &mut buffer);
            buffer.add(key.event("cleared"));
            return Ok(Value::Null);
        }
        let data = input["data"]
            .as_str()
            .filter(|data| data.encode_utf16().count() <= 65_536)
            .ok_or_else(invalid)?;
        let binary = optional(input, "binary", Value::as_bool)
            .ok_or_else(invalid)?
            .unwrap_or(false);
        let process = session
            .process
            .as_ref()
            .ok_or_else(|| key.error("TerminalNotRunningError"))?;
        let pid = process.pid;
        let expected = optional(input, "expectedPid", |value| {
            value
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 0)
        })
        .ok_or_else(invalid)?;
        if expected.is_some_and(|expected| expected != pid) {
            return Err(json!({"_tag": "TerminalProcessChangedError"}));
        }
        let data = if binary {
            data.encode_utf16().map(|unit| unit as u8).collect()
        } else {
            data.as_bytes().to_vec()
        };
        if !data.is_empty() {
            process.input.try_send(data).map_err(|error| {
                let mut value = key.error("TerminalWriteError");
                value["terminalPid"] = json!(pid);
                value["cause"] = json!(match error {
                    mpsc::TrySendError::Full(_) => "Terminal input queue is full.",
                    mpsc::TrySendError::Disconnected(_) => "Terminal input is closed.",
                });
                value
            })?;
        }
        Ok(Value::Null)
    }

    fn open(&self, state: &mut State, key: &Key, input: &Value) -> Result<(), Value> {
        let cwd = text(&input["cwd"]).ok_or_else(invalid)?;
        let worktree = optional(input, "worktreePath", |value| {
            if value.is_null() {
                Some(None)
            } else {
                text(value).map(|text| Some(text.to_owned()))
            }
        })
        .ok_or_else(invalid)?;
        let cols = optional(input, "cols", |value| dimension(value, 1000)).ok_or_else(invalid)?;
        let rows = optional(input, "rows", |value| dimension(value, 500)).ok_or_else(invalid)?;
        let mut env = optional(input, "env", env)
            .ok_or_else(invalid)?
            .unwrap_or_default();
        let stop_on_settle = optional(input, "stopOnSettle", Value::as_bool).ok_or_else(invalid)?;
        if let Some(instance) = optional(input, "providerInstanceId", text).ok_or_else(invalid)? {
            provider_environment::resolve(&self.dir, instance, &mut env)?;
        }
        let path = Path::new(cwd);
        match path.metadata() {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(json!({"_tag": "TerminalCwdNotDirectoryError", "cwd": cwd})),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(json!({"_tag": "TerminalCwdNotFoundError", "cwd": cwd}));
            }
            Err(error) => {
                return Err(
                    json!({"_tag": "TerminalCwdStatError", "cwd": cwd, "cause":error.to_string()}),
                );
            }
        }
        if state.stopped {
            return Err(invalid());
        }
        if state.sessions.len() >= MAX_SESSIONS && !state.sessions.contains_key(key) {
            let State {
                sessions, closed, ..
            } = state;
            sessions.retain(|key, session| {
                session.refresh(key);
                if session.process.is_some() {
                    return true;
                }
                self.close_session(key, session, false);
                closed.insert(key.clone());
                false
            });
            if state.sessions.len() >= MAX_SESSIONS {
                return Err(invalid());
            }
        }
        let existing = state.sessions.get_mut(key);
        let size = PtySize {
            cols: cols
                .or_else(|| existing.as_ref().map(|session| session.size.cols))
                .unwrap_or(120),
            rows: rows
                .or_else(|| existing.as_ref().map(|session| session.size.rows))
                .unwrap_or(30),
            pixel_width: 0,
            pixel_height: 0,
        };
        let worktree = worktree.unwrap_or_else(|| {
            existing
                .as_ref()
                .and_then(|session| session.worktree.clone())
        });
        let mut sequence = 0;
        let mut reset_history = false;
        let mut stop_on_settle = stop_on_settle;
        if let Some(session) = existing {
            session.stop_on_settle = stop_on_settle.unwrap_or(session.stop_on_settle);
            stop_on_settle = Some(session.stop_on_settle);
            session.refresh(key);
            if session.process.is_some()
                && session.cwd == cwd
                && session.worktree == worktree
                && session.env == env
            {
                return session.resize(key, size);
            }
            session.process.take();
            let mut buffer = session.buffer.lock().unwrap();
            buffer.closed = true;
            sequence = buffer.sequence + 1;
            reset_history = true;
        }

        let mut session = Session {
            cwd: cwd.to_owned(),
            worktree,
            env,
            stop_on_settle: stop_on_settle.unwrap_or(false),
            size,
            process: None,
            buffer: Arc::new(Mutex::new(Buffer {
                sequence,
                history: if reset_history {
                    String::new()
                } else {
                    history::read(&self.dir, key)?
                },
                history_dirty: reset_history,
                ..Buffer::default()
            })),
            updated: stamp(),
            exit_code: None,
            exit_signal: None,
            error: None,
            children: Vec::new(),
            child_name: None,
        };
        history::flush(&self.dir, key, &mut session.buffer.lock().unwrap());
        match spawn(key, &session) {
            Ok(process) => session.process = Some(process),
            Err(error) => session.error = Some(error),
        }
        state.last_scan = None;
        state.closed.remove(key);
        state.sessions.insert(key.clone(), session);
        Ok(())
    }

    pub(super) fn subscribe(&self, method: &str, input: &Value) -> Result<Output, Value> {
        if method != "terminal.attach" {
            return self.watch(method, input);
        }
        self.recovering(input, |input| self.watch(method, input))
    }

    fn watch(&self, method: &str, input: &Value) -> Result<Output, Value> {
        let key = Key::parse(input).ok_or_else(invalid)?;
        optional(input, "supportsSnapshotSequenceState", Value::as_bool).ok_or_else(invalid)?;
        let max_history = optional(input, "maxHistoryBytes", Value::as_u64)
            .ok_or_else(invalid)?
            .unwrap_or(MAX_HISTORY as u64)
            .min(MAX_HISTORY as u64) as usize;
        // An attach that names a folder may start a shell in it.
        let _lease = (method == "terminal.attach" && !input["cwd"].is_null())
            .then(|| lease(input))
            .flatten();
        let mut state = self.state.lock().unwrap();
        if method == "terminal.attach" {
            let resume = optional(input, "resume", Value::as_bool)
                .ok_or_else(invalid)?
                .unwrap_or(false);
            let restart = optional(input, "restartIfNotRunning", Value::as_bool)
                .ok_or_else(invalid)?
                .unwrap_or(false);
            let cwd = optional(input, "cwd", text).ok_or_else(invalid)?;
            let stop_on_settle =
                optional(input, "stopOnSettle", Value::as_bool).ok_or_else(invalid)?;
            optional(input, "providerInstanceId", text).ok_or_else(invalid)?;
            optional(input, "env", env).ok_or_else(invalid)?;
            let cols =
                optional(input, "cols", |value| dimension(value, 1000)).ok_or_else(invalid)?;
            let rows =
                optional(input, "rows", |value| dimension(value, 500)).ok_or_else(invalid)?;
            if resume && state.closed.contains(&key) {
                return Ok(Output {
                    initial: Some(key.event("closed")),
                    key,
                    buffer: Arc::default(),
                    sequence: 0,
                    max_history,
                });
            }
            let should_open = if let Some(session) = state.sessions.get_mut(&key) {
                session.refresh(&key);
                let should_open = !resume && restart && cwd.is_some() && session.process.is_none();
                if !should_open {
                    if !resume && let Some(value) = stop_on_settle {
                        session.stop_on_settle = value;
                    }
                    session.resize(
                        &key,
                        PtySize {
                            cols: cols.unwrap_or(session.size.cols),
                            rows: rows.unwrap_or(session.size.rows),
                            ..session.size
                        },
                    )?;
                }
                should_open
            } else {
                cwd.is_some()
            };
            if should_open {
                self.open(&mut state, &key, input)?;
            }
        }
        let session = state
            .sessions
            .get_mut(&key)
            .ok_or_else(|| key.error("TerminalSessionLookupError"))?;
        session.refresh(&key);
        let buffer = session.buffer.lock().unwrap();
        let initial =
            json!({"type":"snapshot","snapshot":session.snapshot(&key, &buffer, max_history)});
        Ok(Output {
            key,
            buffer: session.buffer.clone(),
            sequence: buffer.sequence,
            max_history,
            initial: Some(initial),
        })
    }

    pub(super) fn output(&self, stream: &mut Output) -> Vec<Value> {
        if let Some(initial) = stream.initial.take() {
            return vec![initial];
        }
        let mut state = self.state.lock().unwrap();
        if let Some(session) = state.sessions.get_mut(&stream.key) {
            session.refresh(&stream.key);
            if !Arc::ptr_eq(&session.buffer, &stream.buffer) {
                stream.buffer = session.buffer.clone();
                let buffer = stream.buffer.lock().unwrap();
                stream.sequence = buffer.sequence;
                let mut restarted = stream.key.event("restarted");
                restarted["snapshot"] = session.snapshot(&stream.key, &buffer, stream.max_history);
                restarted["sequence"] = json!(buffer.sequence);
                return vec![restarted];
            }
        }
        let buffer = stream.buffer.lock().unwrap();
        if buffer
            .events
            .front()
            .is_some_and(|(sequence, _)| *sequence > stream.sequence + 1)
            && let Some(session) = state.sessions.get(&stream.key)
        {
            stream.sequence = buffer.sequence;
            return vec![
                json!({"type":"snapshot","snapshot":session.snapshot(&stream.key, &buffer, stream.max_history)}),
            ];
        }
        let mut events = Vec::new();
        let mut last_sent = stream.sequence;
        for (sequence, event) in buffer
            .events
            .iter()
            .filter(|(sequence, _)| *sequence > stream.sequence)
            .take(8)
        {
            events.push(event.clone());
            last_sent = *sequence;
        }
        stream.sequence = last_sent;
        events
    }
}

pub(super) struct Output {
    key: Key,
    buffer: Arc<Mutex<Buffer>>,
    sequence: u64,
    max_history: usize,
    initial: Option<Value>,
}

fn is_descendant(mut pid: u32, root: u32, parents: &BTreeMap<u32, u32>) -> bool {
    for _ in 0..parents.len() {
        let Some(&parent) = parents.get(&pid) else {
            break;
        };
        if parent == root {
            return true;
        }
        if parent == pid {
            break;
        }
        pid = parent;
    }
    false
}

fn shell_candidates(env: &BTreeMap<String, String>) -> Vec<OsString> {
    let configured = env
        .get("T3CODE_TERMINAL_SHELL")
        .map(OsString::from)
        .or_else(|| std::env::var_os("T3CODE_TERMINAL_SHELL"));
    let mut shells: Vec<_> = configured
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect();
    if cfg!(windows) {
        let root =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()));
        shells.extend([
            "pwsh.exe".into(),
            root.join("System32/WindowsPowerShell/v1.0/powershell.exe")
                .into_os_string(),
            "powershell.exe".into(),
            std::env::var_os("ComSpec")
                .unwrap_or_else(|| root.join("System32/cmd.exe").into_os_string()),
            "cmd.exe".into(),
        ]);
    } else {
        shells.extend(std::env::var_os("SHELL").filter(|shell| !shell.is_empty()));
        shells.extend(["/bin/zsh".into(), "/bin/bash".into(), "/bin/sh".into()]);
    }
    shells
}

fn spawn(key: &Key, session: &Session) -> Result<Process, String> {
    let pair = native_pty_system()
        .openpty(session.size)
        .map_err(|error| error.to_string())?;
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|error| error.to_string())?;
    let mut writer = pair
        .master
        .take_writer()
        .map_err(|error| error.to_string())?;
    let (input, writes) = mpsc::sync_channel::<Vec<u8>>(16);
    std::thread::Builder::new()
        .name("terminal-input".into())
        .spawn(move || {
            for data in writes {
                if writer.write_all(&data).is_err() {
                    break;
                }
            }
        })
        .map_err(|error| error.to_string())?;
    let output_key = key.clone();
    let buffer = session.buffer.clone();
    let cursor_reply = cfg!(windows).then(|| input.clone());
    std::thread::Builder::new()
        .name("terminal-output".into())
        .spawn(move || read_output(reader, output_key, buffer, cursor_reply))
        .map_err(|error| error.to_string())?;
    let mut errors = Vec::new();
    for shell in shell_candidates(&session.env) {
        let mut command = CommandBuilder::new(&shell);
        command.cwd(&session.cwd);
        let name = Path::new(&shell)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        match name.as_str() {
            "pwsh.exe" | "powershell.exe" if cfg!(windows) => command.args([
                "-NoLogo",
                "-NoExit",
                "-Command",
                "[Console]::OutputEncoding = $OutputEncoding = [System.Text.UTF8Encoding]::new()",
            ]),
            "zsh" if cfg!(unix) => command.args(["-o", "nopromptsp"]),
            "bash" if cfg!(target_os = "macos") => command.arg("-l"),
            "bash" | "bash.exe" if cfg!(windows) => command.args(["--login", "-i"]),
            _ => {}
        }
        for (key, _) in std::env::vars_os() {
            let upper = key.to_string_lossy().to_ascii_uppercase();
            if upper.starts_with("T3CODE_")
                || upper.starts_with("VITE_")
                || matches!(
                    upper.as_str(),
                    "PORT"
                        | "ELECTRON_RENDERER_PORT"
                        | "ELECTRON_RUN_AS_NODE"
                        | "TMUX"
                        | "TMUX_PANE"
                        | "STY"
                        | "WINDOW"
                        | "ZELLIJ"
                        | "ZELLIJ_SESSION_NAME"
                        | "ZELLIJ_PANE_ID"
                )
            {
                command.env_remove(key);
            }
        }
        command.env("TERM", "xterm-256color");
        command.env("TERM_PROGRAM", "t3code");
        command.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        if std::env::var_os("COLORTERM").is_none_or(|value| value.is_empty()) {
            command.env("COLORTERM", "truecolor");
        }
        for (name, value) in &session.env {
            command.env(name, value);
        }
        command.env("T3CODE_THREAD_ID", &key.0);
        let mut child = match pair.slave.spawn_command(command) {
            Ok(child) => child,
            Err(error) => {
                errors.push(format!("{}: {error}", shell.to_string_lossy()));
                continue;
            }
        };
        let pid = child.process_id().unwrap_or_default();
        #[cfg(windows)]
        let job = match crate::provider_run::windows::own_process(
            child.as_raw_handle().unwrap_or_default(),
        ) {
            Ok(job) => Some(job),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.to_string());
            }
        };
        drop(pair.slave);
        let process = Process {
            pid,
            child,
            master: pair.master,
            input,
            #[cfg(windows)]
            job,
        };
        return Ok(process);
    }
    Err(format!(
        "Failed to start terminal shell. {}",
        errors.join("; ")
    ))
}

fn read_output(
    mut reader: Box<dyn Read + Send>,
    key: Key,
    buffer: Arc<Mutex<Buffer>>,
    mut cursor_reply: Option<mpsc::SyncSender<Vec<u8>>>,
) {
    let mut bytes = [0; 8192];
    let mut pending = Vec::new();
    while let Ok(size @ 1..) = reader.read(&mut bytes) {
        pending.extend_from_slice(&bytes[..size]);
        if let Some(reply) = &cursor_reply {
            // ConPTY inherits the cursor and blocks the shell until this startup query is answered.
            const CURSOR_QUERY: &[u8] = b"\x1b[6n";
            if pending.len() < CURSOR_QUERY.len() && CURSOR_QUERY.starts_with(&pending) {
                continue;
            }
            if pending.starts_with(CURSOR_QUERY) {
                let _ = reply.try_send(b"\x1b[1;1R".to_vec());
                pending.drain(..CURSOR_QUERY.len());
            }
            cursor_reply = None;
        }
        let mut start = 0;
        let mut output = String::new();
        while start < pending.len() {
            match std::str::from_utf8(&pending[start..]) {
                Ok(text) => {
                    output.push_str(text);
                    start = pending.len();
                }
                Err(error) => {
                    let end = start + error.valid_up_to();
                    output.push_str(std::str::from_utf8(&pending[start..end]).unwrap());
                    start = end;
                    match error.error_len() {
                        Some(length) => {
                            output.push('\u{fffd}');
                            start += length;
                        }
                        None => break,
                    }
                }
            }
        }
        pending.drain(..start);
        if !output.is_empty() {
            buffer.lock().unwrap().output(&key, &output);
        }
    }
    if !pending.is_empty() {
        buffer.lock().unwrap().output(&key, "\u{fffd}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leased_folder_holds_off_a_new_terminal() {
        let temp = tempfile::tempdir().unwrap();
        let tree = temp.path().join("tree");
        std::fs::create_dir_all(tree.join("nested")).unwrap();
        let manager = Manager::new(temp.path());
        // The worktree names the lease, wherever inside it the shell starts.
        let input = json!({"threadId":"t", "terminalId":"term-1",
            "cwd": tree.join("nested"), "worktreePath": tree});
        for method in ["terminal.open", "terminal.attach"] {
            let lease = crate::workspace_lease::acquire(&tree);
            let (done, wait) = mpsc::channel();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let result = if method == "terminal.open" {
                        manager.rpc(method, &input).map(|_| ())
                    } else {
                        manager.subscribe(method, &input).map(|_| ())
                    };
                    done.send(result).unwrap();
                });
                assert!(
                    wait.recv_timeout(Duration::from_millis(300)).is_err(),
                    "{method}"
                );
                // Cleanup lists terminals while it holds the lease.
                assert!(manager.running().is_empty(), "{method}");
                drop(lease);
                wait.recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
            });
            let folders = (
                tree.join("nested").display().to_string(),
                Some(tree.display().to_string()),
            );
            assert_eq!(manager.running(), [folders], "{method}");
            manager
                .rpc("terminal.close", &json!({"threadId":"t"}))
                .unwrap();
            assert!(manager.running().is_empty(), "{method}");
        }
        manager.shutdown();
    }

    #[test]
    fn a_terminal_on_a_removed_worktree_brings_it_back() {
        for method in ["terminal.open", "terminal.attach"] {
            let f = crate::provider_jobs::removed_worktree(Some("echo ran > setup-ran"));
            let manager = Manager::new(&f.dir);
            let input = json!({"threadId":"t", "terminalId":"term-1", "cwd": f.tree});
            let result = if method == "terminal.open" {
                manager.rpc(method, &input).map(|_| ())
            } else {
                manager.subscribe(method, &input).map(|_| ())
            };
            result.unwrap();
            assert!(f.tree.join(".git").is_file(), "{method}");
            // Setup belongs to the next turn, which finds it still owed.
            assert!(!f.tree.join("setup-ran").exists(), "{method}");
            assert!(f.dir.join("pending-worktree-setup").exists(), "{method}");
            // The thread's worktree names the lease and the session.
            assert_eq!(manager.running()[0].1.as_deref(), f.tree.to_str(), "{method}");
            manager.shutdown();
        }
    }

    #[test]
    fn a_folder_removed_under_the_lease_gets_no_terminal() {
        let temp = tempfile::tempdir().unwrap();
        let tree = temp.path().join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        let manager = Manager::new(temp.path());
        let input = json!({"threadId":"t", "terminalId":"term-1", "cwd": tree});
        let lease = crate::workspace_lease::acquire(&tree);
        std::thread::scope(|scope| {
            let opening = scope.spawn(|| manager.rpc("terminal.open", &input));
            std::thread::sleep(Duration::from_millis(100));
            std::fs::remove_dir(&tree).unwrap();
            drop(lease);
            assert_eq!(
                opening.join().unwrap().unwrap_err()["_tag"],
                "TerminalCwdNotFoundError"
            );
        });
    }
}
