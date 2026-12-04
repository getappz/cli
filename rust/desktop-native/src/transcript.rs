use crate::image_preview::{Attachment, TranscriptImages};
use eframe::egui::{self, RichText};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct WireMessage<'a> {
    #[serde(default)]
    id: &'a str,
    role: &'a str,
    #[serde(default, rename = "planStatus")]
    plan_status: &'a str,
    #[serde(default, rename = "planTitle")]
    plan_title: &'a str,
    #[serde(default, rename = "planFilename")]
    plan_filename: &'a str,
    #[serde(default, rename = "planBody")]
    plan_body: Option<&'a str>,
    #[serde(default, rename = "planPreview")]
    plan_preview: Option<&'a str>,
    text: &'a str,
    #[serde(default)]
    streaming: bool,
    #[serde(default)]
    attachments: Vec<Attachment>,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Marks {
    strong: usize,
    italic: usize,
    code: bool,
}

#[derive(PartialEq)]
struct Span {
    text: String,
    marks: Marks,
}

#[derive(Default, PartialEq)]
struct Prose {
    heading: u8,
    spans: Vec<Span>,
    task: Option<(usize, bool)>,
}

impl Prose {
    fn append(&mut self, text: &str, marks: Marks) {
        if let Some(last) = self.spans.last_mut()
            && last.marks == marks
        {
            last.text.push_str(text);
        } else {
            self.spans.push(Span {
                text: text.into(),
                marks,
            });
        }
    }

    fn finish(&mut self, blocks: &mut Vec<Block>) {
        if !self.spans.is_empty() || self.task.is_some() {
            blocks.push(Block::Prose(std::mem::take(self)));
        } else {
            self.heading = 0;
        }
    }

    fn show(&self, ui: &mut egui::Ui) -> egui::Response {
        let mut job = egui::text::LayoutJob::default();
        for span in &self.spans {
            let mut text = RichText::new(&span.text);
            if self.heading > 0 {
                let size = ui.text_style_height(&egui::TextStyle::Body);
                text = text
                    .size(
                        size * match self.heading {
                            1 => 1.5,
                            2 => 1.3,
                            _ => 1.12,
                        },
                    )
                    .strong();
            }
            if span.marks.strong > 0 {
                text = text.strong();
            }
            if span.marks.italic > 0 {
                text = text.italics();
            }
            if span.marks.code {
                text = text.code();
            }
            text.append_to(
                &mut job,
                ui.style(),
                egui::FontSelection::Default,
                egui::Align::Center,
            );
        }
        ui.add(egui::Label::new(job).wrap().selectable(true))
    }
}

#[derive(PartialEq)]
enum Block {
    Prose(Prose),
    Table(Vec<Vec<Prose>>),
    Code { language: String, text: String },
    Rule,
}

fn parse(source: &str) -> Vec<Block> {
    parse_blocks(source, false)
}

fn parse_blocks(source: &str, file_tasks: bool) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut prose = Prose::default();
    let mut marks = Marks::default();
    let mut lists = Vec::<Option<u64>>::new();
    let mut table = Vec::<Vec<Prose>>::new();
    let mut events = Parser::new_ext(source, Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES)
        .into_offset_iter();
    while let Some((event, range)) = events.next() {
        match event {
            Event::Start(Tag::Table(_)) => prose.finish(&mut blocks),
            Event::Start(Tag::TableHead) => {
                marks.strong += 1;
                table.push(Vec::new());
            }
            Event::End(TagEnd::TableHead) => marks.strong = marks.strong.saturating_sub(1),
            Event::Start(Tag::TableRow) => table.push(Vec::new()),
            Event::End(TagEnd::TableCell) => {
                if let Some(row) = table.last_mut() {
                    row.push(std::mem::take(&mut prose));
                }
            }
            Event::End(TagEnd::Table) => blocks.push(Block::Table(std::mem::take(&mut table))),
            Event::Start(Tag::Heading { level, .. }) => {
                prose.finish(&mut blocks);
                prose.heading = level as u8;
            }
            Event::End(
                TagEnd::Heading(_) | TagEnd::Paragraph | TagEnd::Item | TagEnd::HtmlBlock,
            ) => prose.finish(&mut blocks),
            Event::Start(Tag::CodeBlock(kind)) => {
                prose.finish(&mut blocks);
                let language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                let mut text = String::new();
                for (event, _) in events.by_ref() {
                    match event {
                        Event::End(TagEnd::CodeBlock) => break,
                        Event::Text(s) => text.push_str(&s),
                        _ => {}
                    }
                }
                blocks.push(Block::Code { language, text });
            }
            Event::Start(Tag::List(start)) => {
                prose.finish(&mut blocks);
                lists.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
            }
            Event::Start(Tag::Item) => {
                prose.finish(&mut blocks);
                let mut prefix = "    ".repeat(lists.len().saturating_sub(1));
                if let Some(Some(n)) = lists.last_mut() {
                    prefix.push_str(&format!("{n}. "));
                    *n = n.saturating_add(1);
                } else {
                    prefix.push_str("• ");
                }
                prose.append(&prefix, marks);
            }
            Event::Start(Tag::Strong) => marks.strong += 1,
            Event::End(TagEnd::Strong) => marks.strong -= 1,
            Event::Start(Tag::Emphasis) => marks.italic += 1,
            Event::End(TagEnd::Emphasis) => marks.italic -= 1,
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                prose.append(&text, marks)
            }
            Event::Code(text) => prose.append(
                &text,
                Marks {
                    code: true,
                    ..marks
                },
            ),
            Event::SoftBreak => prose.append(" ", marks),
            Event::HardBreak => prose.append("\n", marks),
            Event::TaskListMarker(checked) if file_tasks => {
                // This event starts the item. Its checkbox replaces the synthetic list prefix.
                prose.spans.clear();
                prose.task = Some((range.start, checked));
            }
            Event::TaskListMarker(checked) => {
                prose.append(if checked { "[x] " } else { "[ ] " }, marks)
            }
            Event::Rule => {
                prose.finish(&mut blocks);
                blocks.push(Block::Rule);
            }
            _ => {}
        }
    }
    prose.finish(&mut blocks);
    blocks
}

fn code_block(ui: &mut egui::Ui, language: &str, text: &str) -> egui::Response {
    egui::Frame::group(ui.style())
        .show(ui, |ui| {
            let copy = ui
                .horizontal(|ui| {
                    if !language.is_empty() {
                        ui.weak(language);
                    }
                    ui.small_button("Copy code")
                })
                .inner;
            if copy.clicked() {
                ui.ctx().copy_text(text.to_owned());
            }
            ui.add(
                egui::Label::new(
                    RichText::new(text.strip_suffix('\n').unwrap_or(text)).monospace(),
                )
                .wrap()
                .selectable(true),
            );
            copy
        })
        .inner
}

struct Row {
    block: Block,
    height: Option<(f32, f32, f32)>,
}

impl Row {
    fn new(block: Block) -> Self {
        Self {
            block,
            height: None,
        }
    }

    fn show(&mut self, ui: &mut egui::Ui, editable: bool) -> Option<(usize, bool)> {
        let width = ui.available_width();
        let font = ui.text_style_height(&egui::TextStyle::Body);
        if let Some((old_width, old_font, height)) = self.height
            && width == old_width
            && font == old_font
            && !ui.is_rect_visible(egui::Rect::from_min_size(
                ui.next_widget_position(),
                egui::vec2(width, height),
            ))
        {
            ui.allocate_space(egui::vec2(0., height));
            return None;
        }
        let mut edit = None;
        let row = ui.vertical(|ui| match &self.block {
            Block::Prose(p) => {
                if let Some((offset, mut checked)) = p.task {
                    ui.horizontal_top(|ui| {
                        let response =
                            ui.add_enabled(editable, egui::Checkbox::without_text(&mut checked));
                        if response.changed() {
                            edit = Some((offset, checked));
                        }
                        let label = p.show(ui);
                        response.labelled_by(label.id);
                    });
                } else {
                    p.show(ui);
                }
            }
            Block::Table(rows) => {
                let cols = rows.first().map_or(1, |row| row.len().max(1));
                let cell = ((width - 12.0 * cols.saturating_sub(1) as f32) / cols as f32).max(60.0);
                egui::ScrollArea::horizontal()
                    .id_salt("table-scroll")
                    .show(ui, |ui| {
                        egui::Grid::new(ui.scope_id().with("markdown-table"))
                            .num_columns(cols)
                            .min_col_width(cell)
                            .max_col_width(cell)
                            .spacing(egui::vec2(12.0, 7.0))
                            .show(ui, |ui| {
                                for row in rows {
                                    for text in row {
                                        text.show(ui);
                                    }
                                    ui.end_row();
                                }
                            });
                    });
            }
            Block::Code { language, text } => {
                code_block(ui, language, text);
            }
            Block::Rule => {
                ui.separator();
            }
        });
        self.height = Some((width, font, row.response.rect.height()));
        edit
    }
}

/// File previews reuse transcript block layout and code-copy behavior.
pub(crate) struct MarkdownView {
    rows: Vec<Row>,
}

impl MarkdownView {
    pub(crate) fn new(source: &str) -> Self {
        Self {
            rows: parse_blocks(source, true)
                .into_iter()
                .map(Row::new)
                .collect(),
        }
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, editable: bool) -> Option<(usize, bool)> {
        let mut edit = None;
        for (index, row) in self.rows.iter_mut().enumerate() {
            if let Some(change) = ui.push_id(index, |ui| row.show(ui, editable)).inner {
                edit = Some(change);
            }
        }
        edit
    }
}

struct PlanCard {
    title: String,
    filename: String,
    last_path: String,
    preview: Option<Vec<Row>>,
    expanded: bool,
}

struct Message {
    id: String,
    role: String,
    plan_status: String,
    plan: Option<PlanCard>,
    text: String,
    streaming: bool,
    rows: Vec<Row>,
    attachments: Vec<Attachment>,
}

impl Message {
    fn new(wire: &WireMessage<'_>) -> Self {
        let blocks = if matches!(wire.role, "assistant" | "plan") {
            parse(wire.plan_body.unwrap_or(wire.text))
        } else {
            let mut p = Prose::default();
            p.append(wire.text, Marks::default());
            vec![Block::Prose(p)]
        };
        Self {
            id: wire.id.into(),
            role: wire.role.into(),
            plan_status: wire.plan_status.into(),
            plan: (wire.role == "plan").then(|| PlanCard {
                title: wire.plan_title.into(),
                filename: wire.plan_filename.into(),
                last_path: String::new(),
                preview: wire
                    .plan_preview
                    .map(|md| parse(md).into_iter().map(Row::new).collect()),
                expanded: false,
            }),
            text: wire.text.into(),
            streaming: wire.streaming,
            attachments: wire.attachments.clone(),
            rows: blocks.into_iter().map(Row::new).collect(),
        }
    }

    fn show(
        &mut self,
        ui: &mut egui::Ui,
        downloads: &mut Option<craft_dialogs::Dialogs<String>>,
        can_write: bool,
    ) -> Option<PlanSave> {
        let mut save = None;
        let role = match self.role.as_str() {
            "assistant" => "Assistant",
            "user" => "You",
            "system" => "System",
            "plan" => self
                .plan
                .as_ref()
                .map_or("Proposed plan", |plan| plan.title.as_str()),
            other => other,
        };
        if !matches!(self.role.as_str(), "assistant" | "user") || self.streaming {
            ui.horizontal(|ui| {
                if !matches!(self.role.as_str(), "assistant" | "user") {
                    ui.strong(role);
                }
                if self.role == "plan"
                    && !self.plan_status.is_empty()
                    && self.plan_status != "active"
                {
                    ui.weak(&self.plan_status);
                }
                if self.streaming {
                    ui.weak("Streaming");
                }
            });
        }
        let visible = self
            .plan
            .as_mut()
            .filter(|plan| !plan.expanded)
            .and_then(|plan| plan.preview.as_mut())
            .unwrap_or(&mut self.rows);
        for (index, row) in visible.iter_mut().enumerate() {
            ui.push_id(index, |ui| row.show(ui, false));
        }
        if let Some(plan) = self.plan.as_mut() {
            ui.horizontal(|ui| {
                if plan.preview.is_some()
                    && ui
                        .button(if plan.expanded {
                            "Collapse plan"
                        } else {
                            "Expand plan"
                        })
                        .clicked()
                {
                    plan.expanded = !plan.expanded;
                }
                if ui.button("Copy plan").clicked() {
                    ui.ctx().copy_text(format!("{}\n", self.text.trim_end()));
                }
                if can_write && ui.button("Save to workspace").clicked() {
                    save = Some(PlanSave {
                        item: self.id.clone(),
                        path: if plan.last_path.is_empty() {
                            plan.filename.clone()
                        } else {
                            plan.last_path.clone()
                        },
                        pending: None,
                        error: None,
                    });
                }
                if ui.button("Download as Markdown").clicked() {
                    let ctx = ui.ctx().clone();
                    downloads
                        .get_or_insert_with(|| {
                            craft_dialogs::Dialogs::new(craft_dialogs::Wake::new(move || {
                                ctx.request_repaint()
                            }))
                        })
                        .ask(
                            craft_dialogs::FileDialog::save()
                                .title("Download plan")
                                .file_name(&plan.filename)
                                .filter("Markdown", &["md"]),
                            format!("{}\n", self.text.trim_end()),
                        );
                }
            });
        }
        save
    }
}

struct PlanSave {
    item: String,
    path: String,
    pending: Option<String>,
    error: Option<String>,
}

#[derive(Default)]
pub struct Transcript {
    messages: Vec<Message>,
    downloads: Option<craft_dialogs::Dialogs<String>>,
    download_error: Option<String>,
    pub can_write: bool,
    save: Option<PlanSave>,
    saved: Option<String>,
    reveal: Option<usize>,
    highlighted: Option<usize>,
    pub images: TranscriptImages,
}

impl Transcript {
    pub fn poll_downloads(&mut self) {
        if let Some(downloads) = self.downloads.as_mut() {
            for (contents, answer) in downloads.take_answers() {
                match answer {
                    craft_dialogs::Answer::Saved { path, .. } => {
                        self.download_error =
                            craft_atomic::atomic_write(&path, contents.as_bytes())
                                .err()
                                .map(|e| e.to_string());
                    }
                    craft_dialogs::Answer::Unavailable(reason) => {
                        self.download_error = Some(reason)
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn interrupt_plan_save(&mut self) {
        if let Some(save) = &mut self.save
            && save.pending.take().is_some()
        {
            save.error =
                Some("Save was not confirmed. Check the workspace file before retrying.".into());
        }
    }

    pub fn saved_plan(&mut self, value: &Value) {
        let Some(save) = &mut self.save else {
            return;
        };
        if save.pending.is_none() || save.pending.as_deref() != value["requestId"].as_str() {
            return;
        }
        save.pending = None;
        if let Some(error) = value["error"].as_str() {
            save.error = Some(error.into());
        } else {
            if let Some(plan) = self
                .messages
                .iter_mut()
                .find(|message| message.id == save.item)
                .and_then(|m| m.plan.as_mut())
            {
                plan.last_path = save.path.clone();
            }
            self.saved = Some(format!("Plan saved to {}", save.path));
            self.save = None;
        }
    }

    pub fn clear(&mut self) {
        self.can_write = false;
        self.save = None;
        self.saved = None;
        self.messages.clear();
        self.images = TranscriptImages::default();
        self.reveal = None;
        self.highlighted = None;
    }

    pub fn reveal_message(&mut self, message_id: Option<&str>, find_query: Option<&str>) -> bool {
        let index = message_id
            .filter(|id| !id.is_empty())
            .and_then(|id| self.messages.iter().position(|message| message.id == id))
            .or_else(|| {
                let needle = find_query.filter(|query| !query.is_empty())?;
                self.messages
                    .iter()
                    .position(|message| message.text.contains(needle))
            });
        if let Some(i) = index {
            if let Some(plan) = &mut self.messages[i].plan {
                plan.expanded = true;
            }
            self.reveal = index;
            self.highlighted = index;
        }
        index.is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.messages.iter().map(|m| m.text.as_str())
    }

    pub fn update(&mut self, value: &Value) -> Result<(), serde_json::Error> {
        let snapshot = Vec::<WireMessage<'_>>::deserialize(value)?;
        self.messages.truncate(snapshot.len());
        for (index, wire) in snapshot.iter().enumerate() {
            if let Some(old) = self.messages.get_mut(index) {
                if wire.id == old.id && wire.role == old.role && wire.text == old.text {
                    old.streaming = wire.streaming;
                    if old.plan_status != wire.plan_status {
                        old.plan_status = wire.plan_status.into();
                    }
                    old.attachments.clone_from(&wire.attachments);
                    continue;
                }
                let mut next = Message::new(wire);
                if wire.id == old.id && wire.role == old.role {
                    if let (Some(previous), Some(plan)) = (&old.plan, next.plan.as_mut()) {
                        plan.expanded = previous.expanded;
                        plan.last_path.clone_from(&previous.last_path);
                    }
                    for (new, prev) in next.rows.iter_mut().zip(&old.rows) {
                        if new.block == prev.block {
                            new.height = prev.height;
                        }
                    }
                }
                *old = next;
            } else {
                self.messages.push(Message::new(wire));
            }
        }
        Ok(())
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        thread: Option<&str>,
        offset: Option<f32>,
    ) -> Option<Value> {
        self.images.pump(ui.ctx());
        let mut request = None;
        if let Some(error) = &self.download_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        let reveal = self.reveal.take();
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(("transcript", thread))
            .stick_to_bottom(reveal.is_none());
        if let Some(offset) = offset {
            scroll = scroll.vertical_scroll_offset(offset);
        }
        scroll.show(ui, |ui| {
            for (index, message) in self.messages.iter_mut().enumerate() {
                if index > 0 {
                    ui.add_space(16.0);
                }
                let key = egui::IdSalt::new((index, &message.id));
                let row = ui.push_id(key, |ui| {
                    let user = message.role == "user";
                    let max_width = (ui.available_width() * 0.82).clamp(1.0, 592.0);
                    let width = if user && message.attachments.is_empty() {
                        ui.painter()
                            .layout_no_wrap(
                                message.text.clone(),
                                egui::TextStyle::Body.resolve(ui.style()),
                                ui.visuals().text_color(),
                            )
                            .size()
                            .x
                            .clamp(1.0, max_width)
                    } else {
                        max_width
                    };
                    let mut render = |ui: &mut egui::Ui| {
                        if self.highlighted == Some(index) {
                            ui.weak("Search result");
                        }
                        if let Some(save) = message.show(ui, &mut self.downloads, self.can_write) {
                            self.save = Some(save);
                            self.saved = None;
                        }
                        if let Some(thread) = thread {
                            for attachment in &message.attachments {
                                ui.push_id(egui::IdSalt::new(&attachment.id), |ui| {
                                    if let Some(command) =
                                        self.images.show(ui, thread, &message.id, attachment)
                                    {
                                        request = Some(command);
                                    }
                                });
                            }
                        }
                    };
                    if user {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            egui::Frame::new()
                                .fill(ui.visuals().widgets.inactive.weak_bg_fill)
                                .inner_margin(10)
                                .corner_radius(12)
                                .show(ui, |ui| {
                                    ui.set_max_width(width);
                                    ui.vertical(render);
                                });
                        });
                    } else {
                        render(ui);
                    }
                });
                if reveal == Some(index) {
                    row.response.scroll_to_me(Some(egui::Align::Center));
                }
            }
        });
        if let Some(message) = &self.saved {
            ui.label(message);
        }
        if let (Some(save), Some(thread_id)) = (&mut self.save, thread) {
            let mut close = false;
            let modal = egui::Modal::new(egui::Id::unique(("save-plan", thread_id))).show(ui.ctx(), |ui| {
                ui.heading("Save plan to workspace");
                ui.label("Workspace path");
                ui.add_enabled(save.pending.is_none(), egui::TextEdit::singleline(&mut save.path));
                if let Some(error) = &save.error { ui.colored_label(ui.visuals().error_fg_color, error); }
                ui.horizontal(|ui| {
                    close = ui.add_enabled(save.pending.is_none(), egui::Button::new("Cancel")).clicked();
                    if ui.add_enabled(self.can_write && save.pending.is_none() && !save.path.trim().is_empty(), egui::Button::new("Save")).clicked() {
                        let id = crate::new_thread::request_id();
                        save.path = save.path.trim().to_owned();
                        request = Some(serde_json::json!({"type":"workspaceFile","threadId":thread_id,"requestId":id,
                          "value":{"op":"savePlan","path":save.path,"itemId":save.item}}));
                        save.pending = Some(id); save.error = None;
                    }
                });
            });
            if close || (save.pending.is_none() && modal.should_close()) {
                self.save = None;
            }
        }
        self.images.show_viewer(ui.ctx());
        request
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn revealing_search_uses_stable_id_before_legacy_text() {
        let mut transcript = Transcript::default();
        transcript
            .update(&json!([
                {"id":"older","role":"user","text":"matching spelling"},
                {"id":"target","role":"assistant","text":"another reply"}
            ]))
            .unwrap();
        assert!(transcript.reveal_message(Some("target"), Some("matching")));
        assert_eq!(transcript.reveal, Some(1));
        assert!(transcript.reveal_message(None, Some("matching")));
        assert_eq!(transcript.reveal, Some(0));
        assert!(!transcript.reveal_message(Some("missing"), Some("not present")));
        transcript.clear();
        assert_eq!(transcript.highlighted, None);
    }

    #[test]
    fn markdown_tables_keep_their_header_rows_and_inline_code() {
        let mut blocks = parse(
            "|Step|Tool|Result|\n|---|---|---|\n|Read|`read`|1 file|\n|Test|execute|12 passed|",
        );
        let Block::Table(rows) = blocks.remove(0) else {
            panic!("expected a table")
        };
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.len() == 3));
        assert!(rows[0][0].spans[0].marks.strong > 0);
        assert!(rows[1][1].spans[0].marks.code);
        assert_eq!(rows[2][2].spans[0].text, "12 passed");
    }

    #[test]
    fn blocks_keep_headings_list_numbers_and_separate_copyable_code() {
        let rows = parse(
            "## Install\n\n3. First\n4. Next\n\n```rust\n\tfn main() {}\n```\n\n```sh\necho ok\n```",
        );
        let Block::Prose(heading) = &rows[0] else {
            panic!("expected heading")
        };
        assert_eq!(heading.heading, 2);
        assert_eq!(heading.spans[0].text, "Install");
        let text = |block: &Block| match block {
            Block::Prose(p) => p
                .spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>(),
            _ => String::new(),
        };
        assert_eq!(text(&rows[1]), "3. First");
        assert_eq!(text(&rows[2]), "4. Next");
        assert!(
            matches!(&rows[3], Block::Code { language, text } if language == "rust" && text == "\tfn main() {}\n")
        );
        assert!(
            matches!(&rows[4], Block::Code { language, text } if language == "sh" && text == "echo ok\n")
        );
    }

    #[test]
    fn a_stream_snapshot_replaces_only_the_changed_message() {
        let mut transcript = Transcript::default();
        let snapshot = |text: &str, streaming: bool| {
            json!([
                {"id":"user","role":"user","text":"# literal prompt"},
                {"id":"reply","role":"assistant","text":text,"streaming":streaming}
            ])
        };
        transcript.update(&snapshot("almost", true)).unwrap();
        let original = transcript.messages[0].rows.as_ptr();
        transcript.update(&snapshot("all done", false)).unwrap();
        assert_eq!(transcript.messages[0].rows.as_ptr(), original);
        assert_eq!(
            transcript.iter().collect::<Vec<_>>(),
            ["# literal prompt", "all done"]
        );
        assert!(!transcript.messages[1].streaming);
        transcript.update(&json!([])).unwrap();
        assert!(transcript.messages.is_empty());
    }

    #[test]
    fn proposed_plans_use_markdown_and_accept_status_changes_without_reparsing() {
        let mut view = Transcript::default();
        let mut row = json!([{"id":"item", "role":"plan", "text":"# Steps\n## Write tests", "planTitle":"Steps", "planBody":"## Write tests", "planPreview":"Short preview", "planStatus":"active"}]);
        view.update(&row).unwrap();
        assert!(matches!(&view.messages[0].rows[0].block, Block::Prose(p) if p.heading == 2));
        assert!(!view.messages[0].plan.as_ref().unwrap().expanded);
        assert!(view.reveal_message(Some("item"), None));
        assert!(view.messages[0].plan.as_ref().unwrap().expanded);
        let cached = view.messages[0].rows.as_ptr();
        row[0]["planStatus"] = json!("superseded");
        view.update(&row).unwrap();
        assert_eq!(view.messages[0].plan_status, "superseded");
        assert_eq!(cached, view.messages[0].rows.as_ptr());
    }

    #[test]
    fn save_result_tracks_the_selected_plan_and_only_the_current_request() {
        let mut view = Transcript::default();
        view.update(&json!([{"id":"plan-item","role":"plan","text":"Do the work","planFilename":"plan.md"}])).unwrap();
        view.save = Some(PlanSave {
            item: "plan-item".into(),
            path: "docs/plan.md".into(),
            pending: Some("save-1".into()),
            error: None,
        });
        view.saved_plan(&json!({"requestId":"stale"}));
        assert_eq!(
            view.save.as_ref().unwrap().pending.as_deref(),
            Some("save-1")
        );
        view.interrupt_plan_save();
        assert!(view.save.as_ref().unwrap().error.is_some());
        view.save.as_mut().unwrap().pending = Some("retry".into());
        view.saved_plan(&json!({"requestId":"retry"}));
        assert!(view.save.is_none());
        assert_eq!(
            view.messages[0].plan.as_ref().unwrap().last_path,
            "docs/plan.md"
        );
        view.clear();
        assert!(view.saved.is_none());
    }

    #[test]
    fn code_copies_exactly_on_click() {
        let ctx = egui::Context::default();
        let code = "\tprintln!(\"hello\");\n";
        let frame = |events| {
            let mut rect = egui::Rect::NOTHING;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    rect = code_block(ui, "rust", code).rect;
                },
            );
            out.textures_delta.clear();
            (rect, out.platform_output.commands)
        };
        let (rect, commands) = frame(vec![]);
        assert!(commands.is_empty());
        let pos = rect.center();
        let click = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(pos), click(true)]);
        let (_, commands) = frame(vec![click(false)]);
        assert!(matches!(&commands[..], [egui::OutputCommand::CopyText(text)] if text == code));
    }

    #[test]
    fn file_task_markers_use_utf8_source_offsets_and_ignore_code() {
        let source = "é\r\n\r\n- [ ] First\r\n- [X] Second\r\n\r\n```text\n- [ ] Example\n```";
        let view = MarkdownView::new(source);
        let markers: Vec<_> = view
            .rows
            .iter()
            .filter_map(|row| {
                if let Block::Prose(p) = &row.block {
                    p.task
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            markers,
            vec![
                (source.find("[ ]").unwrap(), false),
                (source.find("[X]").unwrap(), true)
            ]
        );
    }

    #[test]
    fn links_images_and_html_are_only_text() {
        let rows = parse("[local](file:///tmp/x) ![picture](https://example.org/a.png) <b>tag</b>");
        let Block::Prose(p) = &rows[0] else {
            panic!("expected prose")
        };
        let text = p
            .spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>();
        assert!(text.contains("local"));
        assert!(text.contains("picture"));
        assert!(text.contains("<b>tag</b>"));
    }
}
