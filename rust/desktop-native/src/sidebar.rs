use craft_ui_shell::{
    contract::{Bind, Entry, Show as _},
    pickers::Select,
};
use eframe::egui;
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub id: String,
    pub title: String,
    pub project_id: String,
    pub pinned: bool,
}
#[derive(Deserialize)]
struct Group {
    id: String,
    title: String,
    members: Vec<String>,
}
#[derive(Deserialize)]
pub struct Shelves {
    rows: Vec<Row>,
    groups: Vec<Group>,
    active: Vec<String>,
    combined: Vec<String>,
    working: Vec<String>,
    settled: Vec<String>,
    snoozed: Vec<String>,
    pinned: Vec<String>,
}
#[derive(Default)]
pub struct Sidebar {
    shelves: Option<Shelves>,
    filter: Option<String>,
    expanded: [bool; 3],
}
impl Sidebar {
    pub fn receive(&mut self, shelves: Option<Shelves>) {
        self.shelves = shelves;
    }
    pub fn available(&self) -> bool {
        self.shelves.is_some()
    }
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        projects: &[(String, String)],
        options: (bool, bool),
        selected: Option<&str>,
        mut show_row: impl FnMut(&mut egui::Ui, &str, &str, &str, &str, bool),
    ) -> Option<String> {
        let shelves = self.shelves.as_ref()?;
        let (working_enabled, grouping) = options;
        let individual;
        let groups = if grouping {
            &shelves.groups
        } else {
            individual = projects
                .iter()
                .map(|(id, title)| Group {
                    id: id.clone(),
                    title: title.clone(),
                    members: vec![id.clone()],
                })
                .collect();
            &individual
        };
        if let Some(id) = &self.filter {
            self.filter = groups
                .iter()
                .find(|g| g.members.contains(id))
                .map(|g| g.id.clone());
        }
        let entries: Vec<_> = std::iter::once(Entry::new(None, "All projects"))
            .chain(
                groups
                    .iter()
                    .map(|g| Entry::new(Some(g.id.clone()), g.title.clone())),
            )
            .collect();
        let mut new_project = None;
        ui.horizontal(|ui| {
            if let Some(choice) = Select::new(
                "Filter by project",
                Bind::given(self.filter.clone()),
                &entries,
            )
            .placeholder("All projects")
            .searchable()
            .show(ui)
            .events
            .committed()
            {
                self.filter.clone_from(choice);
            }
            if let Some(id) = &self.filter
                && ui
                    .small_button("+")
                    .on_hover_text("New thread in this project")
                    .clicked()
            {
                new_project = Some(id.clone());
            }
        });
        let group = self
            .filter
            .as_ref()
            .and_then(|id| groups.iter().find(|g| g.id == *id));
        let rows: HashMap<_, _> = shelves
            .rows
            .iter()
            .filter(|r| group.is_none_or(|g| g.members.contains(&r.project_id)))
            .map(|r| (r.id.as_str(), r))
            .collect();
        let project_names: HashMap<_, _> = projects
            .iter()
            .map(|(id, title)| (id.as_str(), title.as_str()))
            .collect();
        let mut paint = |ui: &mut egui::Ui, row: &Row| {
            let project = project_names
                .get(row.project_id.as_str())
                .copied()
                .unwrap_or("");
            ui.push_id(&row.id, |ui| {
                ui.weak(project);
                show_row(
                    ui,
                    &row.id,
                    &row.title,
                    &row.project_id,
                    project,
                    row.pinned,
                );
            });
        };
        let viewport = ui.available_height();
        egui::ScrollArea::vertical()
            .id_salt("shelves-scroll")
            .show(ui, |ui| {
                let start = ui.cursor().top();
                for (name, ids) in [
                    ("Pinned", &shelves.pinned),
                    (
                        "",
                        if working_enabled {
                            &shelves.active
                        } else {
                            &shelves.combined
                        },
                    ),
                ] {
                    let mut section = ids.iter().filter_map(|id| rows.get(id.as_str())).peekable();
                    if !name.is_empty() && section.peek().is_some() {
                        ui.strong(name);
                    }
                    for row in section {
                        paint(ui, row);
                    }
                }
                let lower = [
                    ("Working", &shelves.working),
                    ("Snoozed", &shelves.snoozed),
                    ("Settled", &shelves.settled),
                ];
                let sections: Vec<_> = lower
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, (name, ids))| {
                        let members: Vec<_> = ids
                            .iter()
                            .filter_map(|id| rows.get(id.as_str()).copied())
                            .collect();
                        (index == 2 || (!members.is_empty() && (index != 0 || working_enabled)))
                            .then_some((index, name, members))
                    })
                    .collect();
                let spacing = ui.spacing().item_spacing.y;
                let row_height = ui.text_style_height(&egui::TextStyle::Body)
                    + ui.spacing().interact_size.y
                    + 2. * spacing;
                let lower_height: f32 = sections
                    .iter()
                    .map(|(i, _, members)| {
                        ui.spacing().interact_size.y
                            + spacing
                            + row_height
                                * members
                                    .iter()
                                    .filter(|r| {
                                        self.expanded[*i] || selected == Some(r.id.as_str())
                                    })
                                    .count() as f32
                    })
                    .sum();
                ui.add_space((viewport - (ui.cursor().top() - start) - lower_height).max(0.));
                for (index, name, members) in sections {
                    let expanded = &mut self.expanded[index];
                    let label = format!(
                        "{name}  {}  {}",
                        members.len(),
                        if *expanded { "⌄" } else { "›" }
                    );
                    if ui.add(egui::Button::new(label).frame(false)).clicked() {
                        *expanded = !*expanded;
                    }
                    for row in members {
                        if *expanded || selected == Some(row.id.as_str()) {
                            paint(ui, row);
                        }
                    }
                }
            });
        new_project
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_thread_stays_visible_and_project_filter_applies_to_every_shelf() {
        let mut sidebar = Sidebar::default();
        let shelves = serde_json::json!({
            "groups":[{"id":"p","title":"Repo","members":["p","other-checkout"]},{"id":"q","title":"Q","members":["q"]}],
            "rows":[{"id":"a","projectId":"p","title":"Active","pinned":false},
                {"id":"w","projectId":"other-checkout","title":"Working","pinned":false},
                {"id":"w2","projectId":"p","title":"Working second","pinned":false},
                {"id":"s","projectId":"q","title":"Settled","pinned":false}],
            "active":["a"],"combined":["w2","a","w"],"working":["w","w2"],
            "settled":["s"],"snoozed":[],"pinned":[]
        });
        sidebar.receive(Some(serde_json::from_value(shelves).unwrap()));
        sidebar.filter = Some("p".into());
        let projects = [
            ("p".into(), "Repo".into()),
            ("q".into(), "Q".into()),
            ("other-checkout".into(), "Checkout".into()),
        ];
        let ctx = egui::Context::default();
        let spec = crate::AppSpec::new(
            "t3.sidebar.test",
            "Sidebar",
            crate::Defaults::new([420., 560.], [200., 200.]),
        );
        craft_ui_shell::install(
            &ctx,
            craft_ui_shell::InstallSpec::new(spec.shell_info, spec.window_system),
        )
        .unwrap();
        let frame = |sidebar: &mut Sidebar, options, events| {
            craft_ui_shell::shell::embed::before_input(&ctx, |_| {
                crate::FrameInput::new(craft_ui_shell::runtime::env::RootEnv::default())
            });
            let mut visible = vec![];
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(420., 560.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    sidebar.show(
                        ui,
                        &projects,
                        options,
                        Some("w"),
                        |ui, id, label, _, _, _| {
                            ui.label(label);
                            visible.push(id.to_owned());
                        },
                    );
                },
            );
            output.textures_delta.clear();
            (visible, output.shapes)
        };
        frame(&mut sidebar, (true, true), vec![]);
        let (visible, shapes) = frame(&mut sidebar, (true, true), vec![]);
        assert_eq!(visible, ["a", "w"]);
        let pos = shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.job.text.starts_with("Working  2") => {
                    Some(s.shape.visual_bounding_rect().center())
                }
                _ => None,
            })
            .unwrap();
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(
            &mut sidebar,
            (true, true),
            vec![egui::Event::PointerMoved(pos), press(true)],
        );
        frame(&mut sidebar, (true, true), vec![press(false)]);
        assert_eq!(
            frame(&mut sidebar, (true, true), vec![]).0,
            ["a", "w", "w2"]
        );
        assert_eq!(
            frame(&mut sidebar, (false, true), vec![]).0,
            ["w2", "a", "w"]
        );
        assert_eq!(frame(&mut sidebar, (false, false), vec![]).0, ["w2", "a"]);
    }
}
