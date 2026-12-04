use crate::new_thread::request_id;
use crate::transcript::MarkdownView;
use craft_behavior::{DisplayOrder, ItemSource, Selection};
use craft_ui_shell::{
    contract::{Bind, CollectionEvent, Props as _, Show as _, ShowCollection as _, Sizing},
    list::{List, ListRow},
    text::TextField,
};
use eframe::egui;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Deserialize)]
struct Entry {
    path: String,
    kind: String,
}

#[derive(Default, Deserialize)]
struct Access {
    cwd: String,
    read: bool,
    write: bool,
}

fn path_label(path: &str) -> String {
    let text = crate::approval_text::approval_text_parts(path);
    let mut label = String::new();
    for part in text.parts {
        label.push_str(&part.text);
    }
    if text.hidden_length > 0 {
        label.push('…');
    }
    for part in text.tail {
        label.push_str(&part.text);
    }
    label.replace('\n', "\\n").replace('\t', "\\t")
}

struct Rows(Vec<(Entry, usize, bool)>, HashMap<String, usize>);

impl DisplayOrder<String> for Rows {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn key(&self, at: usize) -> String {
        self.0[at].0.path.clone()
    }
    fn index_of(&self, key: &String) -> Option<usize> {
        self.1.get(key).copied()
    }
    fn depth(&self, at: usize) -> usize {
        self.0[at].1
    }
    fn has_children(&self, at: usize) -> bool {
        self.0[at].0.kind == "directory"
    }
    fn open(&self, at: usize) -> bool {
        self.0[at].2
    }
    fn text(&self, at: usize) -> Option<std::borrow::Cow<'_, str>> {
        Some(self.0[at].0.path.rsplit('/').next()?.into())
    }
}
impl ItemSource<String> for Rows {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    contents: String,
    byte_length: u64,
    revision: String,
    editable: bool,
    truncated: bool,
}

struct Draft {
    base: String,
    revision: String,
    text: String,
}

impl Draft {
    fn from_server(file: &Snapshot) -> Self {
        Self {
            base: file.contents.clone(),
            revision: file.revision.clone(),
            text: file.contents.clone(),
        }
    }
    fn dirty(&self) -> bool {
        self.text != self.base
    }
}

fn markdown_path(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, ext)| {
        ["md", "mdx", "markdown", "mdown", "mkd"]
            .iter()
            .any(|kind| ext.eq_ignore_ascii_case(kind))
    })
}

struct Document {
    path: String,
    server: Snapshot,
    draft: Draft,
    preview: Option<MarkdownView>,
}

impl Document {
    fn can_preview(&self) -> bool {
        // The native files protocol reads up to one MiB. Never present partial Markdown as complete.
        markdown_path(&self.path)
            && !self.server.truncated
            && self.draft.text.len() <= 64 * 1024 * 1024
    }

    fn change_task(&mut self, offset: usize, checked: bool) {
        if !self.server.editable || self.server.revision != self.draft.revision {
            return;
        }
        let end = offset.saturating_add(3);
        if let Some("[ ]" | "[x]" | "[X]") = self.draft.text.get(offset..end) {
            self.draft
                .text
                .replace_range(offset + 1..offset + 2, if checked { "x" } else { " " });
            self.preview = None;
        }
    }
}

struct Request {
    op: &'static str,
    path: String,
    submitted: Option<String>,
}

#[derive(Default)]
pub struct Panel {
    pub open: bool,
    thread: String,
    access: Access,
    directories: HashMap<String, Vec<Entry>>,
    truncated: HashSet<String>,
    expanded: HashSet<String>,
    cached_rows: Option<std::sync::Arc<Rows>>,
    selection: Selection<String>,
    query: String,
    matches: Vec<Entry>,
    search_due: Option<std::time::Instant>,
    more_matches: bool,
    requests: HashMap<String, Request>,
    path: Option<String>,
    doc: Option<Document>,
    // The session owner discards the entire panel on a credential change.
    drafts: HashMap<(String, String, String), Draft>,
    error: Option<String>,
    discard: bool,
}

impl Panel {
    fn key(&self, path: &str) -> (String, String, String) {
        (
            self.thread.clone(),
            self.access.cwd.clone(),
            path.to_owned(),
        )
    }

    fn stash(&mut self) {
        if let Some(doc) = self.doc.take()
            && doc.draft.dirty()
        {
            self.drafts.insert(self.key(&doc.path), doc.draft);
        }
    }

    pub fn has_edits(&self) -> bool {
        !self.drafts.is_empty() || self.doc.as_ref().is_some_and(|d| d.draft.dirty())
    }

    pub fn interrupt(&mut self) {
        self.stash();
        let drafts = std::mem::take(&mut self.drafts);
        *self = Self {
            drafts,
            ..Default::default()
        };
    }

    pub fn access(&mut self, thread: &str, value: &Value) {
        let Ok(access) = Access::deserialize(value) else {
            return;
        };
        if self.thread != thread || self.access.cwd != access.cwd {
            self.interrupt();
        }
        self.thread = thread.to_owned();
        self.access = access;
    }

    fn pending(&self, op: &str, path: &str) -> bool {
        self.requests.values().any(|r| r.op == op && r.path == path)
    }

    fn request(&mut self, op: &'static str, path: &str) -> Value {
        let id = request_id();
        let mut value = json!({"op":op,"path":path});
        let mut submitted = None;
        if op == "save"
            && let Some(doc) = &self.doc
        {
            value["revision"] = json!(doc.draft.revision);
            value["contents"] = json!(doc.draft.text);
            submitted = Some(doc.draft.text.clone());
        }
        self.requests.insert(
            id.clone(),
            Request {
                op,
                path: path.to_owned(),
                submitted,
            },
        );
        self.error = None;
        json!({"type":"workspaceFile","threadId":self.thread,"requestId":id,"value":value})
    }

    fn open_file(&mut self, path: &str) -> Value {
        self.stash();
        self.path = Some(path.to_owned());
        self.discard = false;
        self.requests.retain(|_, r| r.op != "read");
        self.request("read", path)
    }

    pub fn result(&mut self, value: &Value) {
        let Some(id) = value["requestId"].as_str() else {
            return;
        };
        let Some(request) = self.requests.remove(id) else {
            return;
        };
        let path = &request.path;
        if value["path"].as_str() != Some(path) || value["op"].as_str() != Some(request.op) {
            return;
        }
        if let Some(error) = value["error"].as_str() {
            self.error = Some(error.to_owned());
            return;
        }
        match request.op {
            "search" => {
                self.matches = Vec::<Entry>::deserialize(&value["entries"]).unwrap_or_default();
                self.more_matches = value["truncated"] == true;
            }
            "list" => match Vec::<Entry>::deserialize(&value["entries"]) {
                Ok(entries) => {
                    if value["truncated"] == true {
                        self.truncated.insert(path.clone());
                    } else {
                        self.truncated.remove(path);
                    }
                    self.directories.insert(path.clone(), entries);
                    self.cached_rows = None;
                }
                Err(_) => self.error = Some("Invalid directory listing.".into()),
            },
            "read" if self.path.as_ref() == Some(path) => {
                let Ok(server) = Snapshot::deserialize(value) else {
                    self.error = Some("Invalid file response.".into());
                    return;
                };
                let key = self.key(path);
                let draft = self
                    .drafts
                    .remove(&key)
                    .filter(|d| d.text != server.contents)
                    .unwrap_or_else(|| Draft::from_server(&server));
                self.doc = Some(Document {
                    path: path.clone(),
                    server,
                    draft,
                    preview: None,
                });
            }
            "save" => {
                let Some(revision) = value["revision"].as_str() else {
                    return;
                };
                let Some(text) = request.submitted else {
                    return;
                };
                if let Some(doc) = &mut self.doc
                    && &doc.path == path
                {
                    doc.server.contents = text.clone();
                    doc.server.byte_length = text.len() as u64;
                    doc.server.revision = revision.into();
                    doc.draft.base = text;
                    doc.draft.revision = revision.into();
                } else {
                    let key = self.key(path);
                    if let Some(draft) = self.drafts.get_mut(&key) {
                        draft.base = text;
                        draft.revision = revision.into();
                        if !draft.dirty() {
                            self.drafts.remove(&key);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn rows(&self) -> Rows {
        let mut rows = Vec::new();
        let mut pending = Vec::new();
        if let Some(root) = self.directories.get("") {
            pending.extend(root.iter().rev().map(|e| (e, 0)));
        }
        while let Some((entry, depth)) = pending.pop() {
            let open = self.expanded.contains(&entry.path);
            rows.push((entry.clone(), depth, open));
            if open && let Some(children) = self.directories.get(&entry.path) {
                pending.extend(children.iter().rev().map(|e| (e, depth + 1)));
            }
        }
        let indices = rows
            .iter()
            .enumerate()
            .map(|(i, (e, _, _))| (e.path.clone(), i))
            .collect();
        Rows(rows, indices)
    }

    fn tree(&mut self, ui: &mut egui::Ui) -> Option<Value> {
        let rows = match &self.cached_rows {
            Some(rows) => rows.clone(),
            None => {
                let rows = std::sync::Arc::new(self.rows());
                self.cached_rows = Some(rows.clone());
                rows
            }
        };
        if rows.0.is_empty() {
            if self.directories.contains_key("") {
                ui.weak("This folder is empty.");
            }
            return None;
        }
        let last = self.selection.lead.clone();
        let list = List::<String>::new("Workspace file tree")
            .tree(true)
            .selection(Bind::bound(&mut self.selection))
            .show_items(ui, rows.as_ref(), &mut |key, _| {
                let (entry, depth, open) = &rows.0[rows.1[key]];
                let label = entry.path.rsplit('/').next().unwrap_or(&entry.path);
                let row = ListRow::new(path_label(label)).depth(*depth);
                if entry.kind == "directory" {
                    row.group(*open)
                } else {
                    row
                }
            });
        let mut pick = (self.selection.lead != last)
            .then(|| self.selection.lead.clone())
            .flatten();
        for event in &list.events {
            match event {
                CollectionEvent::Open(change) => {
                    self.cached_rows = None;
                    let entry = &rows.0[rows.1[&change.key]].0;
                    if change.open {
                        self.expanded.insert(entry.path.clone());
                        if !self.directories.contains_key(&entry.path)
                            && !self.pending("list", &entry.path)
                        {
                            return Some(self.request("list", &entry.path));
                        }
                    } else {
                        self.expanded.remove(&entry.path);
                    }
                }
                CollectionEvent::Activate(index) | CollectionEvent::Picked { key: index, .. } => {
                    pick = Some(index.clone())
                }
                _ => {}
            }
        }
        if let Some(index) = pick
            && let Some((entry, _, _)) = rows.1.get(&index).and_then(|i| rows.0.get(*i))
            && entry.kind == "file"
            && !self.pending("save", &entry.path)
            && self.path.as_ref() != Some(&entry.path)
        {
            return Some(self.open_file(&entry.path));
        }
        None
    }

    fn explorer(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Value> {
        let (changed, reload) = ui
            .horizontal(|ui| {
                let field = ui.add(
                    egui::TextEdit::singleline(&mut self.query)
                        .hint_text("Search files")
                        .char_limit(256)
                        .desired_width((ui.available_width() - 95.0).max(35.0)),
                );
                (field.changed(), ui.small_button("Refresh tree").clicked())
            })
            .inner;
        if changed || (reload && !self.query.trim().is_empty()) {
            self.requests.retain(|_, r| r.op != "search");
            self.matches.clear();
            self.more_matches = false;
            self.error = None;
            self.search_due =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(160));
        }
        let query = self.query.trim();
        if !query.is_empty()
            && let Some(due) = self.search_due
        {
            if due <= std::time::Instant::now() {
                self.search_due = None;
                let query = query
                    .chars()
                    .scan(0, |n, ch| {
                        *n += ch.len_utf16();
                        (*n <= 256).then_some(ch)
                    })
                    .collect::<String>();
                return Some(self.request("search", &query));
            }
            ui.ctx()
                .request_repaint_after(due.saturating_duration_since(std::time::Instant::now()));
        }
        if reload {
            self.cached_rows = None;
            self.directories.clear();
            self.truncated.clear();
            self.expanded.clear();
            self.selection = Default::default();
            self.requests.retain(|_, r| r.op != "list");
        }
        if !self.directories.contains_key("")
            && !self.pending("list", "")
            && (self.error.is_none() || reload)
        {
            return Some(self.request("list", ""));
        }
        if self.requests.values().any(|r| r.op == "list") {
            ui.weak("Loading folder…");
        }
        if !self.truncated.is_empty() {
            ui.weak("Some directory entries were omitted by the server.");
        }
        let available = ui.available_height();
        let height = if compact {
            (available * 0.32).clamp(75.0, 240.0)
        } else {
            available.max(75.) - 32.
        };
        ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
            if self.query.trim().is_empty() {
                return self.tree(ui);
            }
            if self.search_due.is_some() || self.requests.values().any(|r| r.op == "search") {
                ui.spinner();
            } else if self.matches.is_empty() && self.error.is_none() {
                ui.weak("No matching files");
            }
            let clicked = egui::ScrollArea::vertical()
                .id_salt("file-results")
                .max_height(height)
                .show(ui, |ui| {
                    let mut clicked = None;
                    for entry in &self.matches {
                        if ui
                            .selectable_label(
                                self.path.as_deref() == Some(&entry.path),
                                path_label(&entry.path),
                            )
                            .clicked()
                        {
                            clicked = Some(entry.path.clone());
                        }
                    }
                    if self.more_matches {
                        ui.weak("Refine your search to see more files.");
                    }
                    clicked
                })
                .inner;
            clicked.map(|path| self.open_file(&path))
        })
        .inner
    }

    pub fn show(&mut self, ui: &mut egui::Ui) -> Option<Value> {
        ui.add_space(6.0);
        let name = self
            .access
            .cwd
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("");
        ui.horizontal(|ui| {
            ui.strong("Files");
            ui.label(egui::RichText::new(path_label(name)).weak())
                .on_hover_text(path_label(&self.access.cwd));
        });
        ui.add_space(4.0);
        if self.thread.is_empty() {
            ui.spinner();
            return None;
        }
        if !self.access.read {
            ui.weak("This session cannot read workspace files.");
            return None;
        }
        let side_by_side = self.path.is_some() && ui.available_width() >= 400.0;
        let command = if side_by_side {
            egui::Panel::right("file-explorer-tree")
                .default_size((ui.available_width() * 0.42).min(250.0))
                .size_range(145.0..=320.0)
                .show(ui, |ui| self.explorer(ui, false))
                .inner
        } else {
            self.explorer(ui, self.path.is_some())
        };
        if command.is_some() {
            return command;
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        let mut drafts: Vec<_> = self
            .drafts
            .keys()
            .filter(|(t, c, _)| t == &self.thread && c == &self.access.cwd)
            .map(|(_, _, p)| p.clone())
            .collect();
        drafts.sort();
        for path in drafts {
            if ui
                .add_enabled(
                    !self.pending("save", &path),
                    egui::Button::new(format!("Unsaved edits · {}", path_label(&path))).small(),
                )
                .clicked()
            {
                return Some(self.open_file(&path));
            }
        }
        let path = self.path.clone()?;
        ui.separator();
        let saving = self.pending("save", &path);
        if self.pending("read", &path) {
            ui.weak("Reading file…");
            return None;
        }
        let reload = ui
            .horizontal_wrapped(|ui| {
                ui.strong(path_label(&path));
                ui.add_enabled(!saving, egui::Button::new("Reload").small())
                    .on_hover_text("Reload from server")
                    .clicked()
            })
            .inner;
        if reload {
            return Some(self.open_file(&path));
        }
        let key = self.key(&path);
        if self.doc.is_none()
            && let Some(draft) = self.drafts.get(&key)
        {
            ui.label("Unsaved edits retained. Reload the server copy before saving.");
            ui.add(
                egui::TextEdit::multiline(&mut draft.text.as_str())
                    .code_editor()
                    .desired_width(f32::INFINITY),
            );
            if ui.small_button("Discard retained edits").clicked() {
                self.discard = true;
            }
            if self.discard && ui.button("Confirm discard").clicked() {
                self.drafts.remove(&key);
                self.discard = false;
            }
        }
        let doc = self.doc.as_mut()?;
        let conflict = doc.draft.revision != doc.server.revision;
        let writable = self.access.write && doc.server.editable && !conflict;
        if doc.server.truncated {
            ui.weak(format!(
                "Read-only preview of a {} byte file.",
                doc.server.byte_length
            ));
        } else if !self.access.write || !doc.server.editable {
            ui.weak("Read-only.");
        }
        if conflict {
            ui.label("The server copy changed. Your unsaved edits are retained.");
            ui.collapsing("Compare server copy", |ui| {
                ui.monospace(&doc.server.contents);
            });
            if self.access.write
                && doc.server.editable
                && ui.button("Keep my edits over this version").clicked()
            {
                doc.draft.base = doc.server.contents.clone();
                doc.draft.revision = doc.server.revision.clone();
            }
        }
        let mut save = false;
        ui.horizontal(|ui| {
            if doc.draft.dirty() {
                ui.strong("Unsaved edits");
                if ui
                    .add_enabled(!saving, egui::Button::new("Discard edits"))
                    .clicked()
                {
                    self.discard = true;
                }
            }
            save = ui
                .add_enabled(
                    writable && doc.draft.dirty() && !saving,
                    egui::Button::new(if saving { "Saving…" } else { "Save" }).small(),
                )
                .clicked();
        });
        if self.discard {
            ui.label("Discard your unsaved edits to this file?");
            ui.horizontal(|ui| {
                if ui.button("Keep editing").clicked() {
                    self.discard = false;
                }
                if ui.button("Discard my edits").clicked() {
                    doc.draft = Draft::from_server(&doc.server);
                    doc.preview = None;
                    self.discard = false;
                }
            });
        }
        // This preference follows Files across documents and connections in this window.
        let preference = egui::Id::unique("t3.files.render-markdown");
        let mut rendered = ui
            .ctx()
            .data(|data| data.get_temp::<bool>(preference))
            .unwrap_or(false);
        let can_preview = doc.can_preview();
        if can_preview
            && ui
                .button(if rendered {
                    "Show source"
                } else {
                    "Preview markdown"
                })
                .clicked()
        {
            rendered = !rendered;
            ui.ctx()
                .data_mut(|data| data.insert_temp(preference, rendered));
        }
        if can_preview && rendered {
            let preview = doc
                .preview
                .get_or_insert_with(|| MarkdownView::new(&doc.draft.text));
            let edit = egui::ScrollArea::vertical()
                .id_salt(("markdown-preview", &self.access.cwd, &path))
                .show(ui, |ui| preview.show(ui, writable))
                .inner;
            if writable && let Some((offset, checked)) = edit {
                doc.change_task(offset, checked);
            }
        } else if writable {
            doc.preview = None;
            TextField::new("File contents", Bind::bound(&mut doc.draft.text))
                .mono()
                .id(ui.make_persistent_id(("file-contents", &self.access.cwd, &path)))
                .keeps_on_escape()
                .lines(5)
                .sizing(Sizing::Fill)
                .show(ui);
        } else {
            let mut text = doc.draft.text.as_str();
            egui::ScrollArea::both().show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut text)
                        .code_editor()
                        .desired_width(f32::INFINITY),
                );
            });
        }
        save.then(|| self.request("save", &path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn access(cwd: &str) -> Value {
        json!({"cwd":cwd,"read":true,"write":true})
    }
    fn file(cmd: &Value, text: &str, rev: &str) -> Value {
        json!({"op":"read","path":cmd["value"]["path"],"requestId":cmd["requestId"],"contents":text,"revision":rev,"byteLength":text.len(),"editable":true,"truncated":false})
    }
    #[test]
    fn native_tree_click_reads_a_file_and_editor_click_saves_an_edit() {
        fn center(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.job.text == label => {
                    Some(shape.visual_bounding_rect().center())
                }
                egui::Shape::Vec(children) => children.iter().find_map(|s| center(s, label)),
                _ => None,
            }
        }
        let ctx = egui::Context::default();
        let spec = crate::AppSpec::new(
            "t3.files.test",
            "Files",
            crate::Defaults::new([640., 800.], [400., 300.]),
        );
        craft_ui_shell::install(
            &ctx,
            craft_ui_shell::InstallSpec::new(spec.shell_info, spec.window_system),
        )
        .unwrap();
        let mut panel = Panel::default();
        panel.access("t", &access("cwd"));
        let frame = |p: &mut Panel, events: Vec<egui::Event>| {
            craft_ui_shell::shell::embed::before_input(&ctx, |_| {
                crate::FrameInput::new(Default::default())
            });
            let mut action = None;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640., 800.),
                    )),
                    ..Default::default()
                },
                |ui| action = p.show(ui),
            );
            out.textures_delta.clear();
            (out.shapes, action)
        };
        let click = |p: &mut Panel, pos| {
            let press = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            let (_, down) = frame(p, vec![egui::Event::PointerMoved(pos), press(true)]);
            let (_, up) = frame(p, vec![press(false)]);
            up.or(down)
        };
        let (_, root) = frame(&mut panel, vec![]);
        let root = root.unwrap();
        assert_eq!(root["value"]["op"], "list");
        panel.result(&json!({"path":"","op":"list","requestId":root["requestId"],"entries":[{"kind":"file","path":"example.md"}]}));
        let (tree, _) = frame(&mut panel, vec![]);
        let row = tree
            .iter()
            .find_map(|s| center(&s.shape, "example.md"))
            .unwrap();
        let read = click(&mut panel, row).expect("tree selection must read the clicked row");
        assert_eq!(read["value"]["op"], "read");
        panel.result(&file(&read, "hello", "one"));
        let (view, _) = frame(&mut panel, vec![]);
        let field = view.iter().find_map(|s| center(&s.shape, "hello")).unwrap();
        click(&mut panel, field);
        frame(&mut panel, vec![egui::Event::Text("!".into())]);
        assert!(panel.has_edits());
        frame(
            &mut panel,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(panel.has_edits(), "Escape keeps the editable buffer");
        let (view, _) = frame(&mut panel, vec![]);
        let button = view.iter().find_map(|s| center(&s.shape, "Save")).unwrap();
        let save = click(&mut panel, button).expect("Save must send the edited text");
        assert_eq!(save["value"]["op"], "save");
        assert!(save["value"]["contents"].as_str().unwrap().contains('!'));
        panel.result(&json!({"op":"save","path":"example.md","requestId":save["requestId"],"revision":"two"}));
        let read = panel.open_file("example.md");
        let source = "## Heading\n\n- [ ] Task";
        panel.result(&file(&read, source, "three"));
        let (view, _) = frame(&mut panel, vec![]);
        let toggle = view
            .iter()
            .find_map(|s| center(&s.shape, "Preview markdown"))
            .unwrap();
        assert!(click(&mut panel, toggle).is_none());
        let (view, _) = frame(&mut panel, vec![]);
        assert!(view.iter().any(|s| center(&s.shape, "Heading").is_some()));
        let task = view
            .iter()
            .find_map(|s| {
                if let egui::Shape::Text(text) = &s.shape
                    && text.galley.job.text == "Task"
                {
                    Some(s.shape.visual_bounding_rect().left_center() - egui::vec2(14., 0.))
                } else {
                    None
                }
            })
            .expect("rendered task body");
        assert!(click(&mut panel, task).is_none());
        assert_eq!(
            panel.doc.as_ref().unwrap().draft.text,
            "## Heading\n\n- [x] Task"
        );
        assert!(panel.has_edits());
        let (view, _) = frame(&mut panel, vec![]);
        let toggle = view
            .iter()
            .find_map(|s| center(&s.shape, "Show source"))
            .unwrap();
        assert!(click(&mut panel, toggle).is_none());
        frame(&mut panel, vec![]);
        assert!(panel.doc.as_ref().unwrap().preview.is_none());
    }

    #[test]
    fn markdown_preview_matches_supported_paths_and_keeps_source_edits() {
        for path in [
            ".md",
            "README.md",
            "docs/guide.MDX",
            "doc.MARKDOWN",
            "doc.mdown",
            "doc.mkd",
        ] {
            assert!(markdown_path(path));
        }
        for path in ["README", "foo.md.txt", "docs.md/info", "image.svg"] {
            assert!(!markdown_path(path));
        }
        let mut p = Panel::default();
        p.access("t", &access("cwd"));
        let read = p.open_file("notes.md");
        p.result(&file(&read, "# Saved", "1"));
        let doc = p.doc.as_mut().unwrap();
        doc.draft.text = "# Unsaved\n\n- [ ] Task\n".into();
        assert!(doc.can_preview());
        let viewed = doc.draft.text.clone();
        doc.change_task(viewed.find("[ ]").unwrap(), true);
        assert_eq!(doc.draft.text, "# Unsaved\n\n- [x] Task\n");
        assert_eq!(doc.draft.base, "# Saved");
        doc.server.editable = false;
        doc.change_task(viewed.find("[ ]").unwrap(), false);
        assert!(doc.draft.text.contains("[x]"));
        doc.server.truncated = true;
        assert!(!doc.can_preview());
    }

    #[test]
    fn file_names_show_control_characters_and_the_request_keeps_the_server_path() {
        let name = "report\u{202e}txt\nname\t.md";
        let label = path_label(name);
        assert!(!label.contains(['\u{202e}', '\n', '\t']));
        assert!(label.contains("report") && label.contains("\\n") && label.contains("\\t"));
        let mut panel = Panel::default();
        panel.access("t", &access("cwd"));
        assert_eq!(panel.open_file(name)["value"]["path"], name);
    }

    #[test]
    fn stale_file_events_and_other_worktrees_never_take_a_draft() {
        let mut p = Panel::default();
        p.access("one", &access("tree"));
        let first = p.open_file("a");
        let second = p.open_file("b");
        p.result(&file(&first, "wrong", "0"));
        assert!(p.doc.is_none());
        p.result(&file(&second, "base", "1"));
        p.doc.as_mut().unwrap().draft.text = "mine".into();
        p.interrupt();
        assert!(p.has_edits());
        p.access("one", &access("other"));
        let other = p.open_file("b");
        p.result(&file(&other, "other", "2"));
        assert_eq!(p.doc.as_ref().unwrap().draft.text, "other");
        p.access("one", &access("tree"));
        let back = p.open_file("b");
        p.result(&file(&back, "theirs", "3"));
        let doc = p.doc.as_ref().unwrap();
        assert_eq!(doc.draft.text, "mine");
        assert_ne!(doc.draft.revision, doc.server.revision);
    }
    #[test]
    fn save_acknowledges_only_submitted_edit_even_if_user_keeps_typing() {
        let mut p = Panel::default();
        p.access("one", &access("root"));
        let read = p.open_file("f");
        p.result(&file(&read, "base", "1"));
        p.doc.as_mut().unwrap().draft.text = "saved".into();
        let save = p.request("save", "f");
        p.doc.as_mut().unwrap().draft.text = "more".into();
        p.result(&json!({"op":"save","path":"f","requestId":save["requestId"],"revision":"2"}));
        let doc = p.doc.unwrap();
        assert_eq!(doc.draft.base, "saved");
        assert_eq!(doc.draft.text, "more");
        assert!(doc.draft.dirty());
    }
}
