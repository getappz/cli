use crate::new_thread::request_id;
use eframe::egui;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Folder {
    name: String,
    full_path: String,
}

#[derive(Default)]
pub struct FolderPicker {
    pub visible: bool,
    path: String,
    entries: Vec<Folder>,
    browse_id: Option<String>,
    open_id: Option<String>,
    retry_id: Option<String>,
    error: Option<String>,
}

impl FolderPicker {
    pub fn browse(&mut self) -> Value {
        let id = request_id();
        self.visible = true;
        self.entries.clear();
        self.error = None;
        self.browse_id = Some(id.clone());
        json!({"type":"browseProject","value":{"requestId":id,"path":self.path}})
    }

    pub fn interrupt(&mut self) {
        if self.open_id.take().is_some() || self.browse_id.take().is_some() {
            self.browse_id = None;
            self.error = Some("Connection lost. Check the folder before retrying.".into());
        }
    }

    pub fn result(&mut self, event: &str, value: &Value) -> Option<String> {
        let id = value["requestId"].as_str()?;
        let pending = if event == "projectFolders" {
            &mut self.browse_id
        } else {
            &mut self.open_id
        };
        if pending.as_deref() != Some(id) {
            return None;
        }
        *pending = None;
        self.error = value["error"].as_str().map(str::to_owned);
        if self.error.is_some() {
            return None;
        }
        if event == "projectFolders" {
            match Vec::<Folder>::deserialize(&value["entries"]) {
                Ok(entries) => self.entries = entries,
                Err(_) => self.error = Some("Invalid project folder listing.".into()),
            }
            return None;
        }
        let project = value["projectId"].as_str()?.to_owned();
        *self = Self::default();
        Some(project)
    }

    pub fn show(&mut self, ui: &mut egui::Ui) -> Option<Value> {
        let mut command = None;
        ui.heading("Add project");
        ui.add_enabled_ui(self.open_id.is_none(), |ui| {
            let label = ui.label("Folder on the connected server");
            let field = ui
                .text_edit_singleline(&mut self.path)
                .labelled_by(label.id);
            if field.changed() {
                self.browse_id = None;
                self.retry_id = None;
                self.entries.clear();
                self.error = None;
            }
            if ui.button("Browse folders").clicked() {
                command = Some(self.browse());
            }
            if self.browse_id.is_some() {
                ui.weak("Loading folders...");
            }
            let mut chosen = None;
            egui::ScrollArea::vertical()
                .max_height(200.)
                .show(ui, |ui| {
                    for folder in &self.entries {
                        if ui.selectable_label(false, &folder.name).clicked() {
                            chosen = Some(folder.full_path.clone());
                        }
                    }
                });
            if let Some(path) = chosen {
                let separator = if path.contains('\\') { '\\' } else { '/' };
                self.path = format!("{}{separator}", path.trim_end_matches(['/', '\\']));
                self.retry_id = None;
                command = Some(self.browse());
            }
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.weak("A missing folder will be created when you add the project.");
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    *self = Self::default();
                }
                if ui
                    .add_enabled(
                        !self.path.trim().is_empty(),
                        egui::Button::new("Add project"),
                    )
                    .clicked()
                {
                    let id = self.retry_id.get_or_insert_with(request_id).clone();
                    self.open_id = Some(id.clone());
                    self.browse_id = None;
                    command = Some(
                        json!({"type":"openProject","value":{"requestId":id,"path":self.path}}),
                    );
                }
            });
        });
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_paths_and_closed_dialogs_cannot_apply() {
        let mut picker = FolderPicker::default();
        let old = picker.browse()["value"]["requestId"].clone();
        picker.path = "/work".into();
        let current = picker.browse()["value"]["requestId"].clone();
        picker.result("projectFolders", &json!({"requestId":old,"error":"stale"}));
        assert!(picker.error.is_none());
        picker.result(
            "projectFolders",
            &json!({"requestId":current,"entries":[{"name":"demo","fullPath":"/work/demo"}]}),
        );
        assert_eq!(picker.entries[0].name, "demo");
        picker.open_id = Some("open".into());
        picker.interrupt();
        assert!(
            picker
                .result(
                    "projectOpened",
                    &json!({"requestId":"open","projectId":"foreign"})
                )
                .is_none()
        );
    }
}
