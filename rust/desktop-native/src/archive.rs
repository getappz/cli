use eframe::egui;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    thread_id: String,
    project_id: String,
    project_title: String,
    title: String,
    #[serde(default)]
    archived_at: Option<String>,
}

struct Pending {
    id: String,
    action: &'static str,
    target: Target,
    reopen: bool,
}

#[derive(Default)]
pub struct Panel {
    pub visible: bool,
    pub(crate) can_operate: bool,
    eligible: HashSet<String>,
    rows: Vec<Target>,
    confirm: Option<Target>,
    pending: Option<Pending>,
    listing: Option<String>,
    next_id: u64,
    undo: Option<(Target, bool)>,
    error: Option<String>,
}

pub enum Navigation {
    New(String),
    Restored(String),
}

impl Panel {
    pub fn archiving(&self, thread: Option<&str>) -> bool {
        self.pending.as_ref().is_some_and(|action| {
            action.action == "archiveThread" && Some(action.target.thread_id.as_str()) == thread
        })
    }

    pub fn state(&mut self, v: &Value) {
        self.can_operate = v["canOperate"].as_bool().unwrap_or(false);
        self.eligible = HashSet::deserialize(&v["eligible"]).unwrap_or_default();
    }

    fn id(&mut self) -> String {
        self.next_id += 1;
        format!("archive-{}", self.next_id)
    }

    pub fn list(&mut self) -> Value {
        self.visible = true;
        self.rows.clear();
        self.error = None;
        let id = self.id();
        self.listing = Some(id.clone());
        json!({"type":"archivedThreads","requestId":id})
    }

    pub fn listed(&mut self, v: &Value) {
        if self.listing.is_none() || self.listing.as_deref() != v["requestId"].as_str() {
            return;
        }
        self.listing = None;
        match Vec::<Target>::deserialize(&v["rows"]) {
            Ok(rows) => self.rows = rows,
            Err(_) => self.error = Some("Could not load archived threads.".into()),
        }
    }

    fn start(&mut self, target: Target, restore: bool, reopen: bool) -> Option<Value> {
        if self.pending.is_some()
            || !self.can_operate
            || (!restore && !self.eligible.contains(&target.thread_id))
        {
            return None;
        }
        let action = if restore {
            "restoreThread"
        } else {
            "archiveThread"
        };
        let id = self.id();
        let message = json!({"type":action,"requestId":id,"value":target});
        self.pending = Some(Pending {
            id,
            action,
            target,
            reopen,
        });
        self.error = None;
        Some(message)
    }

    pub fn result(&mut self, v: &Value) -> Option<Navigation> {
        let pending = self.pending.as_ref()?;
        if v["requestId"].as_str() != Some(&pending.id)
            || v["threadId"].as_str() != Some(&pending.target.thread_id)
            || v["projectId"].as_str() != Some(&pending.target.project_id)
            || v["action"] != pending.action
        {
            return None;
        }
        let pending = self.pending.take()?;
        if v["ok"] != true {
            self.error=Some("Change was not confirmed. Refresh and check the thread’s activity and your permissions.".into());
            return None;
        }
        if pending.action == "restoreThread" {
            self.rows
                .retain(|row| row.thread_id != pending.target.thread_id);
            if self
                .undo
                .as_ref()
                .is_some_and(|(t, _)| t.thread_id == pending.target.thread_id)
            {
                self.undo = None;
            }
            if pending.reopen {
                return Some(Navigation::Restored(pending.target.thread_id));
            }
        } else {
            let selected = v["wasSelected"] == true;
            if let Ok(row) = Target::deserialize(&v["archivedRow"]) {
                if self.visible {
                    self.rows.insert(0, row.clone());
                }
                self.undo = Some((row, selected));
            }
            if selected {
                return Some(Navigation::New(pending.target.project_id));
            }
        }
        None
    }

    pub fn context_menu(
        &mut self,
        ui: &mut egui::Ui,
        id: &str,
        title: &str,
        project: &str,
        project_title: &str,
    ) {
        let enabled = self.pending.is_none() && self.can_operate && self.eligible.contains(id);
        if ui
            .add_enabled(enabled, egui::Button::new("Archive thread…"))
            .on_disabled_hover_text("Requires an eligible thread and permission to operate it.")
            .clicked()
        {
            self.confirm = Some(Target {
                thread_id: id.into(),
                project_id: project.into(),
                project_title: project_title.into(),
                title: title.into(),
                archived_at: None,
            });
            ui.close();
        }
    }

    pub fn sidebar(&mut self, ui: &mut egui::Ui, require_confirmation: bool) -> Option<Value> {
        if ui
            .selectable_label(self.visible, "Archived threads")
            .clicked()
        {
            if self.visible {
                self.visible = false;
            } else {
                return Some(self.list());
            }
        }
        if !require_confirmation && let Some(target) = self.confirm.take() {
            return self.start(target, false, false);
        }
        if let Some(target) = self.confirm.clone() {
            ui.group(|ui|{
                ui.strong(format!("Archive “{}”?",target.title));
                ui.label(format!("Project: {}",target.project_title));
                ui.weak("T3 detaches the provider and archives eligible side chats. You can restore the thread later.");
            });
            let mut submit = false;
            ui.horizontal(|ui| {
                submit = ui
                    .add_enabled(
                        self.can_operate
                            && self.eligible.contains(&target.thread_id)
                            && self.pending.is_none(),
                        egui::Button::new("Archive"),
                    )
                    .clicked();
                if ui.button("Cancel").clicked() {
                    self.confirm = None;
                }
            });
            if submit {
                self.confirm = None;
                return self.start(target, false, false);
            }
        }
        if let Some((target, reopen)) = self.undo.clone() {
            ui.label(format!("Archived “{}”", target.title));
            if ui
                .add_enabled(
                    self.can_operate && self.pending.is_none(),
                    egui::Button::new("Undo archive"),
                )
                .clicked()
            {
                return self.start(target, true, reopen);
            }
        }
        if self.pending.is_some() {
            ui.weak("Updating thread…");
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        None
    }

    pub fn show(&mut self, ui: &mut egui::Ui) -> Option<Value> {
        ui.heading("Archived threads");
        let refresh = ui
            .horizontal(|ui| {
                let refresh = ui.button("Refresh").clicked();
                if ui.button("Close").clicked() {
                    self.visible = false;
                }
                refresh
            })
            .inner;
        if refresh {
            return Some(self.list());
        }
        if self.listing.is_some() {
            ui.weak("Loading archived threads…");
            return None;
        }
        if self.rows.is_empty() && self.error.is_none() {
            ui.weak("No archived threads.");
        }
        let mut restore = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            let mut project = None;
            for row in &self.rows {
                if project != Some(&row.project_id) {
                    ui.strong(&row.project_title);
                    project = Some(&row.project_id);
                }
                ui.push_id(&row.thread_id, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(&row.title);
                        if ui
                            .add_enabled(
                                self.can_operate && self.pending.is_none(),
                                egui::Button::new("Restore"),
                            )
                            .clicked()
                        {
                            restore = Some(row.clone());
                        }
                    })
                });
            }
        });
        restore.and_then(|row| self.start(row, true, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_correlation_and_restoring_the_exact_archived_episode() {
        let row = json!({"threadId":"t","projectId":"p","projectTitle":"Project","title":"Draft","archivedAt":"date"});
        let target = Target::deserialize(&row).unwrap();
        let mut panel = Panel::default();
        assert!(panel.start(target.clone(), false, false).is_none());
        panel.state(&json!({"eligible":["t"],"canOperate":true}));
        let command = panel.start(target.clone(), false, false).unwrap();
        assert!(panel.start(target.clone(), false, false).is_none());
        let mut ack = json!({"requestId":command["requestId"],"threadId":"other","projectId":"p","action":"archiveThread","ok":true,"wasSelected":true,"archivedRow":row});
        assert!(panel.result(&ack).is_none());
        ack["threadId"] = json!("t");
        assert!(matches!(panel.result(&ack),Some(Navigation::New(ref id)) if id=="p"));
        assert_eq!(
            panel.undo.as_ref().unwrap().0.archived_at.as_deref(),
            Some("date")
        );
        let restore = panel.start(target, true, false).unwrap();
        assert_eq!(restore["value"]["archivedAt"], "date");
        assert!(panel.result(&json!({"requestId":restore["requestId"],"threadId":"t","projectId":"p","action":"restoreThread","ok":true})).is_none());
        assert!(panel.undo.is_none());
    }
}
