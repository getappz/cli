mod appearance;
#[path = "../approval-text/src/display.rs"]
mod approval_text;
mod approvals;
mod archive;
mod attachments;
mod bench;
mod composer_drafts;
mod connection_form;
mod diff;
mod files;
mod image_preview;
mod new_thread;
mod pins;
#[allow(dead_code)]
#[path = "../terminal-write/src/port.rs"]
mod port;
mod preview;
mod project_folder;
mod providers;
mod questions;
mod rename;
mod run_control;
mod saved_connection;
mod scratch;
mod search;
mod settings;
mod shortcuts;
mod sidebar;
mod sidecar;
mod terminal_tabs;
mod terminal_view;
mod transcript;
mod workspace;
use craft_behavior::dock::{Action as DockAction, Layout, Node, Permissions, Workspace};
use craft_behavior::placement::Defaults;
use craft_ui_patterns::patterns::dock::DockArea;
use craft_ui_shell::contract::{Bind, BodyCx, PlainData, Tracked};
use craft_ui_shell::docking::{DockConfig, DockPanels, PanelSpec, PanelSpecs};
use craft_ui_shell::{
    runtime::frame::FrameInput,
    shell::app::{self, AppSpec, ShellApp},
};
use eframe::egui::{self, Key};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

fn submit_enter(ui: &mut egui::Ui) -> bool {
    let Some(ime_event) =
        ui.input_mut(|input| {
            let index = input.events.iter().position(|event| matches!(event,
            egui::Event::Key { key: Key::Enter, modifiers, pressed: true, repeat: false, .. }
                if modifiers.is_none()
        ))?;
            input.events.remove(index);
            // Some input methods commit the candidate and deliver Enter in the same frame.
            Some(input.raw.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Ime(egui::ImeEvent::Preedit { .. } | egui::ImeEvent::Commit(_))
                )
            }))
        })
    else {
        return false;
    };
    !ime_event
        && !ui
            .memory(|m| m.focused())
            .and_then(|id| egui::TextEdit::load_state(ui.ctx(), id))
            .is_some_and(|state| state.preedit().is_some())
}

struct Specs;
impl PlainData for Specs {}
impl PanelSpecs<bool> for Specs {
    fn spec(&self, terminal: &bool) -> PanelSpec {
        PanelSpec::new(if *terminal { "Terminal" } else { "Chat" }).host_body()
    }
}
struct Desktop {
    backend: Option<sidecar::Sidecar>,
    keyring: saved_connection::Keyring,
    keyring_status: String,
    draft_location: craft_settings::Location,
    draft_scope: Option<String>,
    settings: settings::Panel,
    connection: Option<connection_form::ConnectionForm>,
    scope: u64,
    chat: transcript::Transcript,
    changes: diff::Panel,
    preview: preview::Preview,
    files: files::Panel,
    confirm_file_exit: bool,
    approvals: approvals::Panel,
    archive: archive::Panel,
    questions: questions::Panel,
    search: search::Search,
    run_control: run_control::Stop,
    search_reveal: Option<search::Row>,
    pins: pins::Pins,
    rename: Option<rename::Rename>,
    folder: project_folder::FolderPicker,
    new_thread: new_thread::Dialog,
    scratch: scratch::Start,
    draft: String,
    images: attachments::Images,
    browser: workspace::Browser,
    error: Option<String>,
    dock: Arc<Workspace<bool>>,
    screen: vt100::Parser,
    size: (u16, u16),
    opened: bool,
    terminals: terminal_tabs::Panel,
    terminal_view_size: Option<(u16, u16)>,
    ready: bool,
    status: String,
    benchmark: Option<bench::Workload>,
    replay: bool,
}

impl Desktop {
    fn new(ctx: &egui::Context) -> Self {
        let benchmark = std::env::args().any(|arg| arg == "--benchmark");
        let replay = benchmark || std::env::args().any(|arg| arg == "--replay");
        let local = std::env::args().any(|arg| arg == "--local");
        let url = std::env::var("T3_NATIVE_SERVER_URL").ok();
        let token = std::env::var("T3_NATIVE_SESSION_TOKEN").ok();
        let lookup = cfg!(feature = "bundled-runtime")
            && !replay
            && !local
            && url.is_none()
            && token.is_none()
            && std::env::var_os("T3_NATIVE_PROFILE_DIR").is_none();
        let form = if replay || local {
            None
        } else {
            connection_form::ConnectionForm::launch(lookup, false, url, token)
        };
        let mut desktop = Self::initial(form, benchmark);
        desktop.replay = replay;
        if !replay {
            let location = std::env::var_os("T3_NATIVE_PROFILE_DIR").map_or(
                craft_settings::Location::Auto,
                |path| {
                    craft_settings::Location::Dir(
                        std::path::PathBuf::from(path).join("desktop-preferences"),
                    )
                },
            );
            desktop.draft_location = location.clone();
            desktop.settings = settings::Panel::new(location);
        }
        if lookup {
            desktop
                .keyring
                .start(saved_connection::Operation::Load, ctx);
        } else if !desktop
            .connection
            .as_ref()
            .is_some_and(|form| form.is_editing())
        {
            desktop.connect(ctx);
        }
        desktop
    }

    fn initial(connection: Option<connection_form::ConnectionForm>, benchmark: bool) -> Self {
        Self {
            keyring: Default::default(),
            keyring_status: String::new(),
            draft_location: craft_settings::Location::Memory,
            draft_scope: None,
            settings: settings::Panel::new(craft_settings::Location::Memory),
            backend: None,
            replay: benchmark,
            connection,
            scope: 0,
            chat: transcript::Transcript::default(),
            changes: diff::Panel::default(),
            preview: preview::Preview::default(),
            files: Default::default(),
            confirm_file_exit: false,
            approvals: approvals::Panel::default(),
            archive: archive::Panel::default(),
            questions: questions::Panel::default(),
            search: search::Search::default(),
            run_control: run_control::Stop::default(),
            search_reveal: None,
            pins: Default::default(),
            rename: None,
            folder: project_folder::FolderPicker::default(),
            new_thread: new_thread::Dialog::default(),
            scratch: scratch::Start::default(),
            draft: String::new(),
            images: attachments::Images::default(),
            browser: workspace::Browser::default(),
            error: None,
            dock: Arc::new(Workspace::new(Layout::new(
                Some(Node::tabs(vec![false, true], 0)),
                vec![],
            ))),
            screen: vt100::Parser::new(24, 80, 0),
            size: (24, 80),
            opened: false,
            terminals: Default::default(),
            terminal_view_size: None,
            ready: false,
            status: String::new(),
            benchmark: benchmark.then(bench::Workload::new),
        }
    }

    fn apply_credentials(&mut self, changed: bool) -> bool {
        if !changed {
            return !self.ready;
        }
        self.backend = None;
        self.scope += 1;
        self.draft_scope = None;
        self.settings.clear_connection();
        self.ready = false;
        self.opened = false;
        self.terminals = Default::default();
        self.terminal_view_size = None;
        self.browser = workspace::Browser::default();
        self.folder = project_folder::FolderPicker::default();
        self.archive = archive::Panel::default();
        self.rename = None;
        self.pins = Default::default();
        self.new_thread.reset();
        self.scratch = scratch::Start::default();
        self.search.reset();
        self.search_reveal = None;
        self.approvals.clear();
        self.run_control.clear();
        self.questions.clear();
        self.chat.clear();
        self.changes.clear();
        self.preview.clear();
        self.files = Default::default();
        self.draft.clear();
        self.images = attachments::Images::default();
        self.screen = vt100::Parser::new(self.size.0, self.size.1, 0);
        true
    }

    fn bind_draft_scope(&mut self, scope: Option<&str>, ctx: &egui::Context) {
        let scope = scope.filter(|_| !self.replay);
        if self.draft_scope.as_deref() == scope {
            return;
        }
        // A server can authenticate the same supplied credentials as a different session on reconnect.
        let backend = self.backend.take();
        self.apply_credentials(true);
        self.backend = backend;
        self.draft_scope = scope.map(str::to_owned);
        if let Some(scope) = scope {
            let drafts = composer_drafts::Drafts::open(&self.draft_location, scope, ctx);
            self.browser.drafts = drafts.clone();
            self.new_thread.drafts = drafts;
        }
    }

    fn connect(&mut self, ctx: &egui::Context) {
        self.ready = false;
        self.opened = false;
        self.terminals.detach();
        self.terminal_view_size = None;
        self.error = None;
        self.browser.pending = None;
        self.status = if self.connection.is_some() {
            "Connecting to T3 server…"
        } else if self.replay {
            "Starting isolated Replay…"
        } else {
            "Starting local T3 server…"
        }
        .into();
        let credentials = self.connection.as_ref().and_then(|form| form.values());
        match sidecar::Sidecar::start(ctx, self.replay, credentials) {
            Ok(backend) => self.backend = Some(backend),
            Err(e) => {
                self.status = "Disconnected".into();
                self.error = Some(e.to_string());
            }
        }
    }

    fn send(&mut self, kind: &str, value: Value) -> bool {
        let mut command = json!({"type":kind,"value":value});
        if matches!(kind, "send" | "open" | "write" | "resize" | "close") {
            if !self.ready || !self.browser.can_interact() {
                return false;
            }
            command["threadId"] = json!(self.browser.selected());
        }
        self.write_command(&command)
    }

    fn write_command(&mut self, command: &Value) -> bool {
        let Some(backend) = &mut self.backend else {
            return false;
        };
        if let Err(e) = backend.send(command) {
            self.ready = false;
            self.error = Some(e.to_string());
            return false;
        }
        true
    }

    fn redirect_visible(&self) -> bool {
        self.ready
            && self.browser.can_interact()
            && !self.questions.blocks_message()
            && !self.new_thread.is_open()
            && !self.folder.visible
            && !self.archive.visible
            && !self.archive.archiving(self.browser.selected())
            && !self
                .connection
                .as_ref()
                .is_some_and(|form| form.is_editing())
    }

    fn pump(&mut self, ctx: &egui::Context) {
        while let Some(msg) = self.backend.as_ref().and_then(|b| b.events.try_recv().ok()) {
            let v = &msg["value"];
            match msg["type"].as_str() {
                Some(kind) if kind.starts_with("preview") => {
                    self.preview.receive(ctx, kind, msg["threadId"].as_str(), v);
                }
                Some("ready") => {
                    self.bind_draft_scope(v["draftScope"].as_str(), ctx);
                    self.images.can_upload = v["canUpload"] == true;
                    self.status = if v["mode"] == "existing" {
                        format!(
                            "Connected to {}",
                            v["origin"].as_str().unwrap_or("T3 server")
                        )
                    } else if v["mode"] == "local" {
                        "Local workspace".into()
                    } else {
                        "Replay connected".into()
                    };
                }
                Some("sidebar") => self
                    .browser
                    .sidebar
                    .receive(sidebar::Shelves::deserialize(v).ok()),
                Some("workspace" | "workspaceChanged") => {
                    match workspace::Directory::deserialize(v) {
                        Ok(directory) => {
                            let restore = if !self.replay && !self.ready {
                                self.browser.restore_candidate(&directory)
                            } else {
                                None
                            };
                            let previous_projects =
                                self.search.active().then(|| self.browser.projects.clone());
                            self.ready = true;
                            if self.browser.update(directory, &mut self.draft) {
                                self.approvals.clear();
                                self.run_control.clear();
                                self.questions.clear();
                                self.chat.clear();
                                self.changes.clear();
                                self.preview.clear();
                                self.files.interrupt();
                                self.screen = vt100::Parser::new(self.size.0, self.size.1, 0);
                                self.opened = false;
                                self.terminals.detach();
                                self.terminal_view_size = None;
                            }
                            if previous_projects
                                .is_some_and(|projects| projects != self.browser.projects)
                            {
                                self.search.refresh();
                            }
                            if let Some(id) = restore {
                                self.select(id);
                            }
                        }
                        Err(e) => self.error = Some(format!("Invalid workspace: {e}")),
                    }
                }
                Some(event @ ("settingsDefaults" | "providerSettings")) => {
                    self.settings.receive(event, v)
                }
                Some("disconnected") => {
                    self.pins = Default::default();
                    self.draft_scope = None;
                    self.settings.clear_connection();
                    self.rename = None;
                    self.images.interrupt();
                    self.chat.images = Default::default();
                    self.chat.interrupt_plan_save();
                    self.images.can_upload = false;
                    self.archive = archive::Panel::default();
                    self.search.reset();
                    self.search_reveal = None;
                    self.changes.clear();
                    self.preview.clear();
                    self.files.interrupt();
                    self.folder.interrupt();
                    self.approvals.clear();
                    self.run_control.clear();
                    self.questions.clear();
                    self.new_thread.interrupt();
                    self.scratch.interrupt();
                    self.backend = None;
                    self.ready = false;
                    self.terminals.detach();
                    self.terminal_view_size = None;
                    self.status = "Disconnected".into();
                    if self.browser.disconnect() {
                        self.error = Some(
                            "Send was not confirmed. Check the thread before retrying.".into(),
                        );
                    }
                }
                Some(event @ ("projectFolders" | "projectOpened")) => {
                    if let Some(project) = self.folder.result(event, v) {
                        if let Some(id) = v["threadId"].as_str() {
                            self.new_thread.hide();
                            self.select(id.to_owned());
                            continue;
                        }
                        self.new_thread.open();
                        let command = self.new_thread.choose_project(project);
                        if !self.write_command(&command) {
                            self.new_thread.interrupt();
                        }
                    }
                }
                Some("scratchAvailability") => self.scratch.availability(v),
                Some("scratchResult") => {
                    if let Some(project) = self.scratch.result(v) {
                        self.new_thread.open();
                        let command = self.new_thread.choose_project(project);
                        if !self.write_command(&command) {
                            self.new_thread.interrupt();
                        }
                    }
                }
                Some("pinnedThreads" | "pinsChanged") => self.pins.receive(v),
                Some("pinResult") => {
                    if let Some(error) = self.pins.result(v) {
                        self.error = Some(error);
                    }
                }
                Some("renameResult") => {
                    if self
                        .rename
                        .as_ref()
                        .is_some_and(|r| r.acknowledged(v["requestId"].as_str()))
                    {
                        self.rename = None;
                        if let Some(message) = v["error"].as_str() {
                            self.error = Some(message.into());
                        }
                    }
                }
                Some("archiveState" | "archiveChanged") => self.archive.state(v),
                Some("archivedThreads") => self.archive.listed(v),
                Some("archiveResult") => match self.archive.result(v) {
                    Some(archive::Navigation::New(project))
                        if self.browser.selected().is_none()
                            && self.browser.pending.is_none()
                            && !self.new_thread.is_open()
                            && !self.folder.visible
                            && !self.archive.visible =>
                    {
                        self.new_thread.open();
                        let command = self.new_thread.choose_project(project);
                        if !self.write_command(&command) {
                            self.new_thread.interrupt();
                        }
                    }
                    Some(archive::Navigation::Restored(thread))
                        if self.browser.pending.is_none()
                            && self.browser.selected().is_none()
                            && !self.folder.visible =>
                    {
                        self.archive.visible = false;
                        self.new_thread.hide();
                        self.select(thread);
                    }
                    _ => {}
                },
                Some("threadOptions") => match new_thread::Options::deserialize(v) {
                    Ok(options) => self.new_thread.options(options),
                    Err(e) => {
                        self.new_thread.interrupt();
                        self.error = Some(format!("Invalid thread options: {e}"));
                    }
                },
                Some("threadCreated") => match new_thread::Created::deserialize(v) {
                    Ok(result) => {
                        self.new_thread.created(result);
                    }
                    Err(e) => {
                        self.new_thread.interrupt();
                        self.error = Some(format!("Invalid thread creation response: {e}"));
                    }
                },
                Some("sendResult") => match workspace::SendResult::deserialize(v) {
                    Ok(result) => {
                        self.images
                            .settle(&result.thread_id, &result.request_id, result.ok);
                        if self.browser.finish_send(
                            &result.thread_id,
                            &result.request_id,
                            result.ok,
                            &mut self.draft,
                        ) && !result.ok
                        {
                            self.error = Some(
                                result
                                    .error
                                    .unwrap_or_else(|| "Send was not confirmed.".into()),
                            );
                        }
                    }
                    Err(e) => self.error = Some(format!("Invalid send acknowledgement: {e}")),
                },
                Some("runControl") => {
                    if let Some(thread) = msg["threadId"].as_str()
                        && Some(thread) == self.browser.selected()
                        && let Ok(state) = run_control::State::deserialize(v)
                    {
                        self.run_control.update(thread, state);
                    }
                }
                Some("stopResult") => {
                    if self.run_control.settle(v) {
                        self.error = Some(
                            "Stop was not confirmed. Check the thread before retrying.".into(),
                        );
                    }
                }
                Some("searchResults") => match search::Results::deserialize(v) {
                    Ok(result) => self.search.receive(result),
                    Err(_) => self.error = Some("Invalid thread search results.".into()),
                },
                Some("questions") => {
                    if let Some(thread) = msg["threadId"].as_str()
                        && Some(thread) == self.browser.selected()
                        && self.questions.update(thread, v).is_err()
                    {
                        self.error = Some("Invalid question snapshot.".into());
                    }
                }
                Some("questionResult") => self.questions.result(v),
                Some("approvals") => {
                    if let Some(thread) = msg["threadId"].as_str()
                        && Some(thread) == self.browser.selected()
                        && self.approvals.update(thread, v).is_err()
                    {
                        self.error = Some("Invalid approval snapshot.".into());
                    }
                }
                Some("approvalResult" | "declineApprovalsResult") => {
                    let bulk = msg["type"] == "declineApprovalsResult";
                    if !bulk {
                        self.approvals.result(v);
                    }
                    let selected = self.browser.selected().filter(|_| self.redirect_visible());
                    match self.approvals.settle(v, bulk, selected, &self.draft) {
                        approvals::Settlement::Feedback => {
                                self.draft.clear();
                                self.browser.draft_edited(&self.draft);
                                self.browser.drafts.checkpoint();
                            }
                        approvals::Settlement::Redirect(id) => self.send_draft(Some(&id)),
                        approvals::Settlement::Failed => self.error = Some("The approval response was not confirmed. Review the remaining requests before retrying.".into()),
                        approvals::Settlement::Ignore => {}
                    }
                }
                Some(kind @ ("fileAccess" | "fileResult")) => {
                    if let Some(thread) = self.browser.selected()
                        && msg["threadId"].as_str() == Some(thread)
                    {
                        if kind == "fileAccess" {
                            self.chat.can_write = v["write"].as_bool().unwrap_or(false);
                            self.files.access(thread, v);
                        } else if v["op"] == "savePlan" {
                            self.chat.saved_plan(v);
                        } else {
                            self.files.result(v);
                        }
                    }
                }
                Some(kind @ ("diffTurns" | "diffResult")) => {
                    if self.browser.selected().is_some()
                        && msg["threadId"].as_str() == self.browser.selected()
                    {
                        if kind == "diffTurns" {
                            self.changes.turns(v);
                        } else {
                            self.changes.result(v);
                        }
                    }
                }
                Some("imageResult") if msg["threadId"].as_str() == self.browser.selected() => {
                    self.chat.images.receive(ctx, v);
                }
                Some("chat") => {
                    if msg["threadId"]
                        .as_str()
                        .is_none_or(|id| Some(id) == self.browser.selected())
                    {
                        match self.chat.update(v) {
                            Ok(()) => self.reveal_search_result(),
                            Err(e) => self.error = Some(format!("Invalid transcript: {e}")),
                        }
                    }
                }
                Some(
                    kind @ ("terminalDirectory"
                    | "terminalSnapshot"
                    | "terminalOutput"
                    | "terminalResized"
                    | "terminalActionResult"),
                ) if self.benchmark.is_none() => {
                    let Some(thread) = self.browser.selected() else {
                        continue;
                    };
                    if msg["threadId"].as_str() != Some(thread) {
                        continue;
                    }
                    match kind {
                        "terminalDirectory" => self.terminals.directory(thread, v),
                        "terminalSnapshot" => {
                            if let Some((size, history)) = self.terminals.snapshot(thread, v) {
                                self.size = size;
                                self.screen = vt100::Parser::new(size.0, size.1, 0);
                                self.screen.process(history.as_bytes());
                                self.terminal_view_size = None;
                            }
                        }
                        "terminalOutput" => {
                            if let Some(data) = self.terminals.output(thread, v) {
                                self.screen.process(data.as_bytes());
                            }
                        }
                        "terminalResized" => {
                            if let Some(size) = self.terminals.resized(thread, v) {
                                self.size = size;
                                self.screen.screen_mut().set_size(size.0, size.1);
                            }
                        }
                        _ => self.terminals.settle(thread, v),
                    }
                }
                Some("snapshot" | "output") if self.benchmark.is_some() => {
                    if msg["type"] == "snapshot" {
                        self.screen = vt100::Parser::new(self.size.0, self.size.1, 0);
                        self.opened = true;
                    }
                    self.screen.process(v.as_str().unwrap_or("").as_bytes());
                }
                Some("closed") if self.benchmark.is_some() => {
                    self.opened = false;
                }
                Some("error") => {
                    self.browser.pending = None;
                    self.error = Some(v.as_str().unwrap_or("Backend error").into());
                }
                _ => {}
            }
        }
    }

    fn select(&mut self, id: String) {
        self.search_reveal = None;
        if self.send("select", json!(id)) {
            self.approvals.draft_changed();
            self.browser.pending = Some(id);
        }
    }

    fn add_project_button(&mut self, ui: &mut egui::Ui) {
        if ui
            .add_enabled(
                !self.folder.visible && !self.new_thread.is_pending() && !self.scratch.is_pending(),
                egui::Button::new("Add project"),
            )
            .clicked()
        {
            let command = self.folder.browse();
            if !self.write_command(&command) {
                self.folder.interrupt();
            }
        }
    }

    fn navigation(&mut self, ui: &mut egui::Ui) {
        ui.add_space(5.0);
        ui.label(egui::RichText::new("T3 Code").strong().size(16.0));
        ui.add_space(16.0);
        if self.browser.projects.is_empty() {
            if let Some(search::Action::Query(query)) = self.search.show(ui, &self.browser.projects)
            {
                self.send("searchThreads", query);
            }
            ui.add_space(26.0);
            ui.vertical_centered(|ui| {
                ui.weak("No projects yet");
                ui.add_space(5.0);
                self.add_project_button(ui);
            });
            return;
        }
        self.add_project_button(ui);
        if self.folder.visible {
            return;
        }
        let mut selected = None;
        let mut pin_action = None;
        if let Some(command) = self.pins.undo(ui)
            && !self.write_command(&command)
        {
            self.pins = Default::default();
        }
        let mut rename_action = None;
        let mut new_project = None;
        let mut search_action = None;
        if let Some(command) = self
            .archive
            .sidebar(ui, self.settings.confirm_thread_archive())
            && !self.write_command(&command)
        {
            self.archive = archive::Panel::default();
        }
        ui.add_enabled_ui(self.browser.pending.is_none() && !self.new_thread.is_pending(), |ui| {
            if ui.add_enabled(!self.browser.projects.is_empty(), egui::Button::new("New thread")).clicked() {
                self.archive.visible = false;
                self.new_thread.open();
                if self.browser.projects.len() == 1 {
                    new_project = Some(self.browser.projects[0].0.clone());
                }
            }
            ui.horizontal(|ui| {
                ui.strong("Projects");
                if ui.small_button("Refresh").clicked() { self.send("refresh", Value::Null); }
            });
            search_action = self.search.show(ui, &self.browser.projects);
            if self.search.active() {
                return;
            }
            let current_thread = self.browser.selected().map(str::to_owned);
            let mut show_row=|ui:&mut egui::Ui,id:&str,label:&str,project:&str,title:&str,pinned:bool|{
                                if let Some(rename)=&mut self.rename && rename.matches(id) {
                                    rename_action=rename.field(ui);
                                    return;
                                }
                                let response=ui.selectable_label(!self.new_thread.is_open() && current_thread.as_deref() == Some(id), label);
                                response.context_menu(|ui|{
                                    if ui.add_enabled(self.archive.can_operate,egui::Button::new("Rename")).clicked() {
                                        self.rename=Some(rename::Rename::new(id,label));ui.close();
                                    }
                                    if ui.add_enabled(self.archive.can_operate && !self.pins.pending(),egui::Button::new(if pinned {"Unpin"}else{"Pin"})).clicked() {
                                        pin_action=Some((id.to_owned(),project.to_owned(),pinned));ui.close();
                                    }
                                    self.archive.context_menu(ui,id,label,project,title)
                                });
                                if self.archive.can_operate && response.double_clicked() {self.rename=Some(rename::Rename::new(id,label));}
                                if response.clicked() {
                                    selected = Some(id.to_owned());
                                }
                };
            if self.browser.sidebar.available() {
                new_project = self.browser.sidebar.show(ui,&self.browser.projects,
                    (self.settings.working_shelf(),self.settings.project_grouping()),
                    current_thread.as_deref(),show_row).or(new_project.take());
                return;
            }
            egui::ScrollArea::vertical().id_salt(("sidebar", self.scope)).show(ui, |ui| {
                if !self.pins.rows.is_empty() {
                    egui::CollapsingHeader::new("Pinned").default_open(true).show(ui,|ui|{
                        for row in &self.pins.rows {
                            if let Some((_,project)) = self.browser.projects.iter().find(|(id,_)|*id==row.project_id) {
                                ui.push_id(&row.id,|ui|show_row(ui,&row.id,&row.title,&row.project_id,project,true));
                            }
                        }
                    });
                }
                for (project, title) in &self.browser.projects {
                    ui.push_id(project, |ui| {
                        let section = egui::collapsing_header::CollapsingState::load_with_default_open(
                            ui.ctx(), ui.make_persistent_id("section"), true);
                        section.show_header(ui, |ui| {
                            ui.label(title);
                            if ui.small_button("+").on_hover_text(format!("New thread in {title}")).clicked() {
                                new_project = Some(project.clone());
                            }
                        }).body(|ui| {
                            for (id, label) in self.browser.project_threads(project) {
                                if !self.pins.in_section(id) {show_row(ui,id,label,project,title,self.pins.is_pinned(id));}
                            }
                        });
                    });
                }
            });
        });
        if let Some(action) = search_action {
            match action {
                search::Action::Query(query) => {
                    if !self.send("searchThreads", query) {
                        self.search.reset();
                    }
                }
                search::Action::Select(row) => self.open_search_result(row),
            }
            return;
        }
        if let Some((thread, project, was_pinned)) = pin_action
            && let Some(cmd) = self.pins.request_change(
                &thread,
                &project,
                was_pinned,
                self.settings.confirm_thread_unpin(),
            )
            && !self.write_command(&cmd)
        {
            self.pins = Default::default();
        }
        if let Some(action) = rename_action {
            match action {
                Ok(Some(command)) => {
                    if !self.write_command(&command) {
                        self.rename = None;
                    }
                }
                Ok(None) => self.rename = None,
                Err(message) => {
                    self.error = Some(message.into());
                    self.rename = None;
                }
            }
        }
        if let Some(project) = new_project {
            self.archive.visible = false;
            self.new_thread.open();
            let command = self.new_thread.choose_project(project);
            if !self.write_command(&command) {
                self.new_thread.interrupt();
            }
        } else if let Some(id) = selected {
            self.archive.visible = false;
            self.new_thread.hide();
            if Some(id.as_str()) != self.browser.selected() {
                self.select(id);
            }
        }
    }

    fn open_search_result(&mut self, row: search::Row) {
        self.archive.visible = false;
        self.search_reveal = None;
        self.new_thread.hide();
        let thread = row.thread_id.as_str();
        if self.browser.selected() != Some(thread) {
            self.select(row.thread_id.clone());
            if self.browser.pending.as_deref() != Some(thread) {
                return;
            }
        }
        let dock = Arc::make_mut(&mut self.dock);
        let _ = dock.set_visible(false, true, None, false, |_| Permissions::default());
        let _ = dock.apply(DockAction::activate(false), false, |_| {
            Permissions::default()
        });
        if row.message_id.is_some() || row.find_query.is_some() {
            self.search_reveal = Some(row);
            self.reveal_search_result();
        }
    }

    fn reveal_search_result(&mut self) {
        if let Some(row) = &self.search_reveal
            && Some(row.thread_id.as_str()) == self.browser.selected()
            && self
                .chat
                .reveal_message(row.message_id.as_deref(), row.find_query.as_deref())
        {
            self.search_reveal = None;
        }
    }

    fn send_draft(&mut self, after_declines: Option<&str>) {
        if let Some(id) = self.browser.begin_send() {
            let Some(thread) = self.browser.selected() else {
                return;
            };
            let value = self
                .images
                .payload(thread, &self.draft, &id)
                .unwrap_or_else(|| json!(self.draft));
            let mut command = json!({"type":"send", "threadId":thread, "requestId":id});
            command["value"] = value;
            if let Some(guard) = after_declines {
                command["afterDeclines"] = json!(guard);
            }
            if !self
                .backend
                .as_mut()
                .is_some_and(|backend| backend.send_owned(command).is_ok())
            {
                self.images.interrupt();
                self.browser.disconnect();
                self.ready = false;
                self.error =
                    Some("Send was not confirmed. Your draft is available to retry.".into());
            }
        }
    }

    fn chat_ui(&mut self, ui: &mut egui::Ui) {
        if !self.ready {
            ui.weak("Waiting for the workspace");
            return;
        }
        if self.browser.pending.is_some() {
            ui.spinner();
            ui.weak("Opening thread…");
            return;
        }
        if self.browser.selected().is_none() {
            if self.browser.projects.is_empty() && !self.folder.visible {
                let (add, scratch) = self.scratch.show(ui);
                if add {
                    let command = self.folder.browse();
                    if !self.write_command(&command) {
                        self.folder.interrupt();
                    }
                }
                if let Some(command) = scratch
                    && !self.write_command(&command)
                {
                    self.scratch.interrupt();
                }
            } else {
                ui.weak("Select a thread or start a new one.");
            }
            return;
        }

        if self.benchmark.is_none() {
            let drawer = ui.make_persistent_id((
                "thread-terminal-drawer",
                self.scope,
                self.browser.selected(),
            ));
            let mut open = ui
                .data(|data| data.get_temp::<bool>(drawer))
                .unwrap_or(false);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.toggle_value(&mut open, "Terminal").changed() {
                        ui.data_mut(|data| data.insert_temp(drawer, open));
                    }
                });
            });
            if open {
                let height = (ui.available_height() * 0.35).clamp(76.0, 288.0);
                egui::Panel::bottom(drawer)
                    .exact_size(height)
                    .show(ui, |ui| self.terminal_ui(ui));
            }
        }

        let area = ui.available_size();
        let width = (area.x - 40.0).clamp(1.0, 744.0);
        egui::Panel::bottom("thread-composer")
            .default_size(112.0)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(width);
                            let notices = (area.y * 0.30).min(220.0);
                            egui::ScrollArea::vertical()
                                .id_salt("composer-notices")
                                .max_height(notices)
                                .show(ui, |ui| {
                                    if let Some(command) =
                                        self.questions.show(ui, self.browser.selected())
                                        && !self.write_command(&command)
                                    {
                                        self.questions.clear();
                                    }
                                    if let Some(command) =
                                        self.approvals.show(ui, self.browser.selected())
                                        && !self.write_command(&command)
                                    {
                                        self.approvals.clear();
                                    }
                                });
                            self.chat_composer(ui);
                            ui.add_space(16.0);
                        },
                    );
                });
            });
        ui.vertical_centered(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(width, ui.available_height()),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(width);
                    ui.add_space(12.0);
                    let offset = self.benchmark.as_ref().and_then(|b| b.offset());
                    if let Some(request) = self.chat.show(ui, self.browser.selected(), offset)
                        && !self.write_command(&request)
                    {
                        self.chat.images.cancel_request();
                        self.chat.interrupt_plan_save();
                    }
                },
            );
        });
    }

    fn chat_composer(&mut self, ui: &mut egui::Ui) {
        use approvals::Compose;
        let question = self.questions.blocks_message();
        let mode = self.approvals.composer_mode();
        let has_images = self
            .browser
            .selected()
            .is_some_and(|thread| self.images.has_images(thread));
        let loading = self
            .browser
            .selected()
            .is_some_and(|thread| self.images.loading(thread));
        let (hint, label) = match mode {
            Compose::Message => ("Message this thread", "Send"),
            Compose::Feedback => (
                "Send feedback to decline this request",
                "Decline with feedback",
            ),
            Compose::Redirect => (
                "Message to send after declining this thread's pending approvals",
                "Decline and redirect",
            ),
            Compose::Waiting => ("Waiting for approval response", "Sending…"),
            Compose::Blocked => ("Review pending approvals before sending", "Send"),
        };
        let sending = self.browser.is_sending();
        let can_edit = self.browser.can_interact() && !sending && !question;
        let show_stop = self.run_control.visible(self.browser.selected())
            && (question || (self.draft.trim().is_empty() && !has_images && !loading && !sending));
        let label = if sending { "Sending…" } else { label };
        egui::Frame::group(ui.style())
            .fill(ui.visuals().panel_fill)
            .inner_margin(12)
            .corner_radius(12)
            .show(ui, |ui| {
                let entry = egui::ScrollArea::vertical()
                    .id_salt("draft-scroll")
                    .max_height(112.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.draft)
                                .frame(egui::Frame::NONE)
                                .desired_width(f32::INFINITY)
                                .desired_rows(2)
                                .return_key(egui::KeyboardShortcut::new(
                                    egui::Modifiers::SHIFT,
                                    Key::Enter,
                                ))
                                .hint_text(if question {
                                    "Answer the pending question above"
                                } else {
                                    hint
                                }),
                        )
                    })
                    .inner;
                if entry.changed() {
                    self.approvals.draft_changed();
                    self.browser.draft_edited(&self.draft);
                }
                ui.horizontal_top(|ui| {
                    let action = if show_stop { "Stop" } else { label };
                    let action_width = ui
                        .painter()
                        .layout_no_wrap(
                            action.into(),
                            egui::TextStyle::Button.resolve(ui.style()),
                            ui.visuals().text_color(),
                        )
                        .size()
                        .x
                        + 20.0;
                    let attachments_width = (ui.available_width() - action_width).max(1.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(attachments_width, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(attachments_width);
                            if let Some(thread) = self.browser.selected() {
                                self.images.show(
                                    ui,
                                    thread,
                                    can_edit
                                        && matches!(mode, Compose::Message | Compose::Redirect),
                                );
                            }
                        },
                    );
                    if show_stop {
                        if let Some(command) =
                            self.run_control.button(ui, self.browser.can_interact())
                        {
                            self.write_command(&command);
                        }
                        return;
                    }
                    let can_send = can_edit
                        && ui.is_enabled()
                        && !loading
                        && (!self.draft.trim().is_empty()
                            || (has_images && mode == Compose::Message))
                        && (!has_images || mode == Compose::Feedback || self.images.can_upload)
                        && !matches!(mode, Compose::Waiting | Compose::Blocked)
                        && self.run_control.allows_send();
                    let send = ui.add_enabled(can_send, egui::Button::new(label));
                    if can_send && (send.clicked() || (entry.has_focus() && submit_enter(ui))) {
                        if mode == Compose::Message {
                            self.send_draft(None);
                        } else if let Some(command) = self.approvals.submit_draft(&self.draft)
                            && !self.write_command(&command)
                        {
                            self.approvals.clear();
                        }
                        entry.request_focus();
                    }
                });
            });
    }

    fn terminal_ui(&mut self, ui: &mut egui::Ui) {
        if !self.ready || !self.browser.can_interact() {
            ui.weak("Select a connected thread to view its terminals.");
            return;
        }
        let benchmark = self.benchmark.is_some();
        if benchmark {
            if !self.opened {
                return;
            }
        } else {
            if let Some(action) = ui
                .push_id((self.scope, self.browser.selected()), |ui| {
                    self.terminals.controls(ui, self.size)
                })
                .inner
                && !self.write_command(&action)
            {
                self.terminals.detach();
                return;
            }
            if self.terminals.screen_id().is_none() {
                return;
            }
        }
        let font = egui::TextStyle::Monospace.resolve(ui.style());
        let cell = ui
            .painter()
            .layout_no_wrap("M".into(), font.clone(), ui.visuals().text_color())
            .size();
        let area = ui.available_size();
        let size = (
            (area.y / cell.y).clamp(1., 200.) as u16,
            (area.x / cell.x).clamp(1., 400.) as u16,
        );
        if benchmark && size != self.size {
            self.size = size;
            self.screen.screen_mut().set_size(size.0, size.1);
            self.send("resize", json!({"rows":size.0,"cols":size.1}));
        } else if !benchmark && self.terminals.writable() && self.terminal_view_size != Some(size) {
            self.terminal_view_size = Some(size);
            if size != self.size
                && let Some(command) = self
                    .terminals
                    .io_command("terminalResize", json!({"rows":size.0,"cols":size.1}))
            {
                self.write_command(&command);
            }
        }
        let input = ui.push_id(
            (
                "terminal",
                self.scope,
                self.browser.selected(),
                self.terminals.screen_id(),
            ),
            |ui| terminal_view::show(ui, self.screen.screen(), self.size),
        );
        for data in input.inner {
            let chunks = port::chunks(&data).collect::<Vec<_>>();
            if benchmark {
                self.send("write", json!(chunks));
            } else if let Some(command) = self
                .terminals
                .io_command("terminalWrite", json!({"data":chunks}))
            {
                self.write_command(&command);
            }
        }
    }
}
impl ShellApp for Desktop {
    fn close_requested(&mut self) -> craft_ui_shell::shell::embed::CloseDecision {
        use craft_ui_shell::shell::embed::CloseDecision;
        if let Some(error) = self.browser.drafts.save(true) {
            self.error = Some(error.into());
        }
        if self.files.has_edits() {
            self.confirm_file_exit = true;
            CloseDecision::Hold
        } else {
            CloseDecision::Close
        }
    }

    fn frame_input(&mut self) -> FrameInput {
        FrameInput::new(appearance::root(self.settings.root()))
    }
    fn ui(&mut self, ui: &mut egui::Ui) {
        appearance::paint_root(ui);
        let started = std::time::Instant::now();
        self.pump(ui.ctx());
        if let Some(error) = self.browser.drafts.save(false) {
            self.error = Some(error.into());
        }
        if self.confirm_file_exit {
            ui.heading("Close with unsaved file edits?");
            if ui.button("Keep editing").clicked() {
                self.confirm_file_exit = false;
            }
            if ui.button("Discard edits and close").clicked() {
                self.files = Default::default();
                self.confirm_file_exit = false;
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }
        self.chat.poll_downloads();
        self.images.pump(ui.ctx());
        self.new_thread
            .pump_images(ui.ctx(), self.images.can_upload);
        let loading_saved = self.keyring.loading();
        if let Some(result) = self.keyring.poll() {
            match result {
                Ok(saved_connection::Outcome::Loaded(Some(saved))) => {
                    self.connection = connection_form::ConnectionForm::launch(
                        true,
                        false,
                        Some(saved.url),
                        Some(saved.token),
                    );
                    self.apply_credentials(true);
                    self.connect(ui.ctx());
                }
                Ok(saved_connection::Outcome::Loaded(None)) => {
                    self.connection = None;
                    self.keyring_status.clear();
                    self.connect(ui.ctx());
                }
                Ok(saved_connection::Outcome::Saved) => {
                    self.keyring_status = "Connection saved in the operating system keyring.".into()
                }
                Ok(saved_connection::Outcome::Forgotten) => {
                    self.keyring_status = "Saved connection removed.".into()
                }
                Err(message) => {
                    if loading_saved {
                        self.connection = None;
                        self.connect(ui.ctx());
                    }
                    self.error = Some(message.into());
                }
            }
        }
        if let Some(mut b) = self.benchmark.take() {
            b.step(self, ui.ctx());
            self.benchmark = Some(b);
        }
        let open_settings = ui.input_mut(|input| shortcuts::take_settings(&mut input.events));
        self.settings.visible |= open_settings;
        self.workspace(ui);
        if self.settings.visible {
            self.approvals.draft_changed();
            if let Some(command) = self.settings.show(ui, &self.browser.projects, self.ready)
                && !self.write_command(&command)
            {
                self.draft_scope = None;
                self.settings.clear_connection();
            }
        }
        if let Some(b) = self.benchmark.as_mut() {
            b.sample(started);
        }
    }
}
impl Desktop {
    fn connection_menu(&mut self, ui: &mut egui::Ui) {
        ui.weak(&self.status);
        if self
            .connection
            .as_ref()
            .is_some_and(|form| !form.is_editing())
        {
            if self.backend.is_none() && ui.button("Reconnect").clicked() {
                self.connect(ui.ctx());
            }
            if (self.ready || self.backend.is_none())
                && ui.button("Edit connection").clicked()
                && let Some(form) = &mut self.connection
            {
                form.edit();
            }
        }
        if !self.replay && !self.keyring.loading() && self.connection.is_none() {
            if self.backend.is_none() && ui.button("Retry local server").clicked() {
                self.connect(ui.ctx());
            }
            if ui.button("Connect to server").clicked() {
                self.connection = connection_form::ConnectionForm::launch(true, false, None, None);
            }
        }
        if let Some(form) = &self.connection {
            if self.keyring.busy() {
                ui.spinner();
                ui.label("Accessing the operating system keyring…");
                if self.keyring.loading() && ui.button("Enter connection manually").clicked() {
                    self.keyring.skip_load();
                }
            } else if form.is_editing() || self.ready {
                ui.horizontal(|ui| {
                    if self.ready
                        && !form.is_editing()
                        && let Some((url, token)) = form.values()
                        && ui.button("Remember this connection").clicked()
                    {
                        self.keyring.start(
                            saved_connection::Operation::Save(saved_connection::Saved {
                                url: url.into(),
                                token: token.into(),
                            }),
                            ui.ctx(),
                        );
                    }
                    if ui.button("Forget saved connection").clicked() {
                        self.keyring
                            .start(saved_connection::Operation::Forget, ui.ctx());
                    }
                    if !self.keyring_status.is_empty() {
                        ui.label(&self.keyring_status);
                    }
                });
            }
        }
    }

    fn workspace(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("project-navigation")
            .default_size(256.0)
            .size_range(180.0..=380.0)
            .frame(
                egui::Frame::new()
                    .fill(ui.visuals().faint_bg_color)
                    .inner_margin(10),
            )
            .show(ui, |ui| {
                egui::Panel::bottom("workspace-utilities")
                    .frame(egui::Frame::new().inner_margin(4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("Settings").clicked() {
                                self.settings.visible = true;
                            }
                            ui.menu_button("Connection", |ui| self.connection_menu(ui));
                        });
                    });
                if self.ready {
                    self.navigation(ui);
                } else {
                    ui.weak(&self.status);
                }
            });
        if let Some(error) = &self.error {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(ui.visuals().error_fg_color, error);
            });
            if ui.small_button("Dismiss").clicked() {
                self.error = None;
            }
        }
        if let Some(form) = &mut self.connection
            && form.is_editing()
        {
            self.approvals.draft_changed();
            if self.files.has_edits() {
                ui.label("Changing the connection discards unsaved file edits.");
            }
            if !self.replay && ui.button("Use local workspace").clicked() {
                let switching = form.values().is_some();
                self.connection = None;
                if self.apply_credentials(switching) {
                    self.connect(ui.ctx());
                }
                return;
            }
            if let Some(changed) = form.show(ui)
                && self.apply_credentials(changed)
            {
                self.connect(ui.ctx());
            }
            return;
        }
        if self.ready && self.folder.visible {
            self.approvals.draft_changed();
            if let Some(command) = self.folder.show(ui)
                && !self.write_command(&command)
            {
                self.folder.interrupt();
            }
            return;
        }
        if self.ready && self.archive.visible {
            self.approvals.draft_changed();
            if let Some(command) = self.archive.show(ui)
                && !self.write_command(&command)
            {
                self.archive = archive::Panel::default();
            }
            return;
        }
        if self.ready && self.new_thread.is_open() {
            self.approvals.draft_changed();
            if let Some(command) = ui
                .push_id(("thread-drafts", self.scope), |ui| {
                    self.new_thread.show(ui, &self.browser.projects)
                })
                .inner
                && !self
                    .backend
                    .as_mut()
                    .is_some_and(|backend| backend.send_owned(command).is_ok())
            {
                self.new_thread.interrupt();
            }
            return;
        }
        if self.browser.selected().is_some() {
            ui.horizontal_wrapped(|ui| {
                ui.set_min_height(38.0);
                ui.add_space(12.0);
                if let Some((project, title)) = self
                    .browser
                    .selected()
                    .and_then(|id| self.browser.title_path(id))
                {
                    let limit = (ui.available_width() - 250.0).clamp(90.0, 520.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(limit, 25.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(project).weak()).truncate(),
                            );
                            ui.weak("/");
                            ui.add(
                                egui::Label::new(egui::RichText::new(title).strong()).truncate(),
                            );
                        },
                    );
                }
                if self.ready
                    && self.browser.can_interact()
                    && !self.new_thread.is_open()
                    && let Some(thread) = self.browser.selected()
                    && ui
                        .selectable_label(self.preview.visible(), "Browser preview")
                        .clicked()
                {
                    let command = self.preview.toggle(thread);
                    if !self.write_command(&command) {
                        self.preview.clear();
                    }
                }
                if self.ready
                    && self.browser.can_interact()
                    && !self.new_thread.is_open()
                    && ui.selectable_label(self.changes.open, "Changes").clicked()
                {
                    self.changes.open = !self.changes.open;
                    self.files.open = false;
                }
                if self.ready
                    && self.browser.can_interact()
                    && !self.new_thread.is_open()
                    && ui
                        .selectable_label(
                            self.files.open,
                            if self.files.has_edits() {
                                "Files •"
                            } else {
                                "Files"
                            },
                        )
                        .clicked()
                {
                    self.files.open = !self.files.open;
                    self.changes.open = false;
                }
            });
        }
        if self.ready && self.browser.can_interact() && self.preview.visible() {
            self.approvals.draft_changed();
            for command in self.preview.show(ui) {
                if !self.write_command(&command) {
                    self.preview.clear();
                    break;
                }
            }
            return;
        }
        if self.ready
            && self.browser.can_interact()
            && self.changes.open
            && let Some(thread) = self.browser.selected()
        {
            let command = egui::Panel::right("thread-changes")
                .default_size(420.0)
                .size_range(220.0..=800.0)
                .show(ui, |ui| {
                    ui.push_id((self.scope, thread), |ui| self.changes.show(ui, thread))
                        .inner
                })
                .inner;
            if let Some(command) = command
                && !self.write_command(&command)
            {
                self.changes.clear();
            }
        }
        if self.ready
            && self.browser.can_interact()
            && self.files.open
            && let Some(thread) = self.browser.selected()
        {
            let command = egui::Panel::right("workspace-files")
                .default_size(460.0)
                .size_range(220.0..=900.0)
                .show(ui, |ui| {
                    ui.push_id((self.scope, thread), |ui| self.files.show(ui))
                        .inner
                })
                .inner;
            if let Some(command) = command
                && !self.write_command(&command)
            {
                self.files.interrupt();
            }
        }
        if self.ready && self.browser.selected().is_none() && self.benchmark.is_none() {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.5 - 70.0).max(8.0));
                self.chat_ui(ui);
            });
            return;
        }
        if self.benchmark.is_none() {
            let scope = egui::IdSalt::new((self.scope, self.browser.selected()));
            ui.push_id(scope, |ui| {
                ui.add_enabled_ui(
                    self.ready
                        && self.browser.can_interact()
                        && !self.archive.archiving(self.browser.selected()),
                    |ui| self.chat_ui(ui),
                );
            });
            return;
        }
        let mut dock = self.dock.clone();
        DockArea::new(
            "T3 workspace",
            Bind::bound(&mut dock),
            &Tracked::new(Specs),
            self,
            DockConfig::default(),
        )
        .show(ui);
        self.dock = dock;
    }
}
impl DockPanels<bool> for Desktop {
    fn body(&mut self, terminal: &bool, ui: &mut egui::Ui, _: &mut BodyCx<'_>) {
        if self.ready && self.browser.selected().is_none() {
            if *terminal {
                ui.weak("Choose a thread to open its terminal.");
            } else {
                self.chat_ui(ui);
            }
            return;
        }
        let scope = egui::IdSalt::new((self.scope, self.browser.selected()));
        ui.push_id(scope, |ui| {
            ui.add_enabled_ui(
                self.ready
                    && self.browser.can_interact()
                    && !self.archive.archiving(self.browser.selected()),
                |ui| {
                    if *terminal {
                        self.terminal_ui(ui);
                    } else {
                        self.chat_ui(ui);
                    }
                },
            );
        });
    }
}
fn main() -> eframe::Result {
    app::run(
        AppSpec::new(
            "t3.desktop.native",
            "T3 Code",
            Defaults::new([960., 640.], [480., 320.]),
        ),
        Desktop::new,
    )
}

#[cfg(test)]
mod connection_tests {
    use super::*;

    fn directory(id: &str) -> workspace::Directory {
        serde_json::from_value(json!({
            "projects":[{"id":"p","title":"Work"}],
            "threads":[{"id":"a","title":"First","projectId":"p"},{"id":"b","title":"Second","projectId":"p"}],
            "selectedThreadId":id
        })).unwrap()
    }

    #[test]
    fn active_thread_keeps_the_composer_low_and_the_terminal_closed_by_default() {
        fn position(shape: &egui::Shape, name: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.job.text == name => Some(text.pos),
                egui::Shape::Vec(children) => {
                    children.iter().find_map(|shape| position(shape, name))
                }
                _ => None,
            }
        }

        let ctx = egui::Context::default();
        let spec = AppSpec::new(
            "t3.test.thread_layout",
            "Thread layout",
            Defaults::new([1100., 640.], [480., 320.]),
        );
        craft_ui_shell::install(
            &ctx,
            craft_ui_shell::InstallSpec::new(spec.shell_info, spec.window_system),
        )
        .unwrap();
        let mut app = Desktop::initial(None, false);
        app.ready = true;
        app.browser.update(directory("a"), &mut app.draft);
        app.approvals.update("a", &json!([])).unwrap();
        app.chat
            .update(&json!([
                {"id":"prompt","role":"user","text":"Prompt for layout"},
                {"id":"reply","role":"assistant","text":"Reply for layout"}
            ]))
            .unwrap();
        let mut output = egui::FullOutput::default();
        for _ in 0..3 {
            craft_ui_shell::shell::embed::before_input(&ctx, |_| app.frame_input());
            output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100., 640.),
                    )),
                    ..Default::default()
                },
                |ui| app.ui(ui),
            );
            output.textures_delta.clear();
        }
        let rendered = |name| {
            output
                .shapes
                .iter()
                .find_map(|shape| position(&shape.shape, name))
        };
        fn collect(shape: &egui::Shape, found: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(text) => found.push((text.galley.job.text.clone(), text.pos)),
                egui::Shape::Vec(children) => {
                    children.iter().for_each(|shape| collect(shape, found))
                }
                _ => {}
            }
        }
        let input = rendered("Send").unwrap_or_else(|| {
            let mut found = Vec::new();
            for shape in &output.shapes {
                collect(&shape.shape, &mut found);
            }
            panic!("missing Send paint shape: {found:?}");
        });
        let prompt = rendered("Prompt for layout").expect("the user turn renders");
        let reply = rendered("Reply for layout").expect("the assistant turn renders");
        assert!(
            (480.0..625.0).contains(&input.y) && input.y > reply.y + 80.0,
            "the composer stays at the bottom"
        );
        assert!(prompt.x > reply.x + 60.0, "user turns align to the right");
        assert!(rendered("Terminal").is_some());
        assert!(rendered("New terminal").is_none());
    }

    #[test]
    fn empty_workspace_renders_the_available_scratch_action_in_the_chat_dock() {
        let ctx = egui::Context::default();
        let spec = AppSpec::new(
            "t3.test.scratch",
            "Scratch",
            Defaults::new([960., 640.], [480., 320.]),
        );
        craft_ui_shell::install(
            &ctx,
            craft_ui_shell::InstallSpec::new(spec.shell_info, spec.window_system),
        )
        .unwrap();
        let mut app = Desktop::initial(None, false);
        app.ready = true;
        let mut shows_start = |available| {
            app.scratch.availability(&json!({"available": available}));
            craft_ui_shell::shell::embed::before_input(&ctx, |_| app.frame_input());
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(960., 640.),
                    )),
                    ..Default::default()
                },
                |ui| app.ui(ui),
            );
            output.textures_delta.clear();
            fn has_action(shape: &egui::Shape) -> bool {
                match shape {
                    egui::Shape::Text(text) => text.galley.job.text == "Start without a project",
                    egui::Shape::Vec(children) => children.iter().any(has_action),
                    _ => false,
                }
            }
            output.shapes.iter().any(|s| has_action(&s.shape))
        };
        assert!(!shows_start(false));
        assert!(shows_start(true));
    }

    #[test]
    fn scoped_text_restores_after_restart_and_only_confirmed_unchanged_sends_clear_it() {
        let path = std::env::temp_dir().join(new_thread::request_id());
        let profile = craft_settings::Location::Dir(path.clone());
        let ctx = egui::Context::default();
        let first = "1".repeat(64);
        let other = "2".repeat(64);
        let launch = |scope: &str| {
            let mut app = Desktop::initial(None, false);
            app.draft_location = profile.clone();
            app.bind_draft_scope(Some(scope), &ctx);
            app.browser.update(directory("a"), &mut app.draft);
            app
        };
        let mut app = launch(&first);
        app.draft = "pending send".into();
        app.browser.draft_edited(&app.draft);
        let request = app.browser.begin_send().unwrap();
        assert!(
            app.browser
                .finish_send("a", &request, false, &mut app.draft)
        );
        app.browser.update(directory("b"), &mut app.draft);
        app.draft = "other thread".into();
        app.browser.draft_edited(&app.draft);
        drop(app);
        let mut app = launch(&first);
        assert_eq!(app.draft, "pending send");
        let request = app.browser.begin_send().unwrap();
        app.browser.update(directory("b"), &mut app.draft);
        assert!(app.browser.finish_send("a", &request, true, &mut app.draft));
        assert_eq!(app.draft, "other thread");
        app.bind_draft_scope(Some(&other), &ctx);
        app.browser.update(directory("b"), &mut app.draft);
        assert!(app.draft.is_empty());
        app.bind_draft_scope(Some(&first), &ctx);
        app.browser.update(directory("b"), &mut app.draft);
        assert_eq!(app.draft, "other thread");
        app.browser.update(directory("a"), &mut app.draft);
        assert!(app.draft.is_empty());
        app.bind_draft_scope(None, &ctx);
        app.browser.update(directory("a"), &mut app.draft);
        app.draft = "unidentified in RAM".into();
        app.browser.draft_edited(&app.draft);
        drop(app);
        assert!(launch(&first).draft.is_empty());
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn a_deferred_composer_send_requires_the_same_thread_view() {
        let mut app = Desktop::initial(None, false);
        app.ready = true;
        app.browser.update(directory("a"), &mut app.draft);
        assert!(app.redirect_visible());
        app.archive.visible = true;
        assert!(!app.redirect_visible());
        app.archive.visible = false;
        app.folder.visible = true;
        assert!(!app.redirect_visible());
        app.folder.visible = false;
        app.new_thread.open();
        assert!(!app.redirect_visible());
        app.new_thread.hide();
        app.browser.pending = Some("b".into());
        assert!(!app.redirect_visible());
    }

    #[test]
    fn switching_credentials_discards_cached_and_current_thread_data() {
        let mut app = Desktop::initial(None, false);
        app.ready = true;
        app.browser.update(directory("a"), &mut app.draft);
        app.draft.push_str("first account draft");
        app.browser.update(directory("b"), &mut app.draft);
        app.draft.push_str("second draft");
        app.chat
            .update(&json!([{"role":"user","text":"cached transcript"}]))
            .unwrap();
        app.opened = true;
        app.screen.process(b"old terminal contents");
        assert!(!app.apply_credentials(false));
        assert_eq!(app.draft, "second draft");
        assert!(app.opened);
        assert!(app.apply_credentials(true));
        assert!(!app.ready);
        assert!(!app.opened);
        assert!(app.chat.iter().next().is_none());
        assert!(app.screen.screen().contents().is_empty());
        assert_eq!(app.browser.selected(), None);
        assert!(app.draft.is_empty());
        app.browser.update(directory("a"), &mut app.draft);
        assert!(app.draft.is_empty());
        assert_eq!(app.scope, 1);
    }
}

#[cfg(test)]
mod composer_keys {
    use super::*;

    #[test]
    fn shifted_enter_inserts_a_newline_and_only_unmodified_enter_submits() {
        let ctx = egui::Context::default();
        let mut draft = String::from("line");
        let frame = |draft: &mut String, events| {
            let mut submit = false;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let entry = ui.add(egui::TextEdit::multiline(draft).return_key(
                        egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, Key::Enter),
                    ));
                    entry.request_focus();
                    submit = entry.has_focus() && submit_enter(ui);
                },
            );
            out.textures_delta.clear();
            submit
        };
        let enter = |modifiers, repeat| egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers,
        };
        frame(&mut draft, vec![]);
        assert!(!frame(
            &mut draft,
            vec![enter(egui::Modifiers::SHIFT, false)]
        ));
        assert!(draft.contains('\n'));
        let release_enter = || egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let preedit = egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "にほ".into(),
            active_range_chars: None,
        });
        assert!(!frame(&mut draft, vec![release_enter(), preedit]));
        assert!(!frame(
            &mut draft,
            vec![enter(egui::Modifiers::NONE, false)]
        ));
        assert!(!frame(
            &mut draft,
            vec![
                release_enter(),
                egui::Event::Ime(egui::ImeEvent::Commit("日本".into())),
                enter(egui::Modifiers::NONE, false)
            ]
        ));
        assert!(draft.contains("日本"));
        assert!(!frame(&mut draft, vec![enter(egui::Modifiers::ALT, false)]));
        assert!(!frame(&mut draft, vec![enter(egui::Modifiers::NONE, true)]));
        assert!(frame(
            &mut draft,
            vec![
                egui::Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE
                },
                enter(egui::Modifiers::NONE, false)
            ]
        ));
    }
}
