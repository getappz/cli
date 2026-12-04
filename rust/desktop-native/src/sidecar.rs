use eframe::egui;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
};

pub struct Sidecar {
    input: Option<ChildStdin>,
    child: Child,
    pub events: Receiver<Value>,
}

impl Sidecar {
    pub fn start(ctx: &egui::Context, benchmark: bool) -> io::Result<Self> {
        let mut command = Command::new("node");
        if benchmark {
            command
                .env_remove("T3_NATIVE_SERVER_URL")
                .env_remove("T3_NATIVE_SESSION_TOKEN");
        }
        command
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/backend.mjs"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut child = command.spawn()?;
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
