use craft_settings::{Location, Settings, SettingsStore};
use craft_theme::ModeChoice;
use craft_ui_patterns::patterns::preferences::{
    PageSpec, PrefValue, PreferencesModel, PreferencesPage, PreferencesState,
};
use craft_ui_shell::{contract::Bind, runtime::env::RootEnv};
use eframe::egui;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Device {
    mode: ModeChoice,
}
impl Default for Device {
    fn default() -> Self {
        Self {
            mode: ModeChoice::System,
        }
    }
}
impl Settings for Device {
    const APP_ID: &'static str = "t3-desktop-native";
    const SCHEMA_VERSION: u32 = 1;
}

type Values = BTreeMap<String, String>;
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    values: Values,
    environment: Values,
    can_write: bool,
}

#[derive(Default)]
struct Defaults {
    project: Option<String>,
    snapshot: Option<Snapshot>,
    draft: Values,
    pending: Option<String>,
    next: u64,
    error: Option<String>,
}

impl Defaults {
    fn request(&mut self, save: bool) -> Value {
        self.next += 1;
        let id = format!("defaults-{}", self.next);
        self.pending = Some(id.clone());
        self.error = None;
        if save && let Some(s) = &self.snapshot {
            let edits: Values = self
                .draft
                .iter()
                .filter(|(k, v)| s.values.get(*k) != Some(*v))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            return json!({"type":"saveDefaults","requestId":id,"value":{"projectId":self.project, "edits":edits,"expected":s.values}});
        }
        self.snapshot = None;
        self.draft.clear();
        json!({"type":"readDefaults","requestId":id,"value":{"projectId":self.project}})
    }
    fn receive(&mut self, v: &Value) {
        if self.pending.is_none()
            || self.pending.as_deref() != v["requestId"].as_str()
            || self.project.as_deref() != v["projectId"].as_str()
        {
            return;
        }
        self.pending = None;
        if let Some(reason) = v["error"].as_str() {
            self.error = Some(reason.to_owned());
        } else if let Ok(snapshot) = Snapshot::deserialize(v) {
            self.draft = snapshot.values.clone();
            self.snapshot = Some(snapshot);
            self.error = None;
        } else {
            self.error = Some("Could not read the settings response.".into());
        }
    }
    fn show(&mut self, ui: &mut egui::Ui, projects: &[(String, String)]) -> Option<Value> {
        let old = self.project.clone();
        let current = projects
            .iter()
            .find(|(id, _)| Some(id) == self.project.as_ref())
            .map_or(
                if self.project.is_some() {
                    "Unavailable project"
                } else {
                    "This server"
                },
                |(_, title)| title,
            );
        ui.add_enabled_ui(self.pending.is_none(), |ui| {
            egui::ComboBox::from_label("Apply to")
                .selected_text(current)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.project, None, "This server");
                    for (id, title) in projects {
                        ui.selectable_value(&mut self.project, Some(id.clone()), title);
                    }
                });
        });
        if self.project != old
            || (self.pending.is_none() && self.snapshot.is_none() && self.error.is_none())
        {
            return Some(self.request(false));
        }
        if let Some(message) = &self.error {
            ui.label(message);
        }
        if let Some(snapshot) = &self.snapshot {
            if !snapshot.can_write {
                ui.weak("Read only for this connection.");
            }
            ui.add_enabled_ui(
                snapshot.can_write && self.pending.is_none() && self.error.is_none(),
                |ui| {
                    for (key, label, choices) in ROWS {
                        let Some(value) = self.draft.get_mut(*key) else {
                            continue;
                        };
                        let inherited = snapshot
                            .environment
                            .get(*key)
                            .map(|id| choice(choices, id))
                            .unwrap_or("Unavailable");
                        let inherit = format!("Use server default ({inherited})");
                        let selected = if value == "inherit" {
                            &inherit
                        } else {
                            choice(choices, value)
                        };
                        egui::ComboBox::from_label(*label)
                            .selected_text(selected)
                            .show_ui(ui, |ui| {
                                if self.project.is_some() {
                                    ui.selectable_value(value, "inherit".into(), &inherit);
                                }
                                for (id, title) in *choices {
                                    if self.project.is_none() || *id != "default" {
                                        ui.selectable_value(value, (*id).into(), *title);
                                    }
                                }
                            });
                    }
                },
            );
            let dirty = self.draft != snapshot.values;
            let mut save = false;
            ui.horizontal(|ui| {
                save = ui
                    .add_enabled(
                        snapshot.can_write
                            && dirty
                            && self.error.is_none()
                            && self.pending.is_none(),
                        egui::Button::new("Save defaults"),
                    )
                    .clicked();
                if ui
                    .add_enabled(
                        dirty && self.pending.is_none(),
                        egui::Button::new("Cancel edits"),
                    )
                    .clicked()
                {
                    self.draft = snapshot.values.clone();
                }
            });
            if save {
                return Some(self.request(true));
            }
        }
        if self.pending.is_some() {
            ui.spinner();
        } else if ui.button("Reload").clicked() {
            return Some(self.request(false));
        }
        None
    }
}
type Choices = &'static [(&'static str, &'static str)];
const ON_OFF: Choices = &[("off", "Off"), ("on", "On")];
const ROWS: &[(&str, &str, Choices)] = &[
    ("defaultAutoPull", "Automatically pull", ON_OFF),
    (
        "removeAgentCreditsOnMerge",
        "Remove agent credits when merging",
        ON_OFF,
    ),
    (
        "pullRequestMergeMethod",
        "Default pull request merge method",
        &[
            ("last", "Last selected"),
            ("merge", "Merge commit"),
            ("squash", "Squash"),
            ("rebase", "Rebase"),
        ],
    ),
    (
        "worktreeSubmodules",
        "Worktree submodules",
        &[
            ("default", "Use project file or built-in default"),
            ("recursive", "Recursive"),
            ("top-level", "Top level"),
            ("none", "None"),
        ],
    ),
];
fn choice(choices: Choices, id: &str) -> &'static str {
    choices
        .iter()
        .find(|(value, _)| *value == id)
        .map_or("Unavailable", |(_, label)| label)
}

pub struct Panel {
    pub visible: bool,
    page: PreferencesState,
    device: SettingsStore<Device>,
    saved_mode: ModeChoice,
    draft_mode: ModeChoice,
    message: Option<String>,
    defaults: Defaults,
    providers: crate::providers::Providers,
}
impl Panel {
    pub fn new(location: Location) -> Self {
        let (device, _) = SettingsStore::<Device>::open(location);
        let mode = device.get().mode;
        Self {
            visible: false,
            page: Default::default(),
            device,
            saved_mode: mode,
            draft_mode: mode,
            message: None,
            defaults: Default::default(),
            providers: Default::default(),
        }
    }
    pub fn root(&self) -> RootEnv {
        RootEnv::default().mode(self.saved_mode)
    }
    pub fn clear_connection(&mut self) {
        let next = self.defaults.next;
        self.defaults = Defaults {
            next,
            ..Default::default()
        };
        self.providers.interrupt();
        self.providers = Default::default();
        self.visible = false;
        self.draft_mode = self.saved_mode;
    }
    pub fn receive(&mut self, kind: &str, v: &Value) {
        if kind == "providerSettings" {
            self.providers.receive(v);
        } else {
            self.defaults.receive(v);
        }
    }
    fn apply(&mut self, ctx: &egui::Context) {
        if self.device.is_read_only() {
            self.message = Some("Device settings are read only.".into());
            return;
        }
        self.device.update(|device| device.mode = self.draft_mode);
        if self.device.flush().is_err() {
            self.device.update(|device| device.mode = self.saved_mode);
            self.message = Some("Could not save device appearance.".into());
            return;
        }
        self.saved_mode = self.draft_mode;
        ctx.request_repaint();
        self.message = None;
    }
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        projects: &[(String, String)],
        connected: bool,
    ) -> Option<Value> {
        if ui.button("Back to workspace").clicked() {
            self.visible = false;
            self.draft_mode = self.saved_mode;
            if let Some(snapshot) = &self.defaults.snapshot {
                self.defaults.draft = snapshot.values.clone();
            }
            return None;
        }
        let mut page = std::mem::take(&mut self.page);
        let mut body = Body {
            panel: self,
            projects,
            connected,
            command: None,
        };
        PreferencesPage::new(Bind::bound(&mut page)).show(ui, &mut body);
        let command = body.command;
        self.page = page;
        command
    }
}
struct Body<'a> {
    panel: &'a mut Panel,
    projects: &'a [(String, String)],
    connected: bool,
    command: Option<Value>,
}
impl PreferencesModel for Body<'_> {
    fn pages(&self) -> Vec<PageSpec<'_>> {
        vec![
            PageSpec::custom("appearance", "Appearance")
                .keywords("device theme light dark system")
                .resettable(false),
            PageSpec::custom("defaults", "Project defaults")
                .keywords("server checkout source control git merge submodules")
                .resettable(false),
            PageSpec::custom("providers", "Providers")
                .keywords("agent model setup authentication")
                .resettable(false),
        ]
    }
    fn set(&mut self, _: &str, _: PrefValue) {}
    fn reset_page(&mut self, _: &str) {}
    fn custom_row(&mut self, _: &mut egui::Ui, _: &str) -> bool {
        false
    }
    fn custom_page(&mut self, ui: &mut egui::Ui, page: &str) -> bool {
        let panel = &mut self.panel;
        match page {
            "appearance" => {
                ui.label("Appearance on this device");
                ui.horizontal(|ui| {
                    for (mode, label) in [
                        (ModeChoice::System, "System"),
                        (ModeChoice::Light, "Light"),
                        (ModeChoice::Dark, "Dark"),
                    ] {
                        ui.selectable_value(&mut panel.draft_mode, mode, label);
                    }
                });
                ui.add_enabled_ui(panel.draft_mode != panel.saved_mode, |ui| {
                    ui.horizontal(|ui| {
                        if ui.button("Apply appearance").clicked() {
                            panel.apply(ui.ctx());
                        }
                        if ui.button("Cancel edits").clicked() {
                            panel.draft_mode = panel.saved_mode;
                            panel.message = None;
                        }
                    });
                });
                if let Some(message) = &panel.message {
                    ui.label(message);
                }
            }
            _ if !self.connected => {
                ui.label("Connect to a server to view these settings.");
            }
            "defaults" => {
                if let Some(command) = panel.defaults.show(ui, self.projects) {
                    self.command = Some(command);
                }
            }
            "providers" => {
                if let Some(command) = panel.providers.show(ui) {
                    self.command = Some(command);
                }
            }
            _ => {}
        }
        false
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn applying_device_appearance_survives_a_new_session() {
        let directory = std::env::temp_dir().join(format!(
            "t3-native-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let location = Location::Dir(directory.clone());
        let mut panel = Panel::new(location.clone());
        panel.draft_mode = ModeChoice::Dark;
        panel.apply(&egui::Context::default());
        assert!(panel.message.is_none());
        assert_eq!(Panel::new(location).root().mode, ModeChoice::Dark);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn cancelled_appearance_stays_local_and_scope_changes_ignore_old_results() {
        let mut panel = Panel::new(Location::Memory);
        panel.draft_mode = ModeChoice::Dark;
        panel.clear_connection();
        assert_eq!(panel.draft_mode, ModeChoice::System);
        assert_eq!(panel.device.get().mode, ModeChoice::System);
        let old = panel.defaults.request(false);
        panel.clear_connection();
        let new = panel.defaults.request(false);
        assert_ne!(old["requestId"], new["requestId"]);
        panel.receive("settingsDefaults",&json!({"requestId":old["requestId"],"projectId":null,"canWrite":true,"environment":{},"values":{}}));
        assert!(panel.defaults.snapshot.is_none());
    }
}
