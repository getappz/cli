use eframe::egui;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
};

pub struct Sidecar {
    input: Option<ChildStdin>,
    child: Child,
    pub events: Receiver<Value>,
}

/// Development bundles place the sidecar next to the executable. A source build
/// uses the checkout to launch its isolated Replay server.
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

impl Sidecar {
    pub fn start(
        ctx: &egui::Context,
        benchmark: bool,
        credentials: Option<(&str, &str)>,
    ) -> io::Result<Self> {
        let executable = std::env::current_exe()?;
        let packaged = cfg!(feature = "bundled-runtime");
        if packaged && (benchmark || credentials.is_none()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Connect this desktop bundle to an existing T3 server. Replay runs from the checkout.",
            ));
        }
        let mut command = Command::new("node");
        if let Some((origin, token)) = credentials.filter(|_| !benchmark) {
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
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut child = command.spawn().map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                io::Error::new(e.kind(), "Node.js was not found. Install Node 26.13.1 on PATH and restart the desktop client.")
            } else {
                e
            }
        })?;
        let input = child.stdin.take();
        let out = child.stdout.take().expect("sidecar stdout was piped");
        let (tx, events) = mpsc::channel();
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
            input,
            child,
            events,
        })
    }

    pub fn send(&mut self, command: &Value) -> io::Result<()> {
        let input = self.input.as_mut().expect("sidecar stdin was piped");
        writeln!(input, "{command}")
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        self.input.take();
        let _ = self.child.wait();
    }
}
