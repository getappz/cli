use craft_ui_shell::{
    choice::Checkbox,
    contract::{Bind, Entry, Props as _, Show as _},
    pickers::Select,
};
use eframe::egui;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Provider {
    instance_id: String,
    display_name: String,
    version: String,
    revision: String,
    label: String,
    binary_path: Option<String>,
    enabled: bool,
    allowed: bool,
    status: String,
    installed: bool,
    auth_status: String,
    auth_method: String,
    install_advertised: bool,
    can_install: bool,
    can_authenticate: bool,
    can_logout: bool,
    documentation_url: Option<String>,
    model_count: usize,
}

impl Provider {
    fn headline(&self) -> &'static str {
        if !self.allowed {
            "Restricted by environment policy"
        } else if !self.enabled || self.status == "disabled" {
            "Disabled"
        } else if self.status == "checking" {
            "Waiting for a health check"
        } else if !self.installed {
            "CLI not found"
        } else if self.auth_status == "unauthenticated" {
            "Not authenticated"
        } else if self.status == "warning" {
            "Needs attention"
        } else if self.status == "error" {
            "Unavailable"
        } else if self.auth_status == "authenticated" {
            "Authenticated"
        } else {
            "Available"
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    rows: Vec<Provider>,
    can_manage: bool,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Install {
    phase: String,
    operation_id: Option<String>,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    installed_version: Option<String>,
    can_remove: bool,
}

impl Install {
    fn active(&self) -> bool {
        matches!(
            self.phase.as_str(),
            "downloading" | "extracting" | "verifying"
        )
    }
}

#[derive(Clone, Deserialize)]
struct Method {
    id: String,
    name: String,
}

#[derive(Clone, Deserialize)]
struct Field {
    name: String,
    label: String,
    secret: bool,
}

#[derive(Clone, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Interaction {
    Browser {
        id: String,
        url: Option<String>,
        requires_consent: bool,
        accepts_callback: Option<bool>,
    },
    DeviceCode {
        url: Option<String>,
        user_code: String,
    },
    Credentials {
        id: String,
        fields: Vec<Field>,
    },
    Terminal {
        id: String,
        output: String,
    },
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Auth {
    phase: String,
    flow_id: Option<String>,
    authorization_url: Option<String>,
    methods: Option<Vec<Method>>,
    interaction: Option<Interaction>,
}

impl Auth {
    fn active(&self) -> bool {
        matches!(self.phase.as_str(), "starting" | "waiting" | "verifying")
    }

    fn credential_key(&self) -> Option<(&str, &str)> {
        let flow = self.flow_id.as_deref()?;
        match self.interaction.as_ref()? {
            Interaction::Credentials { id, .. } | Interaction::Browser { id, .. } => {
                Some((flow, id))
            }
            _ => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    kind: String,
    request_id: String,
    instance_id: Option<String>,
    snapshot: Option<Snapshot>,
    state: Option<Value>,
    error: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct Draft {
    revision: String,
    label: String,
    enabled: bool,
    binary_path: Option<String>,
}

impl From<&Provider> for Draft {
    fn from(provider: &Provider) -> Self {
        Self {
            revision: provider.revision.clone(),
            label: provider.label.clone(),
            enabled: provider.enabled,
            binary_path: provider.binary_path.clone(),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Confirm {
    RemoveRuntime,
    SignOut,
}

struct Pending {
    id: String,
    after_success: Option<String>,
}

#[derive(Default)]
pub struct Providers {
    snapshot: Snapshot,
    initialized: bool,
    opened: Option<String>,
    draft: Option<Draft>,
    pending: Option<Pending>,
    watch: Option<(String, String)>,
    install: Option<Install>,
    auth: Option<Auth>,
    method: Option<String>,
    inputs: HashMap<String, String>,
    callback: String,
    login_terminal: Option<(String, vt100::Parser)>,
    confirm: Option<Confirm>,
    browser: Option<String>,
    error: Option<String>,
}

impl Providers {
    pub fn interrupt(&mut self) {
        *self = Self::default();
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot, preserve_draft: bool) {
        let dirty = self
            .draft
            .as_ref()
            .zip(self.current())
            .is_some_and(|(draft, row)| *draft != Draft::from(row));
        let selected = self.opened.as_deref();
        let row = snapshot
            .rows
            .iter()
            .find(|row| Some(row.instance_id.as_str()) == selected)
            .or_else(|| snapshot.rows.first());
        let id = row.map(|provider| provider.instance_id.clone());
        if !preserve_draft || !dirty || id != self.opened || !snapshot.can_manage {
            self.draft = row.map(Draft::from);
        }
        if id != self.opened
            || row.is_some_and(|row| !row.allowed)
            || (self.snapshot.can_manage && !snapshot.can_manage)
        {
            self.clear_setup();
        }
        self.opened = id;
        self.snapshot = snapshot;
    }

    fn clear_setup(&mut self) {
        self.watch = None;
        self.install = None;
        self.auth = None;
        self.inputs.clear();
        self.callback.clear();
        self.method = None;
        self.confirm = None;
        self.browser = None;
        self.login_terminal = None;
    }

    pub fn receive(&mut self, value: &Value) {
        let Ok(event) = Event::deserialize(value.get("value").unwrap_or(value)) else {
            return;
        };
        if event.kind == "snapshot" && self.initialized {
            if let Some(snapshot) = event.snapshot {
                self.apply_snapshot(snapshot, true);
            }
            if let Some(error) = event.error {
                self.error = Some(error);
            }
            return;
        }
        if event.kind == "reply" {
            let Some(pending) = self
                .pending
                .take_if(|pending| pending.id == event.request_id)
            else {
                return;
            };
            self.error = event.error;
            if self.error.is_none() {
                self.browser = pending.after_success;
                if let Some(snapshot) = event.snapshot {
                    self.apply_snapshot(snapshot, false);
                }
            }
            return;
        }
        if !self.watch.as_ref().is_some_and(|(request, instance)| {
            request == &event.request_id && Some(instance) == event.instance_id.as_ref()
        }) {
            return;
        }
        if let Some(error) = event.error {
            self.error = Some(error);
            return;
        }
        let Some(state) = event.state else {
            return;
        };
        match event.kind.as_str() {
            "install" => self.install = Install::deserialize(state).ok(),
            "auth" => {
                let auth = Auth::deserialize(state).ok();
                if !auth.as_ref().is_some_and(Auth::active)
                    || self.auth.as_ref().and_then(Auth::credential_key)
                        != auth.as_ref().and_then(Auth::credential_key)
                {
                    self.inputs.clear();
                    self.callback.clear();
                }
                self.auth = auth;
            }
            _ => {}
        }
    }

    fn command(&mut self, action: &str, mut args: Value) -> Value {
        let id = crate::new_thread::request_id();
        if action == "watch"
            && let Some(instance) = &self.opened
        {
            self.watch = Some((id.clone(), instance.clone()));
        }
        args["action"] = json!(action);
        args["requestId"] = json!(id);
        if let Some(instance) = &self.opened {
            args["instanceId"] = json!(instance);
        }
        self.pending = Some(Pending {
            id,
            after_success: None,
        });
        self.error = None;
        json!({"type":"providerSettings", "value":args})
    }

    pub fn show(&mut self, ui: &mut egui::Ui) -> Option<Value> {
        if !self.initialized {
            self.initialized = true;
            return Some(self.command("read", json!({})));
        }
        if let Some(url) = self.browser.take() {
            ui.ctx().open_url(egui::OpenUrl::new_tab(url));
        }
        let busy = self.pending.is_some();
        if ui
            .add_enabled(!busy, egui::Button::new("Refresh providers"))
            .clicked()
        {
            self.clear_setup();
            return Some(self.command("refresh", json!({})));
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if busy {
            ui.spinner();
        }
        if self.snapshot.rows.is_empty() {
            if !busy && self.error.is_none() {
                ui.label("No configured providers on this server.");
            }
            return None;
        }
        if !self.snapshot.can_manage {
            ui.weak("Provider changes require providers:manage.");
        }
        let selection = ui
            .add_enabled_ui(!busy, |ui| {
                let entries: Vec<_> = self
                    .snapshot
                    .rows
                    .iter()
                    .map(|provider| {
                        Entry::new(
                            Some(provider.instance_id.clone()),
                            provider.display_name.clone(),
                        )
                    })
                    .collect();
                select(ui, "Provider", &self.opened, &entries)
            })
            .inner;
        if let Some(selection) = selection
            && self.opened.as_ref() != Some(&selection)
        {
            self.opened = Some(selection);
            self.clear_setup();
            self.draft = self.current().map(Draft::from);
            return Some(self.command("watch", json!({})));
        }
        let row = self.current()?.clone();
        if row.allowed
            && self.watch.is_none()
            && !busy
            && (row.install_advertised || row.can_authenticate || row.can_logout)
        {
            return Some(self.command("watch", json!({})));
        }
        ui.horizontal_wrapped(|ui| {
            ui.strong(row.headline());
            if !row.version.is_empty() {
                ui.weak(&row.version);
            }
            if !row.auth_method.is_empty() {
                ui.weak(&row.auth_method);
            }
            ui.weak(format!("{} models", row.model_count));
        });
        if let Some(url) = &row.documentation_url
            && ui.button("Provider documentation").clicked()
        {
            ui.ctx().open_url(egui::OpenUrl::new_tab(url.clone()));
        }
        let can_manage = self.snapshot.can_manage && row.allowed;
        if can_manage && let Some(command) = self.show_config(ui, &row, busy) {
            return Some(command);
        }
        if let Some(command) = self.show_runtime(ui, &row, busy || !can_manage) {
            return Some(command);
        }
        if can_manage {
            if let Some(command) = self.show_auth(ui, &row, busy) {
                return Some(command);
            }
            return self.show_confirmation(ui, &row, busy);
        }
        None
    }

    fn current(&self) -> Option<&Provider> {
        self.snapshot
            .rows
            .iter()
            .find(|row| Some(&row.instance_id) == self.opened.as_ref())
    }

    fn show_config(&mut self, ui: &mut egui::Ui, row: &Provider, busy: bool) -> Option<Value> {
        let draft = self.draft.get_or_insert_with(|| Draft::from(row));
        let save = ui
            .add_enabled_ui(!busy, |ui| {
                ui.separator();
                ui.strong("Configuration");
                let check = Checkbox::new(Bind::given(draft.enabled)).label("Enabled");
                if let Some(enabled) = check.show(ui).events.committed().copied() {
                    draft.enabled = enabled;
                }
                let name = ui.label("Display name");
                ui.add(egui::TextEdit::singleline(&mut draft.label).char_limit(255))
                    .labelled_by(name.id);
                if let Some(path) = draft.binary_path.as_mut() {
                    let label = ui.label("Executable path on the server");
                    ui.add(egui::TextEdit::singleline(path).char_limit(4096))
                        .labelled_by(label.id);
                }
                ui.add_enabled(
                    *draft != Draft::from(row),
                    egui::Button::new("Save configuration"),
                )
                .clicked()
            })
            .inner;
        if !save {
            return None;
        }
        let mut input =
            json!({"revision":draft.revision, "label":draft.label, "enabled":draft.enabled});
        if let Some(path) = draft.binary_path.as_ref() {
            input["binaryPath"] = json!(path);
        }
        Some(self.command("save", input))
    }

    fn show_runtime(&mut self, ui: &mut egui::Ui, row: &Provider, busy: bool) -> Option<Value> {
        let install = self.install.as_ref()?;
        ui.separator();
        ui.strong("Runtime");
        match install.phase.as_str() {
            "downloading" => {
                if let Some(total) = install.total_bytes.filter(|total| *total > 0) {
                    ui.add(
                        egui::ProgressBar::new(install.downloaded_bytes as f32 / total as f32)
                            .show_percentage(),
                    );
                } else {
                    ui.label(format!(
                        "{} MiB downloaded",
                        install.downloaded_bytes / (1024 * 1024)
                    ));
                }
            }
            "extracting" => {
                ui.label("Extracting runtime…");
            }
            "verifying" => {
                ui.label("Checking runtime…");
            }
            "failed" => {
                ui.label("Installation failed.");
            }
            _ => {
                if let Some(version) = &install.installed_version {
                    ui.label(version);
                } else if row.installed {
                    ui.label("Installed");
                } else {
                    ui.label("Runtime unavailable");
                }
            }
        }
        let auth_idle = !self.auth.as_ref().is_some_and(Auth::active);
        if install.active()
            && let Some(id) = &install.operation_id
            && ui
                .add_enabled(!busy, egui::Button::new("Cancel download"))
                .clicked()
        {
            return Some(self.command("cancelInstall", json!({"operationId":id})));
        }
        if !install.active()
            && row.can_install
            && !row.installed
            && install.installed_version.is_none()
            && ui
                .add_enabled(
                    row.enabled && !busy && auth_idle,
                    egui::Button::new("Install runtime"),
                )
                .clicked()
        {
            return Some(self.command("install", json!({})));
        }
        if install.can_remove
            && ui
                .add_enabled(
                    !install.active() && !busy && auth_idle,
                    egui::Button::new("Remove downloaded runtime"),
                )
                .clicked()
        {
            self.confirm = Some(Confirm::RemoveRuntime);
        }
        None
    }

    fn show_auth(&mut self, ui: &mut egui::Ui, row: &Provider, busy: bool) -> Option<Value> {
        let auth = self.auth.as_ref()?;
        let flow = auth.flow_id.clone();
        let phase = auth.phase.as_str();
        let active = auth.active();
        let signed_in = row.auth_status == "authenticated" || phase == "succeeded";
        let url = auth.authorization_url.clone();
        let interaction = auth.interaction.clone();
        let methods = auth.methods.clone();
        ui.separator();
        ui.strong("Account");
        if active {
            ui.label(match phase {
                "starting" => "Starting sign-in…",
                "verifying" => "Checking your account…",
                _ => "Complete sign-in",
            });
            if let Some(available) = flow.as_deref()
                && ui
                    .add_enabled(!busy, egui::Button::new("Cancel sign-in"))
                    .clicked()
            {
                return Some(self.command("cancelSignIn", json!({"flowId":available})));
            }
            return self.show_interaction(ui, flow, interaction, url, busy);
        }
        self.login_terminal = None;
        if signed_in {
            ui.label("Signed in");
        } else if phase == "failed" {
            ui.label("Sign-in failed.");
        } else {
            ui.label("Sign in to use this provider.");
        }
        if let Some(methods) = methods.as_ref().filter(|methods| methods.len() > 1) {
            let entries: Vec<_> = methods
                .iter()
                .map(|method| Entry::new(Some(method.id.clone()), method.name.clone()))
                .collect();
            if let Some(next) = select(ui, "Sign-in method", &self.method, &entries) {
                self.method = Some(next);
            }
        }
        let install_idle = !self.install.as_ref().is_some_and(Install::active);
        if row.can_authenticate
            && methods.as_ref().is_none_or(|methods| !methods.is_empty())
            && ui
                .add_enabled(
                    row.enabled && row.installed && install_idle && !busy,
                    egui::Button::new(if signed_in {
                        "Change account"
                    } else {
                        "Sign in"
                    }),
                )
                .clicked()
        {
            let mut input = json!({});
            if let Some(method) = self.method.as_ref().filter(|choice| {
                methods
                    .as_ref()
                    .is_some_and(|methods| methods.iter().any(|method| &method.id == *choice))
            }) {
                input["methodId"] = json!(method);
            }
            return Some(self.command("signIn", input));
        }
        if signed_in
            && row.can_logout
            && ui
                .add_enabled(!busy, egui::Button::new("Sign out"))
                .clicked()
        {
            self.confirm = Some(Confirm::SignOut);
        }
        None
    }

    fn show_interaction(
        &mut self,
        ui: &mut egui::Ui,
        flow: Option<String>,
        interaction: Option<Interaction>,
        url: Option<String>,
        busy: bool,
    ) -> Option<Value> {
        let flow = flow?;
        match interaction {
            Some(Interaction::Browser {
                id,
                url,
                requires_consent,
                accepts_callback,
            }) => {
                if let Some(url) = url.filter(|url| is_web_address(url))
                    && ui
                        .add_enabled(!busy, egui::Button::new("Open sign-in page"))
                        .clicked()
                {
                    if !requires_consent {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                    } else {
                        let command = self.command(
                            "answer",
                            json!({"flowId":flow, "interactionId":id,
                            "response":{"type":"browser","action":"accept"}}),
                        );
                        if let Some(pending) = self.pending.as_mut() {
                            pending.after_success = Some(url);
                        }
                        return Some(command);
                    }
                }
                if accepts_callback == Some(true) {
                    let label = ui.label("Callback URL");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.callback)
                            .password(true)
                            .char_limit(16_384),
                    )
                    .labelled_by(label.id);
                    if ui
                        .add_enabled(
                            !busy && !self.callback.trim().is_empty(),
                            egui::Button::new("Complete sign-in"),
                        )
                        .clicked()
                    {
                        let callback = std::mem::take(&mut self.callback);
                        return Some(
                            self.command(
                                "complete",
                                json!({"flowId":flow, "callbackUrl":callback}),
                            ),
                        );
                    }
                }
            }
            Some(Interaction::DeviceCode { url, user_code }) => {
                ui.label("Device code");
                if ui.button("Copy device code").clicked() {
                    ui.ctx().copy_text(user_code);
                }
                open_sign_in(ui, url, busy);
            }
            Some(Interaction::Credentials { id, fields }) => {
                for field in &fields {
                    let label = ui.label(&field.label);
                    ui.add(
                        egui::TextEdit::singleline(
                            self.inputs.entry(field.name.clone()).or_default(),
                        )
                        .password(field.secret)
                        .char_limit(16_384),
                    )
                    .labelled_by(label.id);
                }
                if ui
                    .add_enabled(
                        !busy
                            && fields.iter().all(|f| {
                                self.inputs
                                    .get(&f.name)
                                    .is_some_and(|value| !value.is_empty())
                            }),
                        egui::Button::new("Connect"),
                    )
                    .clicked()
                {
                    let values = std::mem::take(&mut self.inputs);
                    return Some(self.command(
                        "answer",
                        json!({"flowId":flow,"interactionId":id,
                        "response":{"type":"credentials","values":values}}),
                    ));
                }
            }
            Some(Interaction::Terminal { id, output }) => {
                let (previous, screen) = self
                    .login_terminal
                    .get_or_insert_with(|| (String::new(), vt100::Parser::new(12, 70, 0)));
                if previous != &output {
                    *screen = vt100::Parser::new(12, 70, 0);
                    screen.process(output.as_bytes());
                    *previous = output;
                }
                let input = ui
                    .add_enabled_ui(!busy, |ui| {
                        crate::terminal_view::show(ui, screen.screen(), (12, 70))
                    })
                    .inner;
                if !busy && !input.is_empty() {
                    let data = input.concat();
                    if data.encode_utf16().count() > 4096 {
                        self.error = Some(
                            "Paste at most 4,096 characters into the sign-in terminal at once."
                                .into(),
                        );
                        return None;
                    }
                    return Some(self.command(
                        "answer",
                        json!({"flowId":flow,"interactionId":id,
                        "response":{"type":"terminal","data":data}}),
                    ));
                }
            }
            None => open_sign_in(ui, url, busy),
        }
        None
    }

    fn show_confirmation(
        &mut self,
        ui: &mut egui::Ui,
        row: &Provider,
        busy: bool,
    ) -> Option<Value> {
        let choice = self.confirm?;
        let (prompt, label, action) = match choice {
            Confirm::RemoveRuntime => (
                "Remove the downloaded runtime? Sign-in and thread history are kept.",
                "Remove runtime",
                "removeInstall",
            ),
            Confirm::SignOut => (
                "Sign out on this server? Running threads that share this sign-in will stop.",
                "Sign out",
                "signOut",
            ),
        };
        let mut confirmed = false;
        let mut cancelled = false;
        egui::Window::new(format!("Confirm {}", row.display_name))
            .id(egui::Id::unique("provider-confirmation"))
            .collapsible(false)
            .resizable(false)
            .show(ui.ctx(), |ui| {
                ui.label(prompt);
                ui.horizontal(|ui| {
                    cancelled = ui.button("Cancel").clicked();
                    confirmed = ui.add_enabled(!busy, egui::Button::new(label)).clicked();
                });
            });
        if confirmed || cancelled {
            self.confirm = None;
        }
        confirmed.then(|| self.command(action, json!({"confirmed":true})))
    }
}

fn is_web_address(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

fn open_sign_in(ui: &mut egui::Ui, url: Option<String>, busy: bool) {
    if let Some(url) = url.filter(|url| is_web_address(url))
        && ui
            .add_enabled(!busy, egui::Button::new("Open sign-in page"))
            .clicked()
    {
        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
    }
}

fn select(
    ui: &mut egui::Ui,
    label: &'static str,
    value: &Option<String>,
    entries: &[Entry<Option<String>>],
) -> Option<String> {
    ui.label(label);
    Select::new(label, Bind::given(value.clone()), entries)
        .placeholder(label)
        .searchable()
        .show(ui)
        .events
        .committed()
        .cloned()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(revision: &str, label: &str) -> Snapshot {
        Snapshot::deserialize(json!({
            "canManage":true,
            "rows":[{
                "instanceId":"fixture","displayName":"Fixture", "version":"","revision":revision,
                "label":label,"binaryPath":null,"enabled":true,"allowed":true,
                "status":"ready","installed":true,"authStatus":"unknown","authMethod":"",
                "installAdvertised":false,"canInstall":false,"canAuthenticate":true,
                "canLogout":false,"documentationUrl":null,"modelCount":1
            }]
        }))
        .unwrap()
    }

    #[test]
    fn provider_health_updates_keep_the_original_edit_revision() {
        let mut settings = Providers::default();
        settings.apply_snapshot(snapshot("initial", "Old label"), false);
        settings.draft.as_mut().unwrap().label = "My edit".into();
        settings.apply_snapshot(snapshot("new-server-revision", "Changed remotely"), true);
        let draft = settings.draft.unwrap();
        assert_eq!(draft.label, "My edit");
        assert_eq!(draft.revision, "initial");
    }

    #[test]
    fn newer_or_closed_auth_watch_rejects_stale_challenges() {
        let mut settings = Providers {
            initialized: true,
            ..Default::default()
        };
        settings.apply_snapshot(snapshot("initial", "Fixture"), false);
        let request = settings.command("watch", json!({}))["value"]["requestId"].clone();
        let challenge = |request_id: Value, flow: &str| {
            json!({
                "kind":"auth","requestId":request_id,"instanceId":"fixture",
                "state":{"phase":"waiting","flowId":flow, "interaction":{
                    "type":"credentials","id":"challenge","fields":[
                        {"name":"example","label":"Example","secret":true}
                    ]
                }}
            })
        };
        settings.receive(&challenge(request.clone(), "first-flow"));
        settings
            .inputs
            .insert("example".into(), "fixture-only".into());
        settings.receive(&challenge(json!("other-watch"), "wrong-flow"));
        assert_eq!(settings.inputs.len(), 1);
        settings.receive(&challenge(request.clone(), "second-flow"));
        assert!(settings.inputs.is_empty());
        settings.interrupt();
        settings.receive(&challenge(request, "late-flow"));
        assert!(settings.auth.is_none());
    }
}
