mod bench;
#[allow(dead_code)]
#[path = "../terminal-write/src/port.rs"]
mod port;
use craft_behavior::placement::Defaults;
use craft_ui_shell::{
    runtime::frame::FrameInput,
    shell::app::{self, AppSpec, ShellApp},
};
use eframe::egui::{self, Event, Key};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
};

use craft_behavior::dock::{Layout, Node, Workspace};
use craft_ui_patterns::patterns::dock::DockArea;
use craft_ui_shell::contract::{Bind, BodyCx, PlainData, Tracked};
use craft_ui_shell::docking::{DockConfig, DockPanels, PanelSpec, PanelSpecs};
use std::sync::Arc;

struct Specs;
impl PlainData for Specs {}
impl PanelSpecs<bool> for Specs {
    fn spec(&self, terminal: &bool) -> PanelSpec {
        PanelSpec::new(if *terminal { "Terminal" } else { "Chat" }).host_body()
    }
}
struct Desktop {
    input: Option<std::process::ChildStdin>,
    child: Option<std::process::Child>,
    events: mpsc::Receiver<Value>,
    chat: Vec<String>,
    draft: String,
    dock: Arc<Workspace<bool>>,
    screen: vt100::Parser,
    size: (u16, u16),
    opened: bool,
    opening: bool,
    ready: bool,
    status: String,
    benchmark: Option<bench::Workload>,
}

impl Desktop {
    fn new(ctx: &egui::Context) -> Self {
        let (tx, events) = mpsc::channel();
        let mut command = Command::new("node");
        command
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/backend.mjs"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut child = command.spawn();
        let status = match &child {
            Ok(_) => "Starting isolated T3 server…".into(),
            Err(e) => e.to_string(),
        };
        let input = child.as_mut().ok().and_then(|p| p.stdin.take());
        if let Some(out) = child.as_mut().ok().and_then(|p| p.stdout.take()) {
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
                let _ = tx.send(json!({"type":"error","value":"Backend disconnected"}));
                ctx.request_repaint();
            });
        }
        Self {
            input,
            child: child.ok(),
            events,
            chat: vec![],
            draft: String::new(),
            dock: Arc::new(Workspace::new(Layout::new(
                Some(Node::tabs(vec![false, true], 0)),
                vec![],
            ))),
            screen: vt100::Parser::new(24, 80, 0),
            size: (24, 80),
            opened: false,
            opening: false,
            ready: false,
            status,
            benchmark: std::env::args()
                .any(|a| a == "--benchmark")
                .then(bench::Workload::new),
        }
    }

    fn send(&mut self, kind: &str, value: Value) {
        if let Some(input) = &mut self.input {
            if let Err(e) = writeln!(input, "{}", json!({"type":kind,"value":value})) {
                self.status = e.to_string();
            }
        }
    }

    fn pump(&mut self) {
        for msg in self.events.try_iter() {
            let v = &msg["value"];
            match msg["type"].as_str() {
                Some("ready") => {
                    self.ready = true;
                    self.status = "Replay connected".into();
                }
                Some("chat") => {
                    self.chat.clear();
                    for m in v.as_array().into_iter().flatten() {
                        self.chat
                            .push(format!("{}:", m["role"].as_str().unwrap_or("")));
                        self.chat
                            .extend(m["text"].as_str().unwrap_or("").lines().map(str::to_owned));
                    }
                }
                Some("snapshot" | "output") => {
                    if msg["type"] == "snapshot" {
                        self.screen = vt100::Parser::new(self.size.0, self.size.1, 0);
                        self.opening = false;
                        self.opened = true;
                    }
                    self.screen.process(v.as_str().unwrap_or("").as_bytes());
                }
                Some("closed") => {
                    self.opened = false;
                    self.opening = false;
                }
                Some("error") => {
                    self.opening = false;
                    self.status = v.as_str().unwrap_or("Backend error").into();
                }
                _ => {}
            }
        }
    }

    fn chat_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let entry =
                ui.add(egui::TextEdit::singleline(&mut self.draft).hint_text("Message Replay"));
            if (ui.button("Send").clicked()
                || (entry.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))))
                && !self.draft.trim().is_empty()
            {
                let message = std::mem::take(&mut self.draft);
                self.send("send", json!(message));
                entry.request_focus();
            }
        });
        let height = ui.text_style_height(&egui::TextStyle::Body);
        self.benchmark
            .as_ref()
            .and_then(|b| b.offset())
            .map(|offset| egui::ScrollArea::both().vertical_scroll_offset(offset))
            .unwrap_or_else(egui::ScrollArea::both)
            .stick_to_bottom(true)
            .show_rows(ui, height, self.chat.len(), |ui, range| {
                for row in &self.chat[range] {
                    ui.label(row);
                }
            });
    }

    fn terminal_ui(&mut self, ui: &mut egui::Ui) {
        if !self.opened {
            if ui
                .add_enabled(!self.opening, egui::Button::new("Open terminal"))
                .clicked()
            {
                self.opening = true;
                self.send("open", json!({"rows":self.size.0,"cols":self.size.1}));
            }
            return;
        }
        if ui.button("Close terminal").clicked() {
            self.send("close", Value::Null);
            return;
        }
        let font = egui::TextStyle::Monospace.resolve(ui.style());
        let cell = ui
            .painter()
            .layout_no_wrap("M".into(), font.clone(), ui.visuals().text_color())
            .size();
        let area = ui.available_size();
        let size = (
            (area.y / cell.y).clamp(1., 200.) as u16,
            (area.x / cell.x).clamp(1., 400.) as u16,
        );
        if size != self.size {
            self.size = size;
            self.screen.screen_mut().set_size(size.0, size.1);
            self.send("resize", json!({"rows":size.0,"cols":size.1}));
        }
        let (rect, response) = ui.allocate_exact_size(area, egui::Sense::click());
        if response.clicked() {
            response.request_focus();
        }
        let painter = ui.painter_at(rect);
        for (i, row) in self.screen.screen().rows(0, size.1).enumerate() {
            painter.text(
                rect.min + egui::vec2(0., cell.y * i as f32),
                egui::Align2::LEFT_TOP,
                row,
                font.clone(),
                ui.visuals().text_color(),
            );
        }
        if response.has_focus() {
            for event in ui.input(|i| i.events.clone()) {
                let data = match event {
                    Event::Text(text) | Event::Paste(text) => text,
                    Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => match key {
                        Key::Enter => "\r",
                        Key::Backspace => "\x7f",
                        Key::Tab => "\t",
                        Key::Escape => "\x1b",
                        Key::ArrowUp => "\x1b[A",
                        Key::ArrowDown => "\x1b[B",
                        Key::ArrowRight => "\x1b[C",
                        Key::ArrowLeft => "\x1b[D",
                        Key::C if modifiers.ctrl => "\x03",
                        _ => continue,
                    }
                    .to_string(),
                    _ => continue,
                };
                for chunk in port::chunks(&data) {
                    self.send("write", json!(chunk));
                }
            }
        }
    }
}
impl Drop for Desktop {
    fn drop(&mut self) {
        self.input.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}
impl ShellApp for Desktop {
    fn frame_input(&mut self) -> FrameInput {
        FrameInput::new(Default::default())
    }
    fn ui(&mut self, ui: &mut egui::Ui) {
        let started = std::time::Instant::now();
        self.pump();
        if let Some(mut b) = self.benchmark.take() {
            b.step(self, ui.ctx());
            self.benchmark = Some(b);
        }
        ui.label(&self.status);
        let mut dock = self.dock.clone();
        DockArea::new(
            "T3 workspace",
            Bind::bound(&mut dock),
            &Tracked::new(Specs),
            self,
            DockConfig::default(),
        )
        .show(ui);
        self.dock = dock;
        if let Some(b) = self.benchmark.as_mut() {
            b.sample(started);
        }
    }
}
impl DockPanels<bool> for Desktop {
    fn body(&mut self, terminal: &bool, ui: &mut egui::Ui, _: &mut BodyCx<'_>) {
        ui.add_enabled_ui(self.ready, |ui| {
            if *terminal {
                self.terminal_ui(ui);
            } else {
                self.chat_ui(ui);
            }
        });
    }
}
fn main() -> eframe::Result {
    app::run(
        AppSpec::new(
            "t3.desktop.native",
            "T3 Code",
            Defaults::new([960., 640.], [480., 320.]),
        ),
        Desktop::new,
    )
}
