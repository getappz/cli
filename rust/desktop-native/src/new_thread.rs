use crate::attachments::Images;
use crate::composer_drafts::{Drafts, Target};
use craft_behavior::Value as BoundValue;
use craft_ui_shell::{
    contract::{Bind, Entry, Props as _, Show as _},
    pickers::Select,
};
use eframe::egui;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const UNCONFIRMED: &str = "Creation was not confirmed. Refresh the workspace before starting another thread. Retrying this draft uses the same request.";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Selection {
    instance_id: String,
    model: String,
}

#[derive(Deserialize)]
struct Model {
    #[serde(flatten)]
    selection: Selection,
    label: String,
}

#[derive(Deserialize)]
struct Permission {
    id: String,
    label: String,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Options {
    project_id: String,
    #[serde(default)]
    models: Vec<Model>,
    default_selection: Option<Selection>,
    #[serde(default)]
    modes: std::collections::HashMap<String, Vec<Permission>>,
    default_mode: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Created {
    project_id: String,
    request_id: String,
    thread_id: Option<String>,
    error: Option<String>,
    #[serde(default)]
    uncertain: bool,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
struct Draft {
    image_revision: Option<String>,
    mode: Option<String>,
    project_id: String,
    prompt: String,
    selection: Selection,
}

#[derive(Default, Deserialize, Serialize)]
struct SavedDraft {
    #[serde(default)]
    explicit_model: bool,
    mode: Option<String>,
    prompt: String,
    selection: Option<Selection>,
    retry: Option<Request>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Request {
    draft: Draft,
    id: String,
}

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(0);

pub(crate) fn request_id() -> String {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    format!("native-{:x}-{epoch:x}-{sequence:x}", std::process::id())
}

#[derive(Default)]
pub struct Dialog {
    pub drafts: Drafts,
    explicit_model: bool,
    images: Images,
    modes: std::collections::HashMap<String, Vec<Permission>>,
    mode: Option<String>,
    default_mode: Option<String>,
    saved: std::collections::HashMap<String, SavedDraft>,
    opened: bool,
    project: Option<String>,
    prompt: String,
    selection: Option<Selection>,
    models: Vec<Model>,
    loading: bool,
    error: Option<String>,
    pending: Option<Request>,
    retry: Option<Request>,
}

impl Dialog {
    pub fn pump_images(&mut self, ctx: &egui::Context, can_upload: bool) {
        self.images.can_upload = can_upload;
        self.images.pump(ctx);
    }

    pub fn open(&mut self) {
        self.opened = true;
    }

    pub fn hide(&mut self) {
        self.opened = false;
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn is_open(&self) -> bool {
        self.opened
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn interrupt(&mut self) {
        if let Some(request) = self.pending.take() {
            self.remember_retry(request);
            self.error = Some(UNCONFIRMED.into());
        } else if self.loading {
            self.error =
                Some("Model choices were not received. Refresh models to try again.".into());
        }
        self.loading = false;
    }

    fn remember_retry(&mut self, request: Request) {
        if self.project.as_ref() == Some(&request.draft.project_id) {
            self.retry = Some(request);
        } else if let Some(saved) = self.saved.get_mut(&request.draft.project_id) {
            saved.retry = Some(request);
        }
    }

    fn save_draft(&self) {
        let Some(project) = &self.project else { return };
        let retry = self
            .pending
            .as_ref()
            .or(self.retry.as_ref())
            .filter(|r| {
                r.draft.image_revision.is_none()
                    && r.draft.prompt == self.prompt.trim()
                    && r.draft.project_id == *project
                    && self.selection.as_ref() == Some(&r.draft.selection)
            })
            .cloned();
        let value = (!self.prompt.is_empty()
            || self.explicit_model
            || self.mode.is_some()
            || retry.is_some())
        .then(|| {
            json!(SavedDraft {
                explicit_model: self.explicit_model,
                mode: self.mode.clone(),
                prompt: self.prompt.clone(),
                selection: self.selection.clone(),
                retry,
            })
        });
        self.drafts.put(Target::Project(project.clone()), value);
    }

    pub fn choose_project(&mut self, project_id: String) -> Value {
        if self.project.as_ref() != Some(&project_id) {
            self.save_draft();
            if let Some(old) = self.project.take() {
                self.saved.insert(
                    old,
                    SavedDraft {
                        explicit_model: self.explicit_model,
                        mode: self.mode.take(),
                        prompt: std::mem::take(&mut self.prompt),
                        selection: self.selection.take(),
                        retry: self.retry.take(),
                    },
                );
            }
            let saved = self
                .saved
                .remove(&project_id)
                .or_else(|| {
                    serde_json::from_value(self.drafts.get(&Target::Project(project_id.clone()))?)
                        .ok()
                })
                .unwrap_or_default();
            self.explicit_model = saved.explicit_model;
            self.mode = saved.mode;
            self.prompt = saved.prompt;
            self.selection = saved.selection;
            self.retry = saved.retry;
            self.project = Some(project_id);
        }
        self.models.clear();
        self.request_models()
    }

    fn request_models(&mut self) -> Value {
        self.loading = true;
        self.error = None;
        json!({"type": "threadOptions", "value": {"projectId": self.project}})
    }

    pub fn options(&mut self, options: Options) {
        if !self.loading || self.project.as_ref() != Some(&options.project_id) {
            return;
        }
        self.loading = false;
        self.models = options.models;
        if self
            .selection
            .as_ref()
            .is_some_and(|choice| !self.models.iter().any(|m| &m.selection == choice))
        {
            self.selection = None;
        }
        if self.selection.is_none() {
            self.selection = options
                .default_selection
                .filter(|choice| self.models.iter().any(|m| &m.selection == choice));
        }
        self.modes = options.modes;
        self.default_mode = options.default_mode;
        self.error = options.error;
    }

    fn offered_modes(&self) -> &[Permission] {
        self.selection
            .as_ref()
            .and_then(|m| self.modes.get(&m.instance_id))
            .map_or(&[], Vec::as_slice)
    }

    fn effective_mode(&self) -> Option<&str> {
        let modes = self.offered_modes();
        for selected in [self.mode.as_deref(), self.default_mode.as_deref()]
            .into_iter()
            .flatten()
        {
            if modes.iter().any(|m| m.id == selected && m.reason.is_none()) {
                return Some(selected);
            }
        }
        modes
            .iter()
            .find(|m| m.reason.is_none())
            .map(|m| m.id.as_str())
    }

    fn can_submit(&self) -> bool {
        self.pending.is_none()
            && (self.modes.is_empty() || self.effective_mode().is_some())
            && !self.loading
            && self.project.is_some()
            && self.project.as_deref().is_some_and(|key| {
                let has_images = self.images.has_images(key);
                !self.images.loading(key)
                    && (!has_images || self.images.can_upload)
                    && (has_images || !self.prompt.trim().is_empty())
            })
            && self
                .selection
                .as_ref()
                .is_some_and(|choice| self.models.iter().any(|m| &m.selection == choice))
    }

    fn submit(&mut self) -> Option<Value> {
        if !self.can_submit() {
            return None;
        }
        let project_id = self.project.clone()?;
        let draft = Draft {
            image_revision: self.images.revision(&project_id).map(str::to_owned),
            mode: self.effective_mode().map(str::to_owned),
            project_id,
            prompt: self.prompt.trim().into(),
            selection: self.selection.clone()?,
        };
        let id = self
            .retry
            .take()
            .filter(|previous| previous.draft == draft)
            .map_or_else(request_id, |previous| previous.id);
        let mut command = json!({
            "type": "createThread",
            "value": {
                "projectId": draft.project_id,
                "requestId": id,
                "prompt": draft.prompt,
                "instanceId": draft.selection.instance_id,
                "model": draft.selection.model,
            }
        });
        self.error = None;
        if let Some(mode) = &draft.mode {
            command["value"]["runtimeMode"] = json!(mode);
        }
        if let Some(images) = self.images.wire_images(&draft.project_id) {
            command["value"]["images"] = Value::Array(images);
        }
        self.pending = Some(Request { draft, id });
        self.save_draft();
        self.drafts.checkpoint();
        Some(command)
    }

    pub fn created(&mut self, result: Created) -> Option<String> {
        if !self.pending.as_ref().is_some_and(|request| {
            request.id == result.request_id && request.draft.project_id == result.project_id
        }) {
            return None;
        }
        let request = self.pending.take()?;
        if let Some(thread_id) = result.thread_id {
            self.saved.remove(&result.project_id);
            self.images.discard(&result.project_id);
            self.drafts
                .put(Target::Project(result.project_id.clone()), None);
            self.drafts.checkpoint();
            if self.project.as_ref() != Some(&result.project_id) {
                return Some(thread_id);
            }
            let saved = std::mem::take(&mut self.saved);
            let images = std::mem::take(&mut self.images);
            let drafts = self.drafts.clone();
            self.reset();
            self.drafts = drafts;
            self.saved = saved;
            self.images = images;
            return Some(thread_id);
        }
        if self.project.as_ref() != Some(&result.project_id) {
            if result.uncertain {
                // The text-only receipt was checkpointed before dispatch.
                self.remember_retry(request);
            } else {
                let target = Target::Project(result.project_id);
                if let Some(mut value) = self.drafts.get(&target) {
                    value["retry"] = Value::Null;
                    self.drafts.put(target, Some(value));
                }
            }
            return None;
        }
        if result.uncertain {
            self.remember_retry(request);
            self.error = Some(UNCONFIRMED.into());
        } else {
            self.error = result
                .error
                .or_else(|| Some("Thread creation failed.".into()));
        }
        self.save_draft();
        None
    }

    pub fn show(&mut self, ui: &mut egui::Ui, projects: &[(String, String)]) -> Option<Value> {
        if !self.opened {
            return None;
        }
        if self.pending.is_none()
            && self
                .project
                .as_ref()
                .is_some_and(|project| !projects.iter().any(|(id, _)| id == project))
        {
            self.save_draft();
            self.project = None;
            self.explicit_model = false;
            self.mode = None;
            self.prompt.clear();
            self.retry = None;
            self.selection = None;
            self.models.clear();
            self.loading = false;
            self.error = Some("The selected project is no longer available.".into());
        }
        let pending = self.pending.is_some();
        let mut command = None;
        ui.push_id("new-thread-draft", |ui| {
            ui.heading("New thread");
            ui.add_enabled_ui(!pending, |ui| {
                let entries: Vec<_> = projects
                    .iter()
                    .map(|(id, name)| Entry::new(Some(id.clone()), name.clone()))
                    .collect();
                if let Some(project) =
                    pick(ui, "Project", "Choose a project", &self.project, &entries)
                    && self.project.as_ref() != Some(&project)
                {
                    command = Some(self.choose_project(project));
                }
                if projects.is_empty() {
                    ui.weak("No existing projects are available.");
                }

                let models: Vec<_> = self
                    .models
                    .iter()
                    .map(|model| Entry::new(Some(model.selection.clone()), model.label.clone()))
                    .collect();
                ui.add_enabled_ui(!self.loading, |ui| {
                    if let Some(selection) = pick(
                        ui,
                        "Provider and model",
                        "Choose a ready model",
                        &self.selection,
                        &models,
                    ) {
                        self.explicit_model = true;
                        self.selection = Some(selection);
                        self.save_draft();
                    }
                    if self.project.is_some() && ui.button("Refresh models").clicked() {
                        command = Some(self.request_models());
                    }
                });
                if self.loading {
                    ui.weak("Loading ready models…");
                } else if self.project.is_some() && self.models.is_empty() && self.error.is_none() {
                    ui.weak("No ready models are available for this project.");
                }

                if let Some(project) = &self.project {
                    self.images.show(ui, project, true);
                }
                let input = ui.add(
                    egui::TextEdit::multiline(&mut self.prompt)
                        .id_salt(("first-message", self.project.as_deref()))
                        .return_key(egui::KeyboardShortcut::new(
                            egui::Modifiers::SHIFT,
                            egui::Key::Enter,
                        ))
                        .desired_rows(3)
                        .desired_width(f32::INFINITY)
                        .hint_text("Message"),
                );
                if input.changed() {
                    self.save_draft();
                }
                if input.has_focus() && self.can_submit() && crate::submit_enter(ui) {
                    command = self.submit();
                }
            });
            ui.label("Workspace: Project folder");
            let current = self.effective_mode();
            let title = self
                .offered_modes()
                .iter()
                .find(|m| Some(m.id.as_str()) == current)
                .map_or("Choose permissions", |m| m.label.as_str());
            let mut next = None;
            ui.add_enabled_ui(
                !pending && !self.loading && !self.offered_modes().is_empty(),
                |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Permissions");
                        ui.menu_button(title, |ui| {
                            for mode in self.offered_modes() {
                                let control = ui.add_enabled(
                                    mode.reason.is_none(),
                                    egui::Button::selectable(
                                        Some(mode.id.as_str()) == current,
                                        &mode.label,
                                    ),
                                );
                                if let Some(reason) = &mode.reason {
                                    control.on_disabled_hover_text(reason);
                                } else if control.clicked() {
                                    next = Some(mode.id.clone());
                                    ui.close();
                                }
                            }
                        });
                    });
                },
            );
            if let Some(mode) = next {
                self.mode = Some(mode);
                self.save_draft();
            }

            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!pending, egui::Button::new("Cancel"))
                    .clicked()
                {
                    self.opened = false;
                }
                if ui
                    .add_enabled(
                        self.can_submit(),
                        egui::Button::new(if pending { "Creating…" } else { "Send" }),
                    )
                    .clicked()
                {
                    command = self.submit();
                }
            });
        });
        command
    }
}

fn pick<T: BoundValue>(
    ui: &mut egui::Ui,
    label: &'static str,
    placeholder: &'static str,
    selected: &Option<T>,
    entries: &[Entry<Option<T>>],
) -> Option<T> {
    ui.label(label);
    Select::new(label, Bind::given(selected.clone()), entries)
        .placeholder(placeholder)
        .searchable()
        .enabled(!entries.is_empty())
        .show(ui)
        .events
        .committed()
        .cloned()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(project_id: &str) -> Options {
        serde_json::from_value(json!({
            "projectId": project_id,
            "models": [{"instanceId": "replay", "model": "showcase", "label": "Replay / Showcase"}],
            "defaultSelection": {"instanceId": "replay", "model": "showcase"},
        }))
        .unwrap()
    }

    #[test]
    fn provider_permissions_revalidate_default_choice_and_retry_identity() {
        let mut d = filled_dialog();
        let options = serde_json::from_value(json!({"projectId":"a","models":[{"instanceId":"replay","model":"showcase","label":"Replay"}],
          "defaultMode":"full-access","modes":{"replay":[{"id":"approval-required","label":"Supervised"},{"id":"auto","label":"Auto"},{"id":"full-access","label":"Full access","reason":"Managed policy"}]}
        })).unwrap();
        d.loading = true;
        d.options(options);
        let first = d.submit().unwrap();
        assert_eq!(first["value"]["runtimeMode"], "approval-required");
        d.interrupt();
        d.mode = Some("auto".into());
        let second = d.submit().unwrap();
        assert_eq!(second["value"]["runtimeMode"], "auto");
        assert_ne!(first["value"]["requestId"], second["value"]["requestId"]);
    }

    fn result(request: &Value, fields: Value) -> Created {
        let mut response = json!({
            "projectId": request["value"]["projectId"],
            "requestId": request["value"]["requestId"],
        });
        response
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        serde_json::from_value(response).unwrap()
    }

    fn filled_dialog() -> Dialog {
        let mut dialog = Dialog::default();
        dialog.open();
        dialog.choose_project("a".into());
        dialog.options(options("a"));
        dialog.selection = Some(dialog.models[0].selection.clone());
        dialog.prompt = "  First review  ".into();
        dialog
    }

    #[test]
    fn acknowledgement_after_switch_preserves_the_active_project_and_forgets_the_submitted_draft() {
        let mut d = filled_dialog();
        let request = d.submit().unwrap();
        d.choose_project("b".into());
        d.prompt = "other project".into();
        d.created(result(&request, json!({"threadId":"new"})));
        assert_eq!(d.prompt, "other project");
        d.choose_project("a".into());
        assert!(d.prompt.is_empty());
        d.choose_project("b".into());
        assert_eq!(d.prompt, "other project");
    }

    #[test]
    fn cold_project_draft_restores_text_choices_and_text_only_creation_identity() {
        let path = std::env::temp_dir().join(request_id());
        let location = craft_settings::Location::Dir(path.clone());
        let store = || Drafts::open(&location, &"a".repeat(64), &egui::Context::default());
        let mut first = filled_dialog();
        first.drafts = store();
        first.mode = Some("auto".into());
        first.explicit_model = true;
        let request = first.submit().unwrap();
        drop(first);
        let mut cold = Dialog {
            drafts: store(),
            ..Default::default()
        };
        cold.choose_project("b".into());
        assert!(cold.prompt.is_empty());
        cold.choose_project("a".into());
        assert_eq!(cold.prompt, "  First review  ");
        assert_eq!(cold.mode.as_deref(), Some("auto"));
        assert!(cold.explicit_model);
        cold.options(options("a"));
        let retry = cold.submit().unwrap();
        assert_eq!(request["value"]["requestId"], retry["value"]["requestId"]);
        cold.created(result(&retry, json!({"threadId":"new"})));
        drop(cold);
        assert!(store().get(&Target::Project("a".into())).is_none());
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn project_options_restore_the_configured_model_and_ignore_stale_projects() {
        let mut dialog = Dialog::default();
        assert_eq!(
            dialog.choose_project("b".into()),
            json!({"type": "threadOptions", "value": {"projectId": "b"}})
        );
        dialog.options(options("a"));
        assert!(dialog.loading && dialog.models.is_empty());
        dialog.options(options("b"));
        dialog.prompt = "Review".into();
        assert!(!dialog.loading && dialog.models.len() == 1);
        assert_eq!(dialog.selection.as_ref(), Some(&dialog.models[0].selection));
        dialog.choose_project("a".into());
        assert!(dialog.selection.is_none() && dialog.submit().is_none());
    }

    #[test]
    fn switching_projects_preserves_separate_unsent_prompts() {
        let mut dialog = filled_dialog();
        dialog.choose_project("b".into());
        assert!(dialog.prompt.is_empty());
        dialog.prompt = "Second project".into();
        dialog.choose_project("a".into());
        assert_eq!(dialog.prompt, "  First review  ");
        dialog.options(options("a"));
        let sent = dialog.submit().unwrap();
        dialog.created(result(&sent, json!({"threadId":"new"})));
        dialog.choose_project("b".into());
        assert_eq!(dialog.prompt, "Second project");
        dialog.reset();
        dialog.choose_project("b".into());
        assert!(dialog.prompt.is_empty());
    }

    #[test]
    fn submits_once_and_waits_for_the_matching_server_result() {
        let mut dialog = filled_dialog();
        let request = dialog.submit().unwrap();
        assert_eq!(
            request,
            json!({
                "type":"createThread",
                "value": {
                    "projectId":"a", "instanceId":"replay", "model":"showcase", "prompt":"First review",
                    "requestId": request["value"]["requestId"]
                }
            })
        );
        assert!(dialog.submit().is_none());
        let stale = serde_json::from_value(json!({
            "projectId":"b", "requestId": request["value"]["requestId"], "threadId": "stale",
        }))
        .unwrap();
        assert_eq!(dialog.created(stale), None);
        assert!(dialog.is_open() && dialog.submit().is_none());
        assert_eq!(
            dialog.created(result(&request, json!({"threadId": "created"}))),
            Some("created".into())
        );
        assert!(!dialog.is_open());
    }

    #[test]
    fn uncertain_creation_reuses_the_request_only_for_an_explicit_unchanged_retry() {
        let mut dialog = filled_dialog();
        let first = dialog.submit().unwrap();
        dialog.interrupt();
        assert_eq!(dialog.error.as_deref(), Some(UNCONFIRMED));
        assert_eq!(dialog.submit().unwrap(), first);
        dialog.created(result(
            &first,
            json!({"error": "Transport closed", "uncertain": true}),
        ));
        dialog.prompt = "Different".into();
        let changed = dialog.submit().unwrap();
        assert_ne!(changed["value"]["requestId"], first["value"]["requestId"]);
        dialog.created(result(&changed, json!({"error": "Access denied"})));
        assert_eq!(dialog.error.as_deref(), Some("Access denied"));
        assert!(dialog.is_open());
    }
}
