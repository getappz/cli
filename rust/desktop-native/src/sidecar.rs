use eframe::egui;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    thread,
};

pub struct Sidecar {
    input: Option<Sender<Value>>,
    child: Child,
    pub events: Receiver<Value>,
}

/// Packaged clients resolve the runtime beside the executable. Source builds use the checkout.
fn script_path(executable: &Path, packaged: bool) -> io::Result<PathBuf> {
    if !packaged {
        return Ok(Path::new(env!("CARGO_MANIFEST_DIR")).join("backend.mjs"));
    }
    let script = executable
        .with_file_name("desktop-runtime")
        .join("backend.mjs");
    if !script.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Desktop bundle is missing desktop-runtime/backend.mjs",
        ));
    }
    Ok(script)
}

fn node_path(executable: &Path, packaged: bool) -> PathBuf {
    if packaged {
        executable
            .with_file_name("desktop-runtime")
            .join("node")
            .with_extension(std::env::consts::EXE_EXTENSION)
    } else {
        PathBuf::from("node")
    }
}

impl Sidecar {
    pub fn start(
        ctx: &egui::Context,
        replay: bool,
        credentials: Option<(&str, &str)>,
    ) -> io::Result<Self> {
        let executable = std::env::current_exe()?;
        let packaged = cfg!(feature = "bundled-runtime");
        if packaged && replay {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Replay requires a source checkout. Launch normally to use the packaged local server.",
            ));
        }
        let interpreter = node_path(&executable, packaged);
        let mut command = Command::new(&interpreter);
        if let Some((origin, token)) = credentials.filter(|_| !replay) {
            command
                .env("T3_NATIVE_SERVER_URL", origin)
                .env("T3_NATIVE_SESSION_TOKEN", token);
        } else {
            command
                .env_remove("T3_NATIVE_SERVER_URL")
                .env_remove("T3_NATIVE_SESSION_TOKEN");
        }
        command
            .arg(script_path(&executable, packaged)?)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if replay {
            command.arg("--replay");
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut child = command.spawn().map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                let message = if packaged {
                    format!("Could not launch {}. Extract the complete desktop bundle.", interpreter.display())
                } else {
                    "Node.js was not found. Install Node 26.13.1 on PATH and restart the desktop client.".into()
                };
                io::Error::new(e.kind(), message)
            } else {
                e
            }
        })?;
        let mut stdin = child.stdin.take().expect("sidecar stdin was piped");
        let (input, commands) = mpsc::channel::<Value>();
        let out = child.stdout.take().expect("sidecar stdout was piped");
        let (tx, events) = mpsc::channel();
        let writer_ctx = ctx.clone();
        let writer_events = tx.clone();
        thread::spawn(move || {
            for command in commands {
                if writeln!(stdin, "{command}").is_err() {
                    let _ = writer_events.send(json!({"type":"disconnected"}));
                    writer_ctx.request_repaint();
                    return;
                }
            }
        });
        let ctx = ctx.clone();
        thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Ok(msg) = serde_json::from_str(&line) {
                    if tx.send(msg).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            }
            let _ = tx.send(json!({"type":"disconnected"}));
            ctx.request_repaint();
        });
        Ok(Self {
            input: Some(input),
            child,
            events,
        })
    }

    pub fn send(&mut self, command: &Value) -> io::Result<()> {
        self.send_owned(command.clone())
    }

    pub fn send_owned(&mut self, command: Value) -> io::Result<()> {
        let input = self.input.as_ref().expect("sidecar input is available");
        input
            .send(command)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Desktop bridge disconnected."))
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        self.input.take();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod paths {
    use super::*;

    #[test]
    fn packaged_node_is_resolved_beside_the_client() {
        let root = Path::new("portable client");
        let executable = root
            .join("t3-desktop-native")
            .with_extension(std::env::consts::EXE_EXTENSION);
        let binary = if cfg!(windows) { "node.exe" } else { "node" };
        assert_eq!(
            node_path(&executable, true),
            root.join("desktop-runtime").join(binary)
        );
        assert_eq!(node_path(&executable, false), Path::new("node"));
        assert_eq!(
            script_path(&executable, false).unwrap(),
            Path::new(env!("CARGO_MANIFEST_DIR")).join("backend.mjs")
        );
    }
}
