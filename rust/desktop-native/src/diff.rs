use eframe::egui::{self, Color32, RichText};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryPatch {
    name: String,
    relative_path: String,
    diff: String,
}

struct FilePatch {
    title: String,
    text: String,
    starts: Vec<usize>,
}

impl FilePatch {
    fn new(title: String) -> Self {
        Self {
            title,
            text: String::new(),
            starts: Vec::new(),
        }
    }

    fn push(&mut self, line: &str) {
        self.starts.push(self.text.len());
        self.text.push_str(line);
    }

    fn line(&self, index: usize) -> &str {
        let end = self
            .starts
            .get(index + 1)
            .copied()
            .unwrap_or(self.text.len());
        self.text[self.starts[index]..end].trim_end_matches(['\r', '\n'])
    }
}

#[derive(Default)]
struct Patch {
    files: Vec<FilePatch>,
    truncated: bool,
}

impl Patch {
    fn append(&mut self, repo: &str, patch: &str) {
        let patch = if let Some(body) = patch.strip_suffix("\n\n[truncated]") {
            self.truncated = true;
            body
        } else {
            patch
        };
        let prefix = if repo.is_empty() {
            String::new()
        } else {
            format!("{repo} / ")
        };
        let mut file: Option<FilePatch> = None;
        let mut header = true;
        for line in patch.split_inclusive('\n') {
            let trimmed = line.trim_end_matches(['\n', '\r']);
            if let Some(paths) = trimmed.strip_prefix("diff --git ") {
                if let Some(prior) = file.take() {
                    self.files.push(prior);
                }
                let path = paths.rsplit_once(" b/").map_or(paths, |(_, new)| new);
                file = Some(FilePatch::new(format!("{prefix}{path}")));
                header = true;
            }
            let file = file.get_or_insert_with(|| FilePatch::new(format!("{prefix}Patch")));
            if trimmed.starts_with("@@") {
                header = false;
            }
            if header
                && let Some(path) = trimmed
                    .strip_prefix("+++ ")
                    .or_else(|| trimmed.strip_prefix("--- "))
                    .or_else(|| trimmed.strip_prefix("rename to "))
            {
                let path = path.trim_end_matches('\t');
                if path != "/dev/null" {
                    let path = path
                        .strip_prefix("b/")
                        .or_else(|| path.strip_prefix("a/"))
                        .unwrap_or(path);
                    file.title = format!("{prefix}{path}");
                }
            }
            file.push(line);
        }
        if let Some(file) = file {
            self.files.push(file);
        }
    }
}

#[derive(Default)]
enum Content {
    #[default]
    New,
    Loading(String),
    Loaded(Patch),
    Error(String),
}

#[derive(Default, PartialEq, Clone, Copy)]
enum Scope {
    #[default]
    Latest,
    Turn(u64),
    Thread,
}

#[derive(Default)]
pub struct Panel {
    pub open: bool,
    turns: Option<Vec<u64>>,
    scope: Scope,
    show_whitespace: bool,
    sequence: u64,
    content: Content,
    file: usize,
}

impl Panel {
    pub fn clear(&mut self) {
        let sequence = self.sequence;
        *self = Self {
            sequence,
            ..Default::default()
        };
    }

    pub fn turns(&mut self, value: &Value) {
        let Ok(turns) = Vec::<u64>::deserialize(value) else {
            return;
        };
        if matches!(self.scope, Scope::Turn(n) if !turns.contains(&n)) {
            self.scope = Scope::Latest;
        }
        self.turns = Some(turns);
        self.content = Content::New;
    }

    pub fn result(&mut self, value: &Value) {
        let Content::Loading(request) = &self.content else {
            return;
        };
        if value["requestId"].as_str() != Some(request.as_str()) {
            return;
        }
        if let Some(message) = value["error"].as_str() {
            self.content = Content::Error(message.to_owned());
            return;
        }
        let (Some(text), Ok(repositories)) = (
            value["diff"].as_str(),
            Vec::<RepositoryPatch>::deserialize(&value["repositories"]),
        ) else {
            self.content = Content::Error("The server returned an unreadable diff.".into());
            return;
        };
        let mut patch = Patch::default();
        patch.append("", text);
        for repo in repositories {
            patch.append(
                if repo.relative_path.is_empty() {
                    &repo.name
                } else {
                    &repo.relative_path
                },
                &repo.diff,
            );
        }
        self.file = self.file.min(patch.files.len().saturating_sub(1));
        self.content = Content::Loaded(patch);
    }

    fn read(&mut self, thread: &str) -> Option<Value> {
        let latest = *self.turns.as_ref()?.first()?;
        self.sequence += 1;
        let request = format!("diff-{}", self.sequence);
        self.content = Content::Loading(request.clone());
        let (scope, turn) = match self.scope {
            Scope::Latest => ("turn", latest),
            Scope::Turn(n) => ("turn", n),
            Scope::Thread => ("thread", latest),
        };
        Some(
            json!({"type":"readDiff","threadId":thread,"requestId":request,"value":{"scope":scope,"turnCount":turn,"ignoreWhitespace":!self.show_whitespace}}),
        )
    }

    pub fn show(&mut self, ui: &mut egui::Ui, thread: &str) -> Option<Value> {
        ui.horizontal(|ui| {
            ui.heading("Changes");
            if ui.button("Close").clicked() {
                self.open = false;
            }
        });
        let Some(turns) = &self.turns else {
            ui.weak("Loading checkpoints…");
            return None;
        };
        let Some(latest) = turns.first() else {
            ui.weak("No checkpointed turns yet.");
            return None;
        };
        let previous = self.scope;
        let label = match self.scope {
            Scope::Latest => format!("Latest turn ({latest})"),
            Scope::Turn(n) => format!("Turn {n}"),
            Scope::Thread => "Full thread".to_owned(),
        };
        egui::ComboBox::from_id_salt("checkpoint-scope")
            .selected_text(label)
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut self.scope,
                    Scope::Latest,
                    format!("Latest turn ({latest})"),
                );
                ui.selectable_value(&mut self.scope, Scope::Thread, "Full thread");
                for n in turns {
                    ui.selectable_value(&mut self.scope, Scope::Turn(*n), format!("Turn {n}"));
                }
            });
        let mut reload = previous != self.scope;
        ui.horizontal_wrapped(|ui| {
            reload |= ui
                .checkbox(&mut self.show_whitespace, "Show whitespace changes")
                .changed();
            reload |= ui.button("Refresh").clicked();
        });
        if reload || matches!(self.content, Content::New) {
            if previous != self.scope {
                self.file = 0;
            }
            return self.read(thread);
        }
        match &self.content {
            Content::New => {}
            Content::Loading(_) => {
                ui.weak("Loading diff…");
            }
            Content::Error(message) => {
                ui.colored_label(ui.visuals().error_fg_color, message);
            }
            Content::Loaded(patch) => {
                if patch.truncated {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        "The server truncated this diff.",
                    );
                }
                if patch.files.is_empty() {
                    ui.weak("No file changes in this range.");
                    return None;
                }
                let files = &patch.files;
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(self.file > 0, egui::Button::new("‹"))
                        .on_hover_text("Previous file")
                        .clicked()
                    {
                        self.file -= 1;
                    }
                    if ui
                        .add_enabled(self.file + 1 < files.len(), egui::Button::new("›"))
                        .on_hover_text("Next file")
                        .clicked()
                    {
                        self.file += 1;
                    }
                    ui.label(format!("{} / {}", self.file + 1, files.len()));
                });
                egui::ComboBox::from_id_salt("changed-file")
                    .width(ui.available_width())
                    .selected_text(&files[self.file].title)
                    .truncate()
                    .show_ui(ui, |ui| {
                        for (i, file) in files.iter().enumerate() {
                            ui.selectable_value(&mut self.file, i, &file.title);
                        }
                    });
                ui.separator();
                let file = &files[self.file];
                let height = ui.text_style_height(&egui::TextStyle::Monospace);
                egui::ScrollArea::both()
                    .id_salt(("patch-lines", self.sequence, self.file))
                    .show_rows(ui, height, file.starts.len(), |ui, range| {
                        for index in range {
                            let line = file.line(index);
                            let dark = ui.visuals().dark_mode;
                            let color = match line.as_bytes().first() {
                                Some(b'+') => {
                                    if dark {
                                        Color32::from_rgb(133, 218, 160)
                                    } else {
                                        Color32::from_rgb(21, 101, 48)
                                    }
                                }
                                Some(b'-') => {
                                    if dark {
                                        Color32::from_rgb(246, 155, 151)
                                    } else {
                                        Color32::from_rgb(154, 43, 37)
                                    }
                                }
                                Some(b'@') => ui.visuals().hyperlink_color,
                                _ => ui.visuals().text_color(),
                            };
                            ui.add(
                                egui::Label::new(RichText::new(line).monospace().color(color))
                                    .extend()
                                    .selectable(true),
                            );
                        }
                    });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_files_and_repo_paths_preserving_hunks_and_truncation() {
        let mut patch = Patch::default();
        patch.append("", "diff --git a/my file b/my file\n--- a/my file\n+++ b/my file\t\n@@ -1 +1 @@\n--- deleted source\n+++ new source\ndiff --git a/old b/old\n--- a/old\n+++ /dev/null\n@@ -1 +0 @@\n-x\n");
        patch.append(
            "nested",
            "diff --git a/blob b/blob\nBinary files a/blob and b/blob differ\n\n[truncated]",
        );
        assert_eq!(
            patch
                .files
                .iter()
                .map(|f| f.title.as_str())
                .collect::<Vec<_>>(),
            ["my file", "old", "nested / blob"]
        );
        assert_eq!(patch.files[0].line(5), "+++ new source");
        assert!(patch.truncated);
    }

    #[test]
    fn only_latest_selected_request_settles_and_clear_invalidates_old_scope() {
        let mut panel = Panel::default();
        assert!(panel.read("thread").is_none());
        panel.turns(&json!([7, 3]));
        let first = panel.read("thread").unwrap();
        assert_eq!(
            first["value"],
            json!({"scope":"turn","turnCount":7,"ignoreWhitespace":true})
        );
        panel.scope = Scope::Thread;
        let second = panel.read("thread").unwrap();
        assert_eq!(second["value"]["scope"], "thread");
        panel.result(&json!({"requestId":first["requestId"],"error":"stale"}));
        assert!(matches!(panel.content, Content::Loading(_)));
        panel.result(&json!({"requestId":second["requestId"],"diff":"","repositories":[]}));
        assert!(matches!(panel.content, Content::Loaded(_)));
        panel.clear();
        panel.turns(&json!([7]));
        let third = panel.read("other").unwrap();
        assert_ne!(first["requestId"], third["requestId"]);
        panel.result(&json!({"requestId":second["requestId"],"error":"stale"}));
        assert!(matches!(panel.content, Content::Loading(_)));
    }
}
