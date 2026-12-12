//! A connection to an Agent Client Protocol (ACP) agent: newline-delimited JSON-RPC 2.0 over the
//! agent's standard streams, as Node's `effect-acp` client and Ferrum's
//! `local_services/provider_turns/acp.rs` (MIT) speak it. The agent runs in a [`Tree`], so
//! dropping the connection stops it and every process it started.
//!
//! Requests block until their answer, a deadline, or the agent's exit; what the agent sends
//! meanwhile (its notifications and its own requests) goes to the caller's handler in order.
pub(super) mod turn;

use super::Tree;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    process::{ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

/// The largest message an agent may send (16 MiB).
const MESSAGE_LIMIT: usize = 16 * 1024 * 1024;
/// The JSON-RPC error for a method the client does not offer.
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
/// The notification a forwarded line of the agent's output arrives as.
pub(crate) const OUTPUT: &str = "_t3/output";
/// The notification a forwarded line of the agent's standard error arrives as.
pub(crate) const ERROR_OUTPUT: &str = "_t3/stderr";

/// `initialize`'s parameters as Node's ACP client sends them: protocol version 2 with the
/// version 1 names alongside, and no file system or terminal for the agent.
pub(crate) fn initialize_params(client: &str) -> Value {
    let info = json!({"name":client,"version":"0.0.0"});
    json!({
        "protocolVersion":2,
        "capabilities":{},
        "clientCapabilities":{
            "fs":{"readTextFile":false,"writeTextFile":false},
            "terminal":false,
            "session":{"compaction":{},"notices":{}},
        },
        "info":info,
        "clientInfo":info,
    })
}

/// One line the agent wrote, at most [`MESSAGE_LIMIT`] long; none once its stream ends or a line
/// is longer.
pub(super) fn read_line(reader: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    match reader
        .take(MESSAGE_LIMIT as u64 + 1)
        .read_until(b'\n', &mut line)
    {
        Ok(0) | Err(_) => None,
        Ok(_) if line.len() > MESSAGE_LIMIT => None,
        Ok(_) => Some(line),
    }
}

/// A forwarded line as the notification `method`.
fn output_line(method: &str, line: &[u8]) -> Value {
    let text = String::from_utf8_lossy(line);
    json!({"jsonrpc":"2.0","method":method,"params":{"line":text.trim_end_matches(['\r', '\n'])}})
}

/// Why a request got no answer.
#[derive(Debug, PartialEq)]
pub(crate) enum Failure {
    /// The agent answered with a JSON-RPC error.
    Error(Value),
    /// The deadline passed first.
    TimedOut,
    /// The agent closed its output or could not be written to.
    Closed,
    /// The handler stopped the request.
    Stopped(String),
}

/// A message the agent sent while the client waited.
pub(crate) enum Incoming {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
}

pub(crate) struct Connection {
    /// Held so that dropping the connection stops the agent.
    _tree: Tree,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    next_id: u64,
}

impl Connection {
    /// Starts `command` with piped streams. The agent's standard error is read and dropped.
    pub(crate) fn start(command: &mut Command) -> io::Result<Self> {
        Self::start_with(command, false)
    }

    /// [`Self::start`]; with `forward_output`, each line of the agent's output that is not a
    /// JSON-RPC message, and each line of its standard error, reaches the handler as an
    /// [`OUTPUT`] or [`ERROR_OUTPUT`] notification whose `line` is the text.
    pub(crate) fn start_with(command: &mut Command, forward_output: bool) -> io::Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut tree = Tree::new(command)?;
        let child = tree.child_mut();
        let (Some(stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("ACP agent streams unavailable"));
        };
        let (send, messages) = mpsc::channel();
        if forward_output {
            let send = send.clone();
            // fire-and-forget: ends when the agent closes its standard error.
            thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                while let Some(line) = read_line(&mut reader) {
                    if send.send(output_line(ERROR_OUTPUT, &line)).is_err() {
                        break;
                    }
                }
            });
        } else {
            // fire-and-forget: ends when the agent closes its standard error.
            thread::spawn(move || io::copy(&mut stderr, &mut io::sink()));
        }
        // fire-and-forget: ends when the agent closes its output or the connection is dropped.
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Some(line) = read_line(&mut reader) {
                // Anything that is not a JSON-RPC object, such as a log line, is skipped unless
                // the caller asked for it.
                let message = match serde_json::from_slice(&line) {
                    Ok(message @ Value::Object(_)) => message,
                    _ if forward_output => output_line(OUTPUT, &line),
                    _ => continue,
                };
                if send.send(message).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            _tree: tree,
            stdin,
            messages,
            next_id: 0,
        })
    }

    pub(super) fn write(&mut self, message: &Value) -> Result<(), Failure> {
        let mut line = serde_json::to_vec(message).map_err(|_| Failure::Closed)?;
        line.push(b'\n');
        self.stdin
            .write_all(&line)
            .and_then(|()| self.stdin.flush())
            .map_err(|_| Failure::Closed)
    }

    /// Answers one of the agent's requests.
    pub(crate) fn respond(
        &mut self,
        id: Value,
        result: Result<Value, Value>,
    ) -> Result<(), Failure> {
        self.write(&match result {
            Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error}),
        })
    }

    /// Answers a request the client does not offer.
    pub(crate) fn decline(&mut self, id: Value) -> Result<(), Failure> {
        self.respond(
            id,
            Err(json!({"code":METHOD_NOT_FOUND,"message":"Method not found"})),
        )
    }

    /// Sends `method` and waits for its answer until `deadline`, handing everything else the
    /// agent sends to `handle`, which may answer the agent through the connection it is given.
    pub(crate) fn request(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
        handle: impl FnMut(&mut Self, Incoming) -> Result<(), Failure>,
    ) -> Result<Value, Failure> {
        self.request_while(method, params, deadline, || true, handle)
    }

    /// [`Self::request`] that also gives up, as [`Failure::Stopped`], once `active` is false.
    pub(crate) fn request_while(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
        active: impl Fn() -> bool,
        handle: impl FnMut(&mut Self, Incoming) -> Result<(), Failure>,
    ) -> Result<Value, Failure> {
        let id = self.send(method, params)?;
        self.wait_for(id, deadline, active, handle)
    }

    /// Sends a request without waiting; [`Self::wait_for`] takes its answer, now or after the
    /// caller gave up on it.
    pub(crate) fn send(&mut self, method: &str, params: Value) -> Result<u64, Failure> {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        Ok(id)
    }

    /// Sends a notification, which has no answer.
    pub(crate) fn notify(&mut self, method: &str, params: Value) -> Result<(), Failure> {
        self.write(&json!({"jsonrpc":"2.0","method":method,"params":params}))
    }

    pub(super) fn receive(
        &self,
        deadline: Instant,
        active: impl Fn() -> bool,
    ) -> Result<Value, Failure> {
        loop {
            if !active() {
                return Err(Failure::Stopped("canceled".into()));
            }
            let wait = deadline.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                return Err(Failure::TimedOut);
            }
            match self
                .messages
                .recv_timeout(wait.min(Duration::from_millis(100)))
            {
                Ok(message) => return Ok(message),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(Failure::Closed),
            }
        }
    }

    /// Waits for the answer to request `id` like [`Self::request_while`].
    pub(crate) fn wait_for(
        &mut self,
        id: u64,
        deadline: Instant,
        active: impl Fn() -> bool,
        mut handle: impl FnMut(&mut Self, Incoming) -> Result<(), Failure>,
    ) -> Result<Value, Failure> {
        loop {
            let mut message = self.receive(deadline, &active)?;
            let method = message["method"].as_str().map(str::to_owned);
            let params = message
                .get_mut("params")
                .map(Value::take)
                .unwrap_or(Value::Null);
            match (method, message.get_mut("id").map(Value::take)) {
                (Some(method), Some(id)) => handle(self, Incoming::Request { id, method, params })?,
                (Some(method), None) => handle(self, Incoming::Notification { method, params })?,
                (None, Some(answered)) if answered == id => {
                    return match message.get_mut("error").map(Value::take) {
                        Some(error) => Err(Failure::Error(error)),
                        None => Ok(message
                            .get_mut("result")
                            .map(Value::take)
                            .unwrap_or(Value::Null)),
                    };
                }
                // An answer to an earlier request that was given up on.
                (None, _) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shell agent that answers its first request and then exits.
    #[test]
    fn requests_get_their_answers_and_hand_over_everything_else() {
        let script = r#"read line; echo 'not json'; echo '{"jsonrpc":"2.0","method":"note","params":{"n":1}}'; echo '{"jsonrpc":"2.0","id":7,"method":"ask","params":{}}'; read answer; echo "$answer" >&2; echo '{"jsonrpc":"2.0","id":1,"result":{"ok":true}}'; read line; echo '{"jsonrpc":"2.0","id":2,"error":{"code":-1,"message":"no"}}'"#;
        let mut command = if cfg!(windows) {
            let Ok(bash) = which_bash() else { return };
            let mut command = Command::new(bash);
            command.args(["-c", script]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            command
        };
        let mut connection = Connection::start(&mut command).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = Vec::new();
        let result = connection
            .request("first", json!({}), deadline, |connection, incoming| {
                match incoming {
                    Incoming::Notification { method, params } => seen.push((method, params)),
                    Incoming::Request { id, method, .. } => {
                        assert_eq!(method, "ask");
                        connection.decline(id)?;
                    }
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(result, json!({"ok":true}));
        assert_eq!(seen, [("note".to_owned(), json!({"n":1}))]);
        let error = connection.request("second", json!({}), deadline, |_, _| Ok(()));
        assert_eq!(
            error,
            Err(Failure::Error(json!({"code":-1,"message":"no"})))
        );
        assert_eq!(
            connection.request("third", json!({}), deadline, |_, _| Ok(())),
            Err(Failure::Closed)
        );
    }

    #[cfg(windows)]
    fn which_bash() -> Result<std::path::PathBuf, ()> {
        let git = std::path::Path::new(r"C:\Program Files\Git\bin\bash.exe");
        git.exists().then(|| git.to_owned()).ok_or(())
    }
    #[cfg(not(windows))]
    fn which_bash() -> Result<std::path::PathBuf, ()> {
        Err(())
    }
}
