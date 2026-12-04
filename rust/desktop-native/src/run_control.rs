use eframe::egui;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    can_stop: bool,
    version: String,
}
#[derive(Default)]
pub struct Stop {
    thread: String,
    state: Option<State>,
    pending: Option<(String, Instant)>,
    landed: Option<Instant>,
    sequence: u64,
}
impl Stop {
    pub fn clear(&mut self) {
        self.thread.clear();
        self.state = None;
        self.pending = None;
        self.landed = None;
    }
    pub fn update(&mut self, thread: &str, state: State) {
        let landed = self.thread == thread && self.pending.is_some() && !state.can_stop;
        if self.thread != thread
            || self
                .state
                .as_ref()
                .is_none_or(|old| old.version != state.version)
        {
            self.pending = None;
            self.landed = landed.then(Instant::now);
        }
        self.thread = thread.into();
        self.state = Some(state);
    }
    pub fn visible(&self, thread: Option<&str>) -> bool {
        Some(self.thread.as_str()) == thread && self.state.as_ref().is_some_and(|s| s.can_stop)
    }
    pub fn allows_send(&self) -> bool {
        self.landed
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
    }
    pub fn settle(&mut self, v: &Value) -> bool {
        if Some(self.thread.as_str()) != v["threadId"].as_str()
            || !self
                .pending
                .as_ref()
                .is_some_and(|(key, _)| Some(key.as_str()) == v["requestId"].as_str())
        {
            return false;
        }
        if v["ok"] == false {
            self.pending = None;
            return true;
        }
        false
    }
    pub fn button(&mut self, ui: &mut egui::Ui, enabled: bool) -> Option<Value> {
        let state = self.state.as_ref()?;
        let remaining = self
            .pending
            .as_ref()
            .and_then(|(_, at)| Duration::from_secs(10).checked_sub(at.elapsed()));
        if let Some(delay) = remaining {
            ui.ctx().request_repaint_after(delay);
        }
        let button = ui.add_enabled(
            enabled && remaining.is_none(),
            egui::Button::new(if remaining.is_some() {
                "Stopping…"
            } else {
                "Stop generation"
            }),
        );
        if !button.on_hover_text("Interrupt").clicked() {
            return None;
        }
        self.sequence += 1;
        let id = format!("stop-{}", self.sequence);
        self.pending = Some((id.clone(), Instant::now()));
        Some(
            json!({"type":"stopThread","threadId":self.thread,"requestId":id,"value":{"version":state.version}}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacement_of_run_or_thread_invalidates_a_pending_click() {
        let mut stop = Stop::default();
        stop.update(
            "a",
            State {
                can_stop: true,
                version: "one".into(),
            },
        );
        stop.pending = Some(("click".into(), Instant::now()));
        stop.update(
            "a",
            State {
                can_stop: false,
                version: "done".into(),
            },
        );
        assert!(!stop.visible(Some("a")));
        assert!(!stop.allows_send());
        stop.update(
            "b",
            State {
                can_stop: true,
                version: "two".into(),
            },
        );
        assert!(stop.visible(Some("b")));
        assert!(stop.allows_send());
        assert!(!stop.settle(&json!({"threadId":"a","requestId":"click","ok":false})));
    }
}
