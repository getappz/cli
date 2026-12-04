use craft_settings::{Location, Settings, SettingsStore};
use craft_theme::ModeChoice;
use craft_ui_shell::{
    choice::Switch,
    contract::{Bind, Props as _, Show as _},
    runtime::env::RootEnv,
    text::TextField,
};
use eframe::egui;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Device {
    mode: ModeChoice,
    confirm_archive: bool,
    confirm_unpin: bool,
    project_grouping: bool,
    working_shelf: bool,
}
impl Default for Device {
    fn default() -> Self {
        Self {
            mode: ModeChoice::System,
            confirm_archive: false,
            confirm_unpin: false,
            project_grouping: true,
            working_shelf: true,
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
                    for (key, label, description, choices) in ROWS {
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
                        ui.separator();
                        setting_row(ui, label, description, 178., |ui| {
                            egui::ComboBox::from_id_salt(("project-setting", key))
                                .width(168.)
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
                                })
                                .response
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
const ROWS: &[(&str, &str, &str, Choices)] = &[
    (
        "defaultAutoPull",
        "Automatically pull",
        "Keep the default branch current when the checkout has no local changes or commits.",
        ON_OFF,
    ),
    (
        "removeAgentCreditsOnMerge",
        "Remove agent credits when merging",
        "Remove recognized agent credit lines from merge and squash messages while keeping human co-authors.",
        ON_OFF,
    ),
    (
        "pullRequestMergeMethod",
        "Default pull request merge method",
        "Choose how pull requests are merged by default.",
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
        "Choose which submodules to initialize in a worktree.",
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

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Page {
    #[default]
    General,
    Appearance,
    Providers,
    Projects,
}
impl Page {
    const ALL: [Self; 4] = [
        Self::General,
        Self::Appearance,
        Self::Providers,
        Self::Projects,
    ];
    fn title(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Appearance => "Appearance",
            Self::Providers => "Providers",
            Self::Projects => "Projects",
        }
    }
    fn keywords(self) -> &'static str {
        match self {
            Self::General => "confirmations archive unpin device defaults",
            Self::Appearance => "color scheme light dark system theme",
            Self::Providers => "agent model authentication provider",
            Self::Projects => "project defaults source control worktree merge submodules pull",
        }
    }
    fn matches(self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        self.title().to_lowercase().contains(&query) || self.keywords().contains(&query)
    }
}

fn nav_entry(ui: &mut egui::Ui, page: Page, selected: bool) -> egui::Response {
    let (r, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 32.), egui::Sense::click());
    let label = page.title();
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, label)
    });
    let p = ui.painter();
    let ink = if selected {
        ui.visuals().text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    if selected || response.hovered() || response.has_focus() {
        p.rect_filled(
            r,
            8,
            if selected {
                ui.visuals().window_fill
            } else {
                ui.visuals().widgets.hovered.weak_bg_fill
            },
        );
    }
    let c = egui::pos2(r.left() + 16., r.center().y);
    let stroke = egui::Stroke::new(1.25, ink);
    let line = |a: (f32, f32), b: (f32, f32)| {
        p.line_segment([c + egui::vec2(a.0, a.1), c + egui::vec2(b.0, b.1)], stroke)
    };
    match page {
        Page::General => {
            line((-6., -3.), (6., -3.));
            line((-6., 3.), (6., 3.));
            for (x, y) in [(-2., -3.), (3., 3.)] {
                p.circle(c + egui::vec2(x, y), 2., ui.visuals().window_fill, stroke);
            }
        }
        Page::Appearance => {
            p.circle_stroke(c, 6.4, stroke);
            for (x, y) in [(-3., -1.), (0., -3.), (3., -1.)] {
                p.circle_filled(c + egui::vec2(x, y), 1., ink);
            }
        }
        Page::Providers => {
            p.rect_stroke(
                egui::Rect::from_center_size(c, egui::vec2(12., 9.)),
                2,
                stroke,
                egui::StrokeKind::Inside,
            );
            line((0., -7.), (0., -4.));
            for x in [-2., 2.] {
                p.circle_filled(c + egui::vec2(x, 0.), 1., ink);
            }
        }
        Page::Projects => {
            p.rect_stroke(
                egui::Rect::from_center_size(c, egui::vec2(13., 12.)),
                2,
                stroke,
                egui::StrokeKind::Inside,
            );
            line((-6., -2.), (6., -2.));
            line((-1., -2.), (-1., 5.));
        }
    }
    p.text(
        egui::pos2(r.left() + 32., c.y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(14.),
        ink,
    );
    response
}
fn border(ui: &egui::Ui) -> egui::Stroke {
    ui.visuals().widgets.noninteractive.bg_stroke
}
fn section(ui: &mut egui::Ui, title: &str) {
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        ui.label(egui::RichText::new(title).size(16.0).strong());
    });
    ui.add_space(8.0);
}
fn card(ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(ui.visuals().window_fill)
        .stroke(border(ui))
        .corner_radius(12)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            body(ui);
        });
}
fn setting_row(
    ui: &mut egui::Ui,
    title: &str,
    description: &str,
    control_width: f32,
    control: impl FnOnce(&mut egui::Ui) -> egui::Response,
) {
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(16, 15))
        .show(ui, |ui| {
            let width = ui.available_width();
            let response = if width < control_width + 160.0 {
                ui.label(egui::RichText::new(title).strong());
                ui.weak(description);
                control(ui)
            } else {
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(width - control_width - 12.0, 0.),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.label(egui::RichText::new(title).strong());
                            ui.weak(description);
                        },
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), control)
                        .inner
                })
                .inner
            };
            ui.ctx()
                .accesskit_node_builder(response.id, |node| node.set_label(title));
        });
}
fn wireframe(p: &egui::Painter, r: egui::Rect, dark: bool) {
    let (bg, rail, ink, bubble) = if dark {
        (
            egui::Color32::from_gray(27),
            egui::Color32::from_gray(34),
            egui::Color32::from_gray(85),
            egui::Color32::from_gray(54),
        )
    } else {
        (
            egui::Color32::from_gray(253),
            egui::Color32::from_gray(244),
            egui::Color32::from_gray(196),
            egui::Color32::from_gray(230),
        )
    };
    let paint = |x: f32, y: f32, w: f32, h: f32, round: u8, color| {
        let rect = egui::Rect::from_min_size(
            r.min + egui::vec2(x * r.width(), y * r.height()),
            egui::vec2(w * r.width(), h * r.height()),
        );
        p.rect_filled(rect, round, color);
    };
    p.rect_filled(r, 6, bg);
    paint(0., 0., 0.21, 1., 4, rail);
    for y in [0.13, 0.22, 0.31] {
        paint(0.04, y, 0.11, 0.025, 2, ink);
    }
    paint(0.49, 0.1, 0.23, 0.1, 4, bubble);
    paint(0.27, 0.28, 0.34, 0.042, 2, ink);
    paint(0.27, 0.38, 0.25, 0.042, 2, ink);
    paint(0.26, 0.78, 0.66, 0.14, 4, rail);
    paint(0.29, 0.84, 0.21, 0.024, 2, ink);
    paint(0.76, 0.08, 0.18, 0.42, 4, rail);
    for y in [0.15, 0.26, 0.37] {
        paint(0.79, y, 0.11, 0.022, 2, ink);
    }
}
fn mode_tile(ui: &mut egui::Ui, mode: ModeChoice, name: &str, selected: bool) -> bool {
    let size = egui::vec2(
        ui.available_width(),
        (ui.available_width() * 0.58).clamp(62., 140.) + 34.,
    );
    let (r, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, name)
    });
    let p = ui.painter();
    let stroke = if selected || response.has_focus() {
        egui::Stroke::new(2., ui.visuals().selection.stroke.color)
    } else {
        border(ui)
    };
    p.rect(
        r,
        10,
        if response.hovered() {
            ui.visuals().faint_bg_color
        } else {
            ui.visuals().window_fill
        },
        stroke,
        egui::StrokeKind::Inside,
    );
    let preview = egui::Rect::from_min_max(r.min + egui::vec2(7., 7.), r.max - egui::vec2(7., 26.));
    wireframe(p, preview, mode == ModeChoice::Dark);
    if mode == ModeChoice::System {
        let right =
            egui::Rect::from_min_max(egui::pos2(preview.center().x, preview.top()), preview.max);
        wireframe(
            &p.with_clip_rect(right.intersect(p.clip_rect())),
            preview,
            true,
        );
    }
    p.rect_stroke(preview, 6, border(ui), egui::StrokeKind::Inside);
    p.text(
        egui::pos2(r.center().x, r.bottom() - 13.),
        egui::Align2::CENTER_CENTER,
        name,
        egui::FontId::proportional(12.),
        ui.visuals().text_color(),
    );
    response.clicked()
}

pub struct Panel {
    pub visible: bool,
    page: Page,
    search: String,
    restore: bool,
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
            search: String::new(),
            restore: false,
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
        self.close();
        self.draft_mode = self.saved_mode;
    }
    pub fn receive(&mut self, kind: &str, v: &Value) {
        if kind == "providerSettings" {
            self.providers.receive(v);
        } else {
            self.defaults.receive(v);
        }
    }
    pub fn project_grouping(&self) -> bool {
        self.device.get().project_grouping
    }
    pub fn working_shelf(&self) -> bool {
        self.device.get().working_shelf
    }
    pub fn confirm_thread_archive(&self) -> bool {
        self.device.get().confirm_archive
    }
    pub fn confirm_thread_unpin(&self) -> bool {
        self.device.get().confirm_unpin
    }

    fn persist(&mut self, next: Device) {
        let old = self.device.get().clone();
        if self.device.is_read_only() {
            self.message = Some("Device settings are read only.".into());
        } else {
            self.device.update(|state| *state = next);
            if self.device.flush().is_err() {
                self.device.update(|state| *state = old);
                self.message = Some("Could not save device settings.".into());
            } else {
                self.message = None;
            }
        }
        self.saved_mode = self.device.get().mode;
        self.draft_mode = self.saved_mode;
    }

    fn apply(&mut self, ctx: &egui::Context) {
        self.persist(Device {
            mode: self.draft_mode,
            ..self.device.get().clone()
        });
        ctx.request_repaint();
    }

    fn close(&mut self) {
        self.visible = false;
        self.page = Page::General;
        self.search.clear();
        self.restore = false;
        self.message = None;
        if let Some(s) = &self.defaults.snapshot {
            self.defaults.draft = s.values.clone();
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        projects: &[(String, String)],
        connected: bool,
    ) -> Option<Value> {
        let viewport = ui.ctx().content_rect().size();
        let inset = if viewport.x < 640. {
            0.
        } else if viewport.x >= 1024. {
            40.
        } else {
            24.
        };
        let size = (viewport - egui::vec2(inset * 2., inset * 2.))
            .min(egui::vec2(1280., 960.))
            .max(egui::vec2(240., 220.));
        let fill = ui.visuals().window_fill;
        let frame = egui::Frame::new()
            .fill(fill)
            .stroke(border(ui))
            .corner_radius(if inset == 0. { 0 } else { 16 })
            .shadow(egui::epaint::Shadow {
                offset: [0, 12],
                blur: 36,
                spread: 0,
                color: egui::Color32::from_black_alpha(55),
            });
        let modal = egui::Modal::new(ui.make_persistent_id("settings-route"))
            .frame(frame)
            .backdrop_color(egui::Color32::from_black_alpha(if ui.visuals().dark_mode {
                90
            } else {
                33
            }))
            .show(ui.ctx(), |ui| {
                let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                let nav_width = if size.x < 640. { 116. } else { 240. };
                let (nav, main) = rect.split_left_right_at_x(rect.left() + nav_width);
                let (header, content) = main.split_top_bottom_at_y(main.top() + 48.);
                ui.painter().rect_filled(
                    nav,
                    egui::CornerRadius {
                        nw: 16,
                        sw: 16,
                        ne: 0,
                        se: 0,
                    },
                    ui.visuals().faint_bg_color,
                );
                ui.painter().vline(nav.right(), nav.y_range(), border(ui));
                ui.painter()
                    .hline(header.x_range(), header.bottom(), border(ui));
                ui.scope_builder(
                    egui::UiBuilder::new().max_rect(nav.shrink2(egui::vec2(8., 10.))),
                    |ui| self.navigation(ui),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(header.shrink2(egui::vec2(12., 6.)))
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    |ui| {
                        ui.weak("Settings");
                        ui.weak("/");
                        ui.strong(self.page.title());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let close = ui
                                .add(
                                    egui::Button::new("×")
                                        .frame(false)
                                        .min_size(egui::vec2(28., 28.)),
                                )
                                .on_hover_text("Close settings");
                            close.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::Role::Button,
                                    true,
                                    "Close settings",
                                )
                            });
                            if close.clicked() {
                                ui.close();
                            }
                            if self.page == Page::General
                                && ui
                                    .add(egui::Button::new("Restore device defaults").frame(false))
                                    .clicked()
                            {
                                self.restore = true;
                            }
                        });
                    },
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(content), |ui| {
                    ui.set_clip_rect(content.intersect(ui.clip_rect()));
                    egui::ScrollArea::vertical()
                        .id_salt(("settings-page", self.page.title()))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let width = ui.available_width().min(896.);
                            let margin = ((ui.available_width() - width) / 2.
                                + if width < 400. { 12. } else { 24. })
                            .max(0.);
                            let body = egui::Rect::from_min_max(
                                ui.cursor().min + egui::vec2(margin, 24.),
                                egui::pos2(ui.max_rect().right() - margin, ui.max_rect().bottom()),
                            );
                            ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
                                self.content(ui, projects, connected)
                            })
                            .inner
                        })
                        .inner
                })
                .inner
            });
        if modal.should_close() {
            self.close();
        }
        modal.inner
    }

    fn navigation(&mut self, ui: &mut egui::Ui) {
        let field = TextField::search("Search settings", Bind::bound(&mut self.search))
            .id_salt("settings-search")
            .placeholder("Search")
            .show(ui);
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F)) {
            field.response.request_focus();
        }
        let query = self.search.trim().to_owned();
        let mut any = false;
        ui.add_space(12.);
        for page in Page::ALL {
            if !page.matches(&query) {
                continue;
            }
            any = true;
            if query.is_empty() && matches!(page, Page::Projects | Page::Providers) {
                ui.add_space(12.);
                ui.weak(if page == Page::Projects {
                    "Code"
                } else {
                    "Agents"
                });
            }
            let response = nav_entry(ui, page, self.page == page);
            if response.clicked()
                || (field.submitted
                    && !query.is_empty()
                    && Page::ALL.into_iter().find(|p| p.matches(&query)) == Some(page))
            {
                self.page = page;
                self.search.clear();
                self.restore = false;
            }
        }
        if !any {
            ui.weak("No settings found");
        }
    }

    fn content(
        &mut self,
        ui: &mut egui::Ui,
        projects: &[(String, String)],
        connected: bool,
    ) -> Option<Value> {
        let mut command = None;
        match self.page {
            Page::General => {
                if self.restore {
                    section(ui, "Restore device defaults?");
                    ui.label(
                        "Reset appearance and thread confirmation preferences on this device.",
                    );
                    ui.horizontal(|ui| {
                        if ui.button("Restore defaults").clicked() {
                            self.persist(Device::default());
                            self.restore = false;
                            ui.ctx().request_repaint();
                        }
                        if ui.button("Cancel").clicked() {
                            self.restore = false;
                        }
                    });
                    ui.add_space(18.);
                }
                let mut device = self.device.get().clone();
                section(ui, "Sidebar");
                card(ui, |ui| {
                    setting_row(
                        ui,
                        "Project grouping",
                        "Combine matching repositories in the project filter.",
                        46.,
                        |ui| {
                            Switch::new(Bind::bound(&mut device.project_grouping))
                                .id_salt("project-grouping")
                                .show(ui)
                                .response
                        },
                    );
                    ui.separator();
                    setting_row(
                        ui,
                        "Working section",
                        "Fold working and monitoring threads into a Working section. They return to the top of the inbox when they need you.",
                        46.,
                        |ui| {
                            Switch::new(Bind::bound(&mut device.working_shelf))
                                .id_salt("working-shelf")
                                .show(ui)
                                .response
                        },
                    );
                });
                ui.add_space(18.);
                section(ui, "Confirmations");
                card(ui, |ui| {
                    setting_row(
                        ui,
                        "Unpin confirmation",
                        "Ask before unpinning a thread from the pinned section.",
                        46.,
                        |ui| {
                            Switch::new(Bind::bound(&mut device.confirm_unpin))
                                .id_salt("confirm-unpin")
                                .show(ui)
                                .response
                        },
                    );
                    ui.separator();
                    setting_row(
                        ui,
                        "Archive confirmation",
                        "Require a second click before archiving a thread.",
                        46.,
                        |ui| {
                            Switch::new(Bind::bound(&mut device.confirm_archive))
                                .id_salt("confirm-archive")
                                .show(ui)
                                .response
                        },
                    );
                });
                if device != *self.device.get() {
                    self.persist(device);
                }
            }
            Page::Appearance => {
                section(ui, "Color scheme");
                ui.columns(3, |cols| {
                    for (col, (mode, label)) in cols.iter_mut().zip([
                        (ModeChoice::System, "System"),
                        (ModeChoice::Light, "Light"),
                        (ModeChoice::Dark, "Dark"),
                    ]) {
                        if mode_tile(col, mode, label, self.saved_mode == mode)
                            && self.saved_mode != mode
                        {
                            self.draft_mode = mode;
                            self.apply(col.ctx());
                        }
                    }
                });
            }
            _ if !connected => {
                ui.weak("Connect to a server to view these settings.");
            }
            Page::Projects => {
                section(ui, "Project defaults");
                card(ui, |ui| {
                    egui::Frame::new()
                        .inner_margin(16)
                        .show(ui, |ui| command = self.defaults.show(ui, projects));
                });
            }
            Page::Providers => {
                section(ui, "Configured providers");
                card(ui, |ui| {
                    egui::Frame::new()
                        .inner_margin(16)
                        .show(ui, |ui| command = self.providers.show(ui));
                });
            }
        }
        if let Some(message) = &self.message {
            ui.colored_label(ui.visuals().error_fg_color, message);
        }
        ui.add_space(32.);
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn settings_route_navigation_and_theme_tiles_work_through_pointer_input() {
        let mut panel = Panel::new(Location::Memory);
        panel.visible = true;
        let ctx = egui::Context::default();
        let spec = crate::AppSpec::new(
            "t3.settings.test",
            "Settings",
            crate::Defaults::new([1080., 720.], [400., 300.]),
        );
        craft_ui_shell::install(
            &ctx,
            craft_ui_shell::InstallSpec::new(spec.shell_info, spec.window_system),
        )
        .unwrap();
        let frame = |panel: &mut Panel, events: Vec<egui::Event>| {
            craft_ui_shell::shell::embed::before_input(&ctx, |_| {
                crate::FrameInput::new(panel.root())
            });
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1080., 720.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    panel.show(ui, &[], true);
                },
            );
            out.textures_delta.clear();
            out.shapes
        };
        let label = |shapes: &[egui::epaint::ClippedShape], name: &str| {
            shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(text) if text.galley.job.text == name => {
                        Some(s.shape.visual_bounding_rect().center())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        let click = |panel: &mut Panel, pos| {
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            frame(panel, vec![egui::Event::PointerMoved(pos), button(true)]);
            frame(panel, vec![button(false)]);
        };
        frame(&mut panel, vec![]);
        let general = frame(&mut panel, vec![]);
        assert!(label(&general, "Confirmations").x > label(&general, "General").x + 150.);
        click(&mut panel, label(&general, "Appearance"));
        let appearance = frame(&mut panel, vec![]);
        click(&mut panel, label(&appearance, "Dark"));
        assert_eq!(panel.root().mode, ModeChoice::Dark);
        assert!(panel.visible);
    }

    #[test]
    fn existing_appearance_profiles_upgrade_with_default_confirmations() {
        let dev: Device = serde_json::from_value(json!({"mode":ModeChoice::Dark})).unwrap();
        assert_eq!(dev.mode, ModeChoice::Dark);
        assert!(dev.project_grouping && dev.working_shelf);
        assert!(!dev.confirm_archive && !dev.confirm_unpin);
        let mut panel = Panel::new(Location::Memory);
        panel.persist(Device {
            confirm_archive: true,
            confirm_unpin: true,
            ..dev
        });
        assert!(panel.confirm_thread_archive() && panel.confirm_thread_unpin());
        panel.persist(Device::default());
        assert!(!panel.confirm_thread_archive() && !panel.confirm_thread_unpin());
    }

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
