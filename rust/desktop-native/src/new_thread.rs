use craft_behavior::Value as BoundValue;
use craft_ui_shell::{
    contract::{Bind, Entry, Props as _, Show as _},
    pickers::Select,
};
use eframe::egui;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const UNCONFIRMED: &str = "Creation was not confirmed. Refresh the workspace before starting another thread. Retrying this draft uses the same request.";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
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
#[serde(rename_all = "camelCase")]
pub struct Options {
    project_id: String,
    #[serde(default)]
    models: Vec<Model>,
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

#[derive(PartialEq, Eq)]
struct Draft {
    project_id: String,
    title: String,
    selection: Selection,
}

struct Request {
    draft: Draft,
    id: String,
}

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(0);

fn request_id() -> String {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    format!("native-{:x}-{epoch:x}-{sequence:x}", std::process::id())
}

#[derive(Default)]
pub struct Dialog {
    opened: bool,
    project: Option<String>,
    title: String,
    selection: Option<Selection>,
    models: Vec<Model>,
    loading: bool,
    error: Option<String>,
    pending: Option<Request>,
    retry: Option<Request>,
}

impl Dialog {
    pub fn open(&mut self) {
        self.opened = true;
    }

    pub fn is_open(&self) -> bool {
        self.opened
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn interrupt(&mut self) {
        if let Some(request) = self.pending.take() {
            self.retry = Some(request);
            self.error = Some(UNCONFIRMED.into());
        } else if self.loading {
            self.error =
                Some("Model choices were not received. Refresh models to try again.".into());
        }
        self.loading = false;
    }

    fn choose_project(&mut self, project_id: String) -> Value {
        self.project = Some(project_id);
        self.selection = None;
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
        self.error = options.error;
    }

    fn can_submit(&self) -> bool {
        self.pending.is_none()
            && !self.loading
            && self.project.is_some()
            && !self.title.trim().is_empty()
            && self
                .selection
                .as_ref()
                .is_some_and(|choice| self.models.iter().any(|m| &m.selection == choice))
    }

    fn submit(&mut self) -> Option<Value> {
        if !self.can_submit() {
            return None;
        }
        let draft = Draft {
            project_id: self.project.clone()?,
            title: self.title.trim().into(),
            selection: self.selection.clone()?,
        };
        let id = self
            .retry
            .take()
            .filter(|previous| previous.draft == draft)
            .map_or_else(request_id, |previous| previous.id);
        let command = json!({
            "type": "createThread",
            "value": {
                "projectId": draft.project_id,
                "requestId": id,
                "title": draft.title,
                "instanceId": draft.selection.instance_id,
                "model": draft.selection.model,
            }
        });
        self.error = None;
        self.pending = Some(Request { draft, id });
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
            self.reset();
            return Some(thread_id);
        }
        if result.uncertain {
            self.retry = Some(request);
            self.error = Some(UNCONFIRMED.into());
        } else {
            self.error = result
                .error
                .or_else(|| Some("Thread creation failed.".into()));
        }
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
            self.project = None;
            self.selection = None;
            self.models.clear();
            self.loading = false;
            self.error = Some("The selected project is no longer available.".into());
        }
        let pending = self.pending.is_some();
        let mut command = None;
        let response = egui::Modal::new(egui::Id::unique("new-thread")).show(ui.ctx(), |ui| {
            ui.set_min_width(340.0);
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
                        self.selection = Some(selection);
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

                ui.label("Title");
                ui.text_edit_singleline(&mut self.title);
            });
            ui.label("Workspace: Project folder");
            ui.label("Permissions: Approval required");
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
                        egui::Button::new(if pending {
                            "Creating…"
                        } else {
                            "Create thread"
                        }),
                    )
                    .clicked()
                {
                    command = self.submit();
                }
            });
        });
        if !pending && self.pending.is_none() && response.should_close() {
            self.opened = false;
        }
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
        dialog.title = "  First review  ".into();
        dialog
    }

    #[test]
    fn project_options_do_not_choose_a_model_or_accept_stale_projects() {
        let mut dialog = Dialog::default();
        assert_eq!(
            dialog.choose_project("b".into()),
            json!({"type": "threadOptions", "value": {"projectId": "b"}})
        );
        dialog.options(options("a"));
        assert!(dialog.loading && dialog.models.is_empty());
        dialog.options(options("b"));
        dialog.title = "Review".into();
        assert!(!dialog.loading && dialog.models.len() == 1);
        assert!(dialog.submit().is_none());
        dialog.selection = Some(dialog.models[0].selection.clone());
        dialog.choose_project("a".into());
        assert!(dialog.selection.is_none() && dialog.submit().is_none());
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
                    "projectId":"a", "instanceId":"replay", "model":"showcase", "title":"First review",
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
        dialog.title = "Different".into();
        let changed = dialog.submit().unwrap();
        assert_ne!(changed["value"]["requestId"], first["value"]["requestId"]);
        dialog.created(result(&changed, json!({"error": "Access denied"})));
        assert_eq!(dialog.error.as_deref(), Some("Access denied"));
        assert!(dialog.is_open());
    }
}
