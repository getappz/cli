use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub id: String,
    pub title: String,
    pub project_id: String,
}
struct Change {
    thread: String,
    project: String,
    was_pinned: bool,
}
#[derive(Default)]
pub struct Pins {
    pub rows: Vec<Row>,
    pinned: std::collections::HashSet<String>,
    visible: std::collections::HashSet<String>,
    pending: Option<(String, Change)>,
    undo: Option<Change>,
    confirm: Option<(String, String)>,
}
impl Pins {
    pub fn receive(&mut self, value: &Value) {
        if let (Ok(rows), Ok(ids)) = (
            Vec::<Row>::deserialize(&value["rows"]),
            std::collections::HashSet::<String>::deserialize(&value["ids"]),
        ) {
            self.visible = rows.iter().map(|r| r.id.clone()).collect();
            self.rows = rows;
            self.pinned = ids;
        }
    }
    pub fn in_section(&self, id: &str) -> bool {
        self.visible.contains(id)
    }
    pub fn is_pinned(&self, id: &str) -> bool {
        self.pinned.contains(id)
    }
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }
    pub fn change(&mut self, thread: &str, project: &str, was_pinned: bool) -> Value {
        let id = crate::new_thread::request_id();
        let cmd = json!({"type":"togglePin","requestId":id,"value":{"threadId":thread,"projectId":project,"pinned":was_pinned}});
        self.pending = Some((
            id,
            Change {
                thread: thread.into(),
                project: project.into(),
                was_pinned,
            },
        ));
        cmd
    }
    pub fn request_change(
        &mut self,
        thread: &str,
        project: &str,
        pinned: bool,
        confirm_unpin: bool,
    ) -> Option<Value> {
        if pinned && confirm_unpin {
            self.confirm = Some((thread.to_owned(), project.to_owned()));
            return None;
        }
        Some(self.change(thread, project, pinned))
    }

    pub fn result(&mut self, value: &Value) -> Option<String> {
        if !self
            .pending
            .as_ref()
            .is_some_and(|(id, _)| Some(id.as_str()) == value["requestId"].as_str())
        {
            return None;
        }
        let (_, change) = self.pending.take()?;
        if value["ok"] == true {
            self.undo = Some(change);
            None
        } else {
            value["error"].as_str().map(str::to_owned)
        }
    }
    pub fn undo(&mut self, ui: &mut eframe::egui::Ui) -> Option<Value> {
        if let Some((thread, project)) = self.confirm.take() {
            if self.is_pinned(&thread) && !self.pending() {
                let response = ui
                    .horizontal(|ui| {
                        (
                            ui.button("Confirm unpin").clicked(),
                            ui.button("Cancel").clicked(),
                        )
                    })
                    .inner;
                if response.0 {
                    return Some(self.change(&thread, &project, true));
                }
                if !response.1 {
                    self.confirm = Some((thread, project));
                }
            }
            return None;
        }
        let change = self.undo.as_ref()?;
        let mut result = None;
        ui.horizontal(|ui| {
            ui.label(if change.was_pinned {
                "Thread unpinned"
            } else {
                "Thread pinned"
            });
            if ui
                .add_enabled(self.pending.is_none(), eframe::egui::Button::new("Undo"))
                .clicked()
            {
                result = Some(true);
            }
            if ui.small_button("Dismiss").clicked() {
                result = Some(false);
            }
        });
        let undo = result?;
        let change = self.undo.take()?;
        undo.then(|| self.change(&change.thread, &change.project, !change.was_pinned))
    }
}

#[cfg(test)]
mod confirmation_tests {
    use super::*;
    #[test]
    fn confirmation_only_delays_unpin() {
        let mut pins = Pins::default();
        assert!(pins.request_change("a", "p", true, true).is_none());
        assert!(!pins.pending());
        assert!(pins.request_change("a", "p", false, true).is_some());
        assert!(
            Pins::default()
                .request_change("a", "p", true, false)
                .is_some()
        );
    }
}
