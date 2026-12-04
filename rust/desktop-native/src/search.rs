use craft_ui_shell::{
    contract::{Bind, Props as _, Show as _},
    runtime::focus,
    text::TextField,
};
use eframe::egui;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub thread_id: String,
    pub title: String,
    pub snippet: Option<String>,
    pub message_id: Option<String>,
    pub find_query: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Results {
    request_id: String,
    rows: Vec<Row>,
    pending: bool,
    error: Option<String>,
}

pub enum Action {
    Query(Value),
    Select(Row),
}

#[derive(Default)]
pub struct Search {
    query: String,
    sent: String,
    revision: u64,
    request: String,
    projects: BTreeSet<String>,
    dirty: bool,
    rows: Vec<Row>,
    highlight: Option<String>,
    pending: bool,
    error: Option<String>,
    composing: bool,
}

impl Search {
    pub fn active(&self) -> bool {
        !self.query.trim().is_empty()
    }

    pub fn refresh(&mut self) {
        self.dirty |= self.active();
    }

    pub fn reset(&mut self) {
        let revision = self.revision;
        *self = Self {
            revision,
            ..Default::default()
        };
    }

    pub fn receive(&mut self, result: Results) {
        if self.request != result.request_id || !self.active() {
            return;
        }
        self.rows = result.rows;
        self.pending = result.pending;
        self.error = result.error;
    }

    fn request(&mut self) -> Option<Action> {
        if !self.dirty && self.query == self.sent {
            return None;
        }
        self.revision += 1;
        self.request = self.revision.to_string();
        self.sent.clone_from(&self.query);
        self.highlight = None;
        self.rows.clear();
        self.pending = self.active();
        self.error = None;
        self.dirty = false;
        Some(Action::Query(
            json!({"requestId":self.request,"query":self.query,"projectIds":self.projects}),
        ))
    }

    fn active_index(&self) -> usize {
        self.highlight
            .as_ref()
            .and_then(|key| self.rows.iter().position(|r| &r.thread_id == key))
            .unwrap_or(0)
    }

    fn move_highlight(&mut self, step: isize) {
        if !self.rows.is_empty() {
            let i =
                (self.active_index() as isize + step).rem_euclid(self.rows.len() as isize) as usize;
            self.highlight = Some(self.rows[i].thread_id.clone());
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, projects: &[(String, String)]) -> Option<Action> {
        let field = TextField::search("Search threads", Bind::bound(&mut self.query))
            .id_salt("sidebar-search")
            .placeholder("Search")
            .show(ui);
        if self.active() && projects.len() > 1 {
            let label = match self.projects.len() {
                0 => "All projects".to_owned(),
                1 => projects
                    .iter()
                    .find(|(id, _)| self.projects.contains(id))
                    .map(|(_, label)| label.clone())
                    .unwrap_or_default(),
                n => format!("{n} projects"),
            };
            ui.menu_button(label, |ui| {
                if ui
                    .selectable_label(self.projects.is_empty(), "All projects")
                    .clicked()
                    && !self.projects.is_empty()
                {
                    self.projects.clear();
                    self.dirty = true;
                }
                for (id, title) in projects {
                    let mut on = self.projects.contains(id);
                    if ui.checkbox(&mut on, title).changed() {
                        if on {
                            self.projects.insert(id.clone());
                        } else {
                            self.projects.remove(id);
                        }
                        self.dirty = true;
                    }
                }
            });
        }
        let count = self.projects.len();
        self.projects
            .retain(|id| projects.iter().any(|(project, _)| project == id));
        self.dirty |= self.active() && self.projects.len() != count;
        if let Some(action) = self.request() {
            return Some(action);
        }
        if !self.active() {
            self.composing = false;
            return None;
        }
        let focused = focus::is_focused(ui.ctx(), field.response.id);
        let mut stepped = false;
        if focused || field.submitted {
            let mut input_method = self.composing;
            ui.input(|i| {
                for e in &i.events {
                    match e {
                        egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                            self.composing = !text.is_empty();
                            input_method |= self.composing;
                        }
                        egui::Event::Ime(egui::ImeEvent::Commit(_)) => {
                            self.composing = false;
                            input_method = true;
                        }
                        _ => {}
                    }
                }
            });
            if !input_method {
                if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                    self.move_highlight(1);
                    stepped = true;
                }
                if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                    self.move_highlight(-1);
                    stepped = true;
                }
                if field.submitted
                    && let Some(row) = self.rows.get(self.active_index())
                {
                    return Some(Action::Select(row.clone()));
                }
            }
        } else {
            self.composing = false;
        }
        if self.rows.is_empty() {
            ui.weak(self.error.as_deref().unwrap_or(if self.pending {
                "Searching thread messages…"
            } else {
                "No matching threads"
            }));
            return None;
        }
        let active = self.active_index();
        let mut action = None;
        let hover = ui.input(|i| i.pointer.delta() != egui::Vec2::ZERO);
        egui::ScrollArea::vertical()
            .id_salt("thread-search-results")
            .show(ui, |ui| {
                for (index, row) in self.rows.iter().enumerate() {
                    let label = match &row.snippet {
                        Some(snippet) => format!("{}\n{}", row.title, snippet),
                        None => row.title.clone(),
                    };
                    let response = ui
                        .push_id(&row.thread_id, |ui| {
                            ui.selectable_label(index == active, label)
                        })
                        .inner;
                    if stepped && index == active {
                        response.scroll_to_me(None);
                    }
                    if hover && response.hovered() {
                        self.highlight = Some(row.thread_id.clone());
                    }
                    if response.clicked() {
                        action = Some(Action::Select(row.clone()));
                    }
                }
            });
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn receive(s: &mut Search, id: &str, keys: &[&str]) {
        s.receive(serde_json::from_value(json!({"requestId":id,"pending":false,"rows":keys.iter().map(|k|json!({"threadId":k,"title":k})).collect::<Vec<_>>()})).unwrap());
    }
    #[test]
    fn stale_search_is_ignored_and_highlight_tracks_id_across_late_results() {
        let mut s = Search {
            query: "food".into(),
            ..Default::default()
        };
        s.request();
        receive(&mut s, "1", &["a", "b"]);
        s.move_highlight(-1);
        assert_eq!(s.active_index(), 1);
        receive(&mut s, "1", &["x", "a", "b"]);
        assert_eq!(s.active_index(), 2);
        s.move_highlight(1);
        assert_eq!(s.active_index(), 0);
        s.query = "drink".into();
        s.request();
        receive(&mut s, "1", &["old"]);
        assert!(s.rows.is_empty());
        receive(&mut s, "2", &["fresh"]);
        assert_eq!(s.rows[0].thread_id, "fresh");
        s.reset();
        s.query = "drink".into();
        s.request();
        receive(&mut s, "2", &["foreign"]);
        assert!(s.rows.is_empty());
    }
}
