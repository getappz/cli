use crate::new_thread::request_id;
use craft_ui_shell::tabs::{DocumentTab, DocumentTabs, DocumentTabsEvent};
use eframe::egui;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Terminal {
    terminal_id: String,
    label: String,
    status: String,
    #[serde(default)]
    pid: Option<u64>,
    #[serde(default)]
    has_running_subprocess: bool,
    #[serde(default)]
    can_restart: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Directory {
    active_terminal_id: Option<String>,
    terminals: Vec<Terminal>,
    can_read: bool,
    can_operate: bool,
}

impl Directory {
    fn find(&self, id: &str) -> Option<&Terminal> {
        self.terminals.iter().find(|t| t.terminal_id == id)
    }
}

enum Action {
    New,
    Select(String),
    Reconnect(String),
    Restart(String),
    Close(String),
}

impl Action {
    fn id(&self) -> Option<&str> {
        match self {
            Self::New => None,
            Self::Select(id) | Self::Reconnect(id) | Self::Restart(id) | Self::Close(id) => {
                Some(id)
            }
        }
    }
    fn kind(&self) -> &'static str {
        match self {
            Self::New => "terminalNew",
            Self::Select(_) => "terminalSelect",
            Self::Reconnect(_) => "terminalReconnect",
            Self::Restart(_) => "terminalRestart",
            Self::Close(_) => "terminalClose",
        }
    }
}

#[derive(Default)]
pub struct Panel {
    thread: String,
    directory: Option<Directory>,
    remembered: HashMap<String, String>,
    restore: Option<String>,
    pending: Option<(String, Action)>,
    synced: Option<String>,
    live_pid: Option<u64>,
    close_confirm: Option<String>,
    error: Option<String>,
}

impl Panel {
    pub fn detach(&mut self) {
        let remembered = std::mem::take(&mut self.remembered);
        *self = Self {
            remembered,
            ..Default::default()
        };
    }

    pub fn directory(&mut self, thread: &str, value: &Value) {
        let Ok(dir) = Directory::deserialize(value) else {
            return;
        };
        let first = self.thread != thread;
        if first {
            self.detach();
            self.thread = thread.into();
        }
        if let Some(remembered) = self.remembered.get(thread)
            && self
                .directory
                .as_ref()
                .is_some_and(|old| old.find(remembered).is_some())
            && dir.find(remembered).is_none()
        {
            self.remembered.remove(thread);
        }
        let replaced = self.screen_id().is_some_and(|id| {
            let pid = dir.find(id).and_then(|t| t.pid);
            pid.is_some()
                && self
                    .directory
                    .as_ref()
                    .and_then(|old| old.find(id))
                    .and_then(|t| t.pid)
                    != pid
        });
        if dir.active_terminal_id.as_deref() != self.screen_id() || !dir.can_read || replaced {
            self.synced = None;
            self.live_pid = None;
        }
        if let Some(pid) = self.live_pid
            && !dir
                .active_terminal_id
                .as_deref()
                .and_then(|id| dir.find(id))
                .is_some_and(|tab| tab.status == "running" && tab.pid == Some(pid))
        {
            self.live_pid = None;
        }
        // A newly connected sidecar can publish an empty directory before metadata arrives.
        if first || dir.active_terminal_id.is_none() {
            self.restore = self
                .remembered
                .get(thread)
                .filter(|id| dir.find(id).is_some() && dir.active_terminal_id.as_ref() != Some(id))
                .cloned();
        }
        if self
            .restore
            .as_ref()
            .is_some_and(|id| dir.find(id).is_none() || dir.active_terminal_id.as_ref() == Some(id))
        {
            self.restore = None;
        }
        if self.restore.is_none()
            && let Some(id) = &dir.active_terminal_id
        {
            self.remembered.insert(thread.into(), id.clone());
        }
        if self
            .close_confirm
            .as_ref()
            .is_some_and(|id| !dir.can_operate || dir.find(id).is_none())
        {
            self.close_confirm = None;
        }
        self.directory = Some(dir);
    }

    fn active(&self) -> Option<&Terminal> {
        let d = self.directory.as_ref()?;
        d.find(d.active_terminal_id.as_deref()?)
    }

    pub fn screen_id(&self) -> Option<&str> {
        self.synced.as_deref()
    }

    pub fn snapshot<'a>(
        &mut self,
        thread: &str,
        value: &'a Value,
    ) -> Option<((u16, u16), &'a str)> {
        let id = value["terminalId"].as_str()?;
        let dir = self.directory.as_ref()?;
        if thread != self.thread
            || !dir.can_read
            || dir.active_terminal_id.as_deref() != Some(id)
            || dir.find(id).is_none()
        {
            return None;
        }
        if let Some(receipt) = value["requestId"].as_str() {
            let (pending, action) = self.pending.as_ref()?;
            if receipt != pending
                || (!matches!(action, Action::Close(_))
                    && action.id().is_some_and(|target| target != id))
            {
                return None;
            }
        } else if self
            .pending
            .as_ref()
            .is_some_and(|(_, a)| !matches!(a, Action::Close(_)))
        {
            return None;
        }
        let rows = value["rows"].as_u64()?;
        let cols = value["cols"].as_u64()?;
        if !(1..=500).contains(&rows) || !(1..=1000).contains(&cols) {
            return None;
        }
        let history = value["history"].as_str()?;
        self.synced = Some(id.into());
        self.live_pid = value["pid"]
            .as_u64()
            .filter(|&pid| pid > 0 && value["status"] == "running");
        Some(((rows as u16, cols as u16), history))
    }

    pub fn resized(&self, thread: &str, value: &Value) -> Option<(u16, u16)> {
        if self.thread != thread || self.screen_id()? != value["terminalId"].as_str()? {
            return None;
        }
        let rows = value["rows"].as_u64()?;
        let cols = value["cols"].as_u64()?;
        ((1..=500).contains(&rows) && (1..=1000).contains(&cols))
            .then_some((rows as u16, cols as u16))
    }

    pub fn output<'a>(&self, thread: &str, value: &'a Value) -> Option<&'a str> {
        let id = value["terminalId"].as_str()?;
        (thread == self.thread && self.screen_id() == Some(id))
            .then(|| value["data"].as_str())
            .flatten()
    }

    pub fn writable(&self) -> bool {
        self.pending.is_none()
            && self.restore.is_none()
            && self.close_confirm.is_none()
            && self.live_pid.is_some()
            && self
                .directory
                .as_ref()
                .is_some_and(|d| d.can_read && d.can_operate)
            && self.active().is_some_and(|t| {
                t.status == "running"
                    && t.pid == self.live_pid
                    && self.screen_id() == Some(&t.terminal_id)
            })
    }

    pub fn io_command(&self, kind: &str, mut value: Value) -> Option<Value> {
        if !self.writable() {
            return None;
        }
        value["terminalId"] = json!(self.screen_id()?);
        if kind == "terminalWrite" {
            value["expectedPid"] = json!(self.live_pid?);
        }
        Some(json!({"type":kind,"threadId":self.thread,"value":value}))
    }

    fn begin(&mut self, action: Action, size: (u16, u16)) -> Option<Value> {
        let dir = self.directory.as_ref()?;
        if !dir.can_read || self.pending.is_some() {
            return None;
        }
        if matches!(action, Action::New | Action::Close(_) | Action::Restart(_)) && !dir.can_operate
        {
            return None;
        }
        if let Some(id) = action.id() {
            let tab = dir.find(id)?;
            if matches!(action, Action::Restart(_))
                && (!tab.can_restart || !matches!(tab.status.as_str(), "exited" | "error"))
            {
                return None;
            }
        }
        let id = request_id();
        let mut value = if matches!(action, Action::Close(_)) {
            json!({})
        } else {
            json!({"rows":size.0,"cols":size.1})
        };
        if let Some(target) = action.id() {
            value["terminalId"] = json!(target);
        }
        let command =
            json!({"type":action.kind(),"threadId":self.thread,"requestId":id,"value":value});
        if matches!(action, Action::Reconnect(_) | Action::Restart(_)) {
            self.synced = None;
            self.live_pid = None;
        }
        self.error = None;
        self.restore = None;
        self.close_confirm = None;
        self.pending = Some((id, action));
        Some(command)
    }

    pub fn settle(&mut self, thread: &str, value: &Value) {
        if self.thread == thread
            && value["requestId"].is_null()
            && value["ok"] == false
            && self.pending.is_none()
            && (value["terminalId"].is_null()
                || value["terminalId"].as_str().is_some_and(|id| {
                    Some(id) == self.screen_id() || Some(id) == self.restore.as_deref()
                }))
        {
            if value["terminalId"].as_str().is_some() {
                self.live_pid = None;
            }
            self.error = Some(
                value["error"]
                    .as_str()
                    .unwrap_or("Terminal input was not confirmed. Reconnect before typing again.")
                    .into(),
            );
            return;
        }
        let Some((id, action)) = &self.pending else {
            return;
        };
        if self.thread != thread
            || value["requestId"].as_str() != Some(id)
            || action
                .id()
                .is_some_and(|target| value["terminalId"].as_str() != Some(target))
        {
            return;
        }
        self.pending = None;
        if value["ok"] != true {
            self.error = Some(
                value["error"]
                    .as_str()
                    .unwrap_or("Terminal action was not confirmed.")
                    .into(),
            );
        }
    }

    pub fn controls(&mut self, ui: &mut egui::Ui, size: (u16, u16)) -> Option<Value> {
        let Some(dir) = &self.directory else {
            ui.spinner();
            ui.weak("Loading terminals…");
            return None;
        };
        if !dir.can_read {
            ui.weak("This session cannot read terminals.");
            return None;
        }
        let active = self.active();
        let mut action = None;
        let mut ask_close = None;
        let mut cancel_close = false;
        let pending = self.pending.is_some();
        ui.add_enabled_ui(!pending, |ui| {
            if dir.terminals.is_empty() {
                ui.weak("No terminals in this thread.");
            } else {
                let tabs: Vec<_> = dir
                    .terminals
                    .iter()
                    .map(|t| {
                        DocumentTab::new(t.terminal_id.clone(), t.label.clone())
                            .closable(dir.can_operate)
                            .close_label(format!("Close {}", t.label))
                            .tooltip(format!("{} · {}", t.label, t.status))
                    })
                    .collect();
                let mut strip = DocumentTabs::new("Terminal tabs", &tabs);
                if let Some(tab) = active {
                    strip = strip.selected(tab.terminal_id.clone());
                }
                for event in strip.show(ui).events {
                    match event {
                        DocumentTabsEvent::Selected(id)
                        | DocumentTabsEvent::Picked(id)
                        | DocumentTabsEvent::Activated(id)
                            if active.is_none_or(|t| t.terminal_id != id)
                                || self.synced.is_none()
                                || self.restore.is_some() =>
                        {
                            action = Some(Action::Select(id));
                        }
                        DocumentTabsEvent::CloseRequested(id) if dir.can_operate => {
                            ask_close = Some(id)
                        }
                        _ => {}
                    }
                }
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(dir.can_operate, egui::Button::new("New terminal"))
                    .clicked()
                {
                    action = Some(Action::New);
                }
                if let Some(tab) = self.restore.as_deref().and_then(|id| dir.find(id)) {
                    if ui.button(format!("Reconnect to {}", tab.label)).clicked() {
                        action = Some(Action::Select(tab.terminal_id.clone()));
                    }
                } else if let Some(tab) = active {
                    if ui
                        .button("Reconnect")
                        .on_hover_text("Read a fresh snapshot of this terminal")
                        .clicked()
                    {
                        action = Some(Action::Reconnect(tab.terminal_id.clone()));
                    }
                    if tab.can_restart
                        && matches!(tab.status.as_str(), "exited" | "error")
                        && ui
                            .add_enabled(dir.can_operate, egui::Button::new("Restart terminal"))
                            .clicked()
                    {
                        action = Some(Action::Restart(tab.terminal_id.clone()));
                    }
                    ui.weak(&tab.status);
                }
                if !dir.can_operate {
                    ui.weak("Read-only");
                }
            });
            if let Some(tab) = self.close_confirm.as_deref().and_then(|id| dir.find(id)) {
                ui.label(format!(
                    "Close {}? This stops the process and clears its history.",
                    tab.label
                ));
                if tab.has_running_subprocess {
                    ui.weak("A command is running in this terminal.");
                }
                ui.horizontal(|ui| {
                    if ui.button("Keep open").clicked() {
                        cancel_close = true;
                    }
                    if ui
                        .add_enabled(dir.can_operate, egui::Button::new("Close terminal"))
                        .clicked()
                    {
                        action = Some(Action::Close(tab.terminal_id.clone()));
                    }
                });
            }
        });
        if pending {
            ui.spinner();
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if ask_close.is_some() {
            self.close_confirm = ask_close;
            return None;
        }
        if cancel_close {
            self.close_confirm = None;
            return None;
        }
        action.and_then(|a| self.begin(a, size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn directory(active: Option<&str>, write: bool) -> Value {
        json!({"activeTerminalId":active,"canRead":true,"canOperate":write,"terminals":[
            {"terminalId":"a","label":"Shell 1","status":"running","pid":32,"owned":true,"hasRunningSubprocess":false},
            {"terminalId":"b","label":"Shell 2","status":"running","pid":32,"owned":false,"hasRunningSubprocess":true}
        ]})
    }
    fn screen(id: &str, request: Option<&str>) -> Value {
        json!({"terminalId":id,"requestId":request,"rows":24,"cols":80,"history":"text","status":"running","pid":32})
    }

    #[test]
    fn tab_input_waits_for_the_exact_thread_terminal_snapshot_and_action_ack() {
        let mut p = Panel::default();
        p.directory("thread", &directory(Some("a"), true));
        assert!(p.snapshot("thread", &screen("a", None)).is_some());
        assert!(p.writable());
        let cmd = p.begin(Action::Select("b".into()), (24, 80)).unwrap();
        let id = cmd["requestId"].as_str().unwrap();
        assert!(!p.writable());
        p.directory("thread", &directory(Some("b"), true));
        assert!(p.snapshot("another", &screen("b", Some(id))).is_none());
        assert!(p.snapshot("thread", &screen("a", Some(id))).is_none());
        assert!(p.snapshot("thread", &screen("b", Some("old"))).is_none());
        assert!(p.snapshot("thread", &screen("b", Some(id))).is_some());
        assert!(
            p.output("thread", &json!({"terminalId":"a","data":"wrong"}))
                .is_none()
        );
        assert_eq!(
            p.output("thread", &json!({"terminalId":"b","data":"right"})),
            Some("right")
        );
        assert!(!p.writable());
        p.settle(
            "thread",
            &json!({"requestId":id,"terminalId":"b","ok":true}),
        );
        assert!(p.writable());
        assert_eq!(
            p.io_command("terminalWrite", json!({"data":"input"}))
                .unwrap()["value"]["terminalId"],
            "b"
        );
    }

    #[test]
    fn clicking_a_native_tab_requests_its_id_and_close_rechecks_permissions() {
        fn center(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(s) if s.galley.job.text == label => {
                    Some(shape.visual_bounding_rect().center())
                }
                egui::Shape::Vec(children) => children.iter().find_map(|s| center(s, label)),
                _ => None,
            }
        }
        let ctx = egui::Context::default();
        let spec = crate::AppSpec::new(
            "t3.terminal.test",
            "Terminals",
            crate::Defaults::new([800., 360.], [400., 220.]),
        );
        craft_ui_shell::install(
            &ctx,
            craft_ui_shell::InstallSpec::new(spec.shell_info, spec.window_system),
        )
        .unwrap();
        let mut p = Panel::default();
        p.directory("one", &directory(Some("a"), true));
        let frame = |p: &mut Panel, events| {
            craft_ui_shell::shell::embed::before_input(&ctx, |_| {
                crate::FrameInput::new(Default::default())
            });
            let mut command = None;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800., 360.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    command = p.controls(ui, (24, 80));
                },
            );
            out.textures_delta.clear();
            (out.shapes, command)
        };
        let (shapes, _) = frame(&mut p, vec![]);
        let pos = shapes
            .iter()
            .find_map(|s| center(&s.shape, "Shell 2"))
            .expect("second tab");
        let click = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let (_, down) = frame(&mut p, vec![egui::Event::PointerMoved(pos), click(true)]);
        let (_, up) = frame(&mut p, vec![click(false)]);
        let command = up.or(down).expect("terminal tab selection");
        assert_eq!(command["type"], "terminalSelect");
        assert_eq!(command["value"]["terminalId"], "b");
        p.detach();
        p.directory("one", &directory(Some("b"), true));
        p.close_confirm = Some("b".into());
        p.directory("one", &directory(Some("b"), false));
        assert!(p.close_confirm.is_none());
        assert!(p.begin(Action::Close("b".into()), (24, 80)).is_none());
    }

    #[test]
    fn delayed_discovery_and_observation_loss_offer_the_original_tab_for_reconnect() {
        let mut p = Panel::default();
        p.directory("t", &directory(Some("b"), true));
        p.detach();
        let mut empty = directory(None, true);
        empty["terminals"] = json!([]);
        p.directory("t", &empty);
        p.directory("t", &directory(None, true));
        assert_eq!(p.restore.as_deref(), Some("b"));
        p.directory("t", &directory(Some("b"), true));
        p.snapshot("t", &screen("b", None));
        p.directory("t", &directory(None, true));
        p.settle(
            "t",
            &json!({"terminalId":"b","ok":false,"error":"disconnected"}),
        );
        assert_eq!(p.error.as_deref(), Some("disconnected"));
        assert_eq!(p.restore.as_deref(), Some("b"));
        assert!(!p.writable());
    }

    #[test]
    fn restarting_a_process_under_the_same_tab_requires_its_own_snapshot() {
        let mut p = Panel::default();
        p.directory("t", &directory(Some("a"), true));
        p.snapshot("t", &screen("a", None));
        assert_eq!(
            p.io_command("terminalWrite", json!({"data":"a"})).unwrap()["value"]["expectedPid"],
            32
        );
        let mut restarted = directory(Some("a"), true);
        restarted["terminals"][0]["pid"] = json!(43);
        p.directory("t", &restarted);
        assert!(p.screen_id().is_none());
        assert!(!p.writable());
        let mut snap = screen("a", None);
        snap["pid"] = json!(43);
        p.snapshot("t", &snap);
        assert_eq!(
            p.io_command("terminalWrite", json!({"data":"b"})).unwrap()["value"]["expectedPid"],
            43
        );
    }

    #[test]
    fn unconfirmed_terminal_input_never_replays_and_keeps_the_screen_available() {
        let mut p = Panel::default();
        p.directory("t", &directory(Some("a"), true));
        p.snapshot("t", &screen("a", None));
        assert!(p.writable());
        p.settle(
            "t",
            &json!({"terminalId":"b","ok":false,"error":"unrelated"}),
        );
        assert!(p.writable());
        assert!(p.error.is_none());
        p.settle(
            "t",
            &json!({"terminalId":"a","ok":false,"error":"input failed"}),
        );
        assert_eq!(p.screen_id(), Some("a"));
        assert!(!p.writable());
        assert_eq!(p.error.as_deref(), Some("input failed"));
        assert!(
            p.io_command("terminalWrite", json!({"data":"do not replay"}))
                .is_none()
        );
    }

    #[test]
    fn read_only_observation_and_connection_restore_cannot_replay_input() {
        let mut p = Panel::default();
        p.directory("one", &directory(Some("b"), true));
        p.snapshot("one", &screen("b", None));
        p.detach();
        p.directory("two", &directory(Some("a"), true));
        assert!(p.restore.is_none());
        p.detach();
        p.directory("one", &directory(Some("a"), false));
        assert_eq!(p.restore.as_deref(), Some("b"));
        assert!(p.begin(Action::New, (24, 80)).is_none());
        assert!(p.begin(Action::Close("a".into()), (24, 80)).is_none());
        let cmd = p.begin(Action::Select("b".into()), (24, 80)).unwrap();
        let id = cmd["requestId"].as_str().unwrap();
        p.directory("one", &directory(Some("b"), false));
        p.snapshot("one", &screen("b", Some(id)));
        p.settle("one", &json!({"terminalId":"b","requestId":id,"ok":true}));
        assert!(p.screen_id().is_some());
        assert!(!p.writable());
        assert!(
            p.io_command("terminalWrite", json!({"data":"never"}))
                .is_none()
        );
        let fresh = Panel::default();
        assert!(fresh.remembered.is_empty());
    }
}
