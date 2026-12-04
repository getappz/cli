mod bench;
#[allow(dead_code)]
#[path = "../terminal-write/src/port.rs"]
mod port;
mod sidecar;
mod terminal_view;
mod workspace;
use craft_behavior::dock::{Layout, Node, Workspace};
use craft_behavior::placement::Defaults;
use craft_ui_patterns::patterns::dock::DockArea;
use craft_ui_shell::contract::{Bind, BodyCx, PlainData, Tracked};
use craft_ui_shell::docking::{DockConfig, DockPanels, PanelSpec, PanelSpecs};
use craft_ui_shell::{
    runtime::frame::FrameInput,
    shell::app::{self, AppSpec, ShellApp},
};
use eframe::egui::{self, Key};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

struct Specs;
impl PlainData for Specs {}
impl PanelSpecs<bool> for Specs {
    fn spec(&self, terminal: &bool) -> PanelSpec {
        PanelSpec::new(if *terminal { "Terminal" } else { "Chat" }).host_body()
    }
}
struct Desktop {
    backend: Option<sidecar::Sidecar>,
    external: bool,
    chat: Vec<String>,
    draft: String,
    browser: workspace::Browser,
    error: Option<String>,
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
        let benchmark = std::env::args().any(|arg| arg == "--benchmark");
        let external = !benchmark
            && (std::env::var_os("T3_NATIVE_SERVER_URL").is_some()
                || std::env::var_os("T3_NATIVE_SESSION_TOKEN").is_some());
        let mut desktop = Self {
            backend: None,
            external,
            chat: vec![],
            draft: String::new(),
            browser: workspace::Browser::default(),
            error: None,
            dock: Arc::new(Workspace::new(Layout::new(
                Some(Node::tabs(vec![false, true], 0)),
                vec![],
            ))),
            screen: vt100::Parser::new(24, 80, 0),
            size: (24, 80),
            opened: false,
            opening: false,
            ready: false,
            status: String::new(),
            benchmark: benchmark.then(bench::Workload::new),
        };
        desktop.connect(ctx);
        desktop
    }

    fn connect(&mut self, ctx: &egui::Context) {
        self.ready = false;
        self.opened = false;
        self.opening = false;
        self.error = None;
        self.browser.pending = None;
        self.status = if self.external {
            "Connecting to T3 server…"
        } else {
            "Starting isolated T3 server…"
        }
        .into();
        match sidecar::Sidecar::start(ctx, self.benchmark.is_some()) {
            Ok(backend) => self.backend = Some(backend),
            Err(e) => {
                self.status = "Disconnected".into();
                self.error = Some(e.to_string());
            }
        }
    }

    fn send(&mut self, kind: &str, value: Value) -> bool {
        let mut command = json!({"type":kind,"value":value});
        if matches!(kind, "send" | "open" | "write" | "resize" | "close") {
            if !self.ready || !self.browser.can_interact() {
                return false;
            }
            command["threadId"] = json!(self.browser.selected());
        }
        self.write_command(&command)
    }

    fn write_command(&mut self, command: &Value) -> bool {
        let Some(backend) = &mut self.backend else {
            return false;
        };
        if let Err(e) = backend.send(command) {
            self.ready = false;
            self.error = Some(e.to_string());
            return false;
        }
        true
    }

    fn pump(&mut self) {
        while let Some(msg) = self.backend.as_ref().and_then(|b| b.events.try_recv().ok()) {
            let v = &msg["value"];
            match msg["type"].as_str() {
                Some("ready") => {
                    self.status = if v["mode"] == "existing" {
                        format!(
                            "Connected to {}",
                            v["origin"].as_str().unwrap_or("T3 server")
                        )
                    } else {
                        "Replay connected".into()
                    };
                }
                Some("workspace") => match workspace::Directory::deserialize(v) {
                    Ok(directory) => {
                        let restore = if self.external && !self.ready {
                            self.browser.restore_candidate(&directory)
                        } else {
                            None
                        };
                        self.ready = true;
                        if self.browser.update(directory, &mut self.draft) {
                            self.chat.clear();
                            self.screen = vt100::Parser::new(self.size.0, self.size.1, 0);
                            self.opened = false;
                            self.opening = false;
                        }
                        if let Some(id) = restore {
                            self.select(id);
                        }
                    }
                    Err(e) => self.error = Some(format!("Invalid workspace: {e}")),
                },
                Some("disconnected") => {
                    self.backend = None;
                    self.ready = false;
                    self.opening = false;
                    self.status = "Disconnected".into();
                    if self.browser.disconnect() {
                        self.error = Some(
                            "Send was not confirmed. Check the thread before retrying.".into(),
                        );
                    }
                }
                Some("sendResult") => match workspace::SendResult::deserialize(v) {
                    Ok(result) => {
                        if self.browser.finish_send(
                            &result.thread_id,
                            &result.request_id,
                            result.ok,
                            &mut self.draft,
                        ) && !result.ok
                        {
                            self.error = Some(
                                result
                                    .error
                                    .unwrap_or_else(|| "Send was not confirmed.".into()),
                            );
                        }
                    }
                    Err(e) => self.error = Some(format!("Invalid send acknowledgement: {e}")),
                },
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
                    self.browser.pending = None;
                    self.error = Some(v.as_str().unwrap_or("Backend error").into());
                }
                _ => {}
            }
        }
    }

    fn select(&mut self, id: String) {
        if self.send("select", json!(id)) {
            self.browser.pending = Some(id);
        }
    }

    fn chat_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let entry = ui
                .add(egui::TextEdit::singleline(&mut self.draft).hint_text("Message this thread"));
            if entry.changed() {
                self.browser.draft_edited();
            }
            let sending = self.browser.is_sending();
            let can_send = self.ready && !sending && !self.draft.trim().is_empty();
            let button = ui.add_enabled(can_send, egui::Button::new(if sending { "Sending…" } else { "Send" }));
            if can_send && (button.clicked() || (entry.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))))
                && let Some(request_id) = self.browser.begin_send()
            {
                self.write_command(&json!({
                    "type": "send", "value": self.draft, "threadId": self.browser.selected(), "requestId": request_id
                }));
                entry.request_focus();
            }
        });
        let height = ui.text_style_height(&egui::TextStyle::Body);
        self.benchmark
            .as_ref()
            .and_then(|b| b.offset())
            .map(|offset| egui::ScrollArea::both().vertical_scroll_offset(offset))
            .unwrap_or_else(egui::ScrollArea::both)
            .id_salt(("transcript", self.browser.selected()))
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
        let input = ui.push_id(("terminal", self.browser.selected()), |ui| {
            terminal_view::show(ui, self.screen.screen(), size)
        });
        for data in input.inner {
            for chunk in port::chunks(&data) {
                self.send("write", json!(chunk));
            }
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
        ui.horizontal_wrapped(|ui| {
            ui.label(&self.status);
            if self.external && self.backend.is_none() && ui.button("Reconnect").clicked() {
                self.connect(ui.ctx());
            }
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
                if ui.small_button("Dismiss").clicked() {
                    self.error = None;
                }
            }
        });
        if self.ready {
            ui.add_enabled_ui(self.browser.pending.is_none(), |ui| {
                ui.horizontal(|ui| {
                    if let Some(id) = self.browser.picker(ui) {
                        self.select(id);
                    }
                    if ui
                        .button("Refresh")
                        .on_hover_text("Reload projects and threads")
                        .clicked()
                    {
                        self.send("refresh", Value::Null);
                    }
                });
            });
        }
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
        if self.ready && self.browser.selected().is_none() {
            ui.weak("Choose a thread to open its chat and terminal.");
            return;
        }
        ui.add_enabled_ui(self.ready && self.browser.can_interact(), |ui| {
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
