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

    pub fn show(&mut self, ui: &mut egui::Ui) -> (bool, Option<Value>) {
        ui.label(
            egui::RichText::new("What should we work on?")
                .size(30.0)
                .strong(),
        );
        ui.add_space(4.0);
        ui.weak(if self.available {
            "Add a project, or start without one."
        } else {
            "Add a project to start your first thread."
        });
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.add_space(20.0);
        let pending = self.is_pending();
        let width: f32 = if self.available { 275.0 } else { 105.0 };
        ui.allocate_ui_with_layout(
            egui::vec2(width.min(ui.available_width()), 30.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                let add = ui
                    .add_enabled(
                        !pending,
                        egui::Button::new(
                            egui::RichText::new("Add project").color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(31, 78, 211)),
                    )
                    .clicked();
                let start = self.available
                    && Button::new("Start without a project")
                        .enabled(!pending)
                        .show(ui)
                        .clicked();
                if pending {
                    ui.spinner();
                }
                (add, start.then(|| self.begin()).flatten())
            },
        )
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
