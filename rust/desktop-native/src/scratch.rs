use craft_ui_shell::{
    buttons::Button,
    contract::{Props as _, Show as _},
};
use eframe::egui;
use serde_json::{Value, json};

#[derive(Default)]
pub struct Start {
    available: bool,
    pending: Option<String>,
    error: Option<String>,
}

impl Start {
    pub fn availability(&mut self, value: &Value) {
        self.available = value["available"] == true;
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn begin(&mut self) -> Option<Value> {
        if !self.available || self.is_pending() {
            return None;
        }
        self.error = None;
        let id = crate::new_thread::request_id();
        self.pending = Some(id.clone());
        Some(json!({"type": "startScratch", "requestId": id}))
    }

    pub fn result(&mut self, value: &Value) -> Option<String> {
        if self.pending.is_none() || self.pending.as_deref() != value["requestId"].as_str() {
            return None;
        }
        self.pending = None;
        if let Some(project_id) = value["projectId"].as_str() {
            return Some(project_id.to_owned());
        }
        self.error = Some(
            value["error"]
                .as_str()
                .unwrap_or("Could not start without a project. Try again.")
                .to_owned(),
        );
        None
    }

    pub fn interrupt(&mut self) {
        self.available = false;
        if self.pending.take().is_some() {
            self.error = Some("Could not start without a project. Reconnect to try again.".into());
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui) -> Option<Value> {
        ui.heading("What should we work on?");
        ui.label(if self.available {
            "Add a project, or start without one."
        } else {
            "Add a project to start your first thread."
        });
        if let Some(error) = &self.error {
            ui.label(error);
        }
        if !self.available {
            return None;
        }
        let pending = self.is_pending();
        ui.horizontal(|ui| {
            let clicked = Button::new("Start without a project")
                .enabled(!pending)
                .show(ui)
                .clicked();
            if pending {
                ui.spinner();
            }
            clicked.then(|| self.begin()).flatten()
        })
        .inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_open_waits_for_correlated_success_and_can_retry_after_failure() {
        let mut start = Start::default();
        assert!(start.begin().is_none());
        start.availability(&json!({"available": true}));
        let first = start.begin().unwrap();
        assert!(start.begin().is_none());
        assert!(
            start
                .result(&json!({"requestId": "stale", "projectId": "other"}))
                .is_none()
        );
        assert!(start.is_pending());
        assert!(
            start
                .result(&json!({"requestId": first["requestId"], "error": "Try again."}))
                .is_none()
        );
        assert_eq!(start.error.as_deref(), Some("Try again."));
        let retry = start.begin().unwrap();
        assert_ne!(first["requestId"], retry["requestId"]);
        assert_eq!(
            start
                .result(&json!({"requestId": retry["requestId"], "projectId": "scratch"}))
                .as_deref(),
            Some("scratch")
        );
        assert!(!start.is_pending());
    }
}
