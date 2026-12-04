use crate::approval_text::approval_text_parts;
use craft_ui_shell::{
    choice::{Checkbox, Radio, RadioGroup},
    contract::{Bind, Props as _, Show as _, ShowContainer as _},
};
use eframe::egui::{self, RichText};
use serde::Deserialize;
use serde_json::{Map, Value, json};

#[derive(Deserialize)]
struct Choice {
    label: String,
    description: String,
    value: Option<String>,
    preview: Option<String>,
}

impl Choice {
    fn value(&self) -> &str {
        self.value
            .as_deref()
            .unwrap_or_else(|| trim_answer(&self.label))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Field {
    id: String,
    header: String,
    question: String,
    options: Vec<Choice>,
    #[serde(default)]
    multi_select: bool,
    min_selections: Option<usize>,
    allow_custom_answer: Option<bool>,
    initial_answer: Option<String>,
    required: Option<bool>,
}

impl Field {
    fn custom_allowed(&self) -> bool {
        self.allow_custom_answer != Some(false)
            && !(self.multi_select && self.required == Some(true) && self.min_selections.is_some())
    }
}

#[derive(Default)]
struct Draft {
    choices: Vec<String>,
    custom: String,
}

impl Draft {
    fn choose(&mut self, field: &Field, value: String) {
        self.custom.clear();
        if !field.multi_select {
            self.choices = vec![value];
        } else if self.choices.contains(&value) {
            self.choices.retain(|choice| choice != &value);
        } else {
            self.choices.push(value);
        }
    }

    fn answer(&self, field: &Field) -> Option<Value> {
        let custom = if field.initial_answer.is_some() {
            &self.custom
        } else {
            trim_answer(&self.custom)
        };
        if field.custom_allowed() && !custom.is_empty() {
            return Some(json!(custom));
        }
        if field.required == Some(false) && field.options.is_empty() {
            return Some(json!(""));
        }
        if field.multi_select {
            if self.choices.is_empty() {
                if field.custom_allowed() && field.initial_answer.is_some() {
                    return Some(json!(custom));
                }
                return (field.required != Some(true)).then(|| json!([]));
            }
            return (self.choices.len() >= field.min_selections.unwrap_or(1))
                .then(|| json!(self.choices));
        }
        self.choices
            .first()
            .map(|choice| json!(choice))
            .or_else(|| {
                (field.custom_allowed() && field.initial_answer.is_some()).then(|| json!(custom))
            })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    request_id: String,
    owner_thread_id: String,
    owner_title: String,
    version: String,
    questions: Vec<Field>,
    response_capability: String,
    state: String,
    dismissible: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResultEvent {
    thread_id: String,
    request_id: String,
    question_request_id: String,
    ok: bool,
    error: Option<String>,
}

struct Card {
    request: Request,
    drafts: Vec<Draft>,
    pending: Option<String>,
    confirmed: bool,
    error: Option<String>,
}

impl Card {
    fn new(request: Request) -> Self {
        let drafts = request
            .questions
            .iter()
            .map(|field| Draft {
                custom: field.initial_answer.clone().unwrap_or_default(),
                ..Draft::default()
            })
            .collect();
        Self {
            request,
            drafts,
            pending: None,
            confirmed: false,
            error: None,
        }
    }

    fn answers(&self) -> Option<Map<String, Value>> {
        let mut result = Map::new();
        for (field, draft) in self.request.questions.iter().zip(&self.drafts) {
            match draft.answer(field) {
                Some(value) => {
                    result.insert(field.id.clone(), value);
                }
                None if field.required == Some(false) => {}
                None => return None,
            }
        }
        if self.request.response_capability == "message"
            && !result.values().any(|value| {
                value.is_array() || value.as_str().is_some_and(|s| !trim_answer(s).is_empty())
            })
        {
            return None;
        }
        Some(result)
    }

    fn enabled(&self) -> bool {
        self.request.state == "ready" && self.pending.is_none() && !self.confirmed
    }

    fn begin(&mut self, thread_id: &str, request_id: String, dismiss: bool) -> Option<Value> {
        if !self.enabled() || (dismiss && !self.request.dismissible) {
            return None;
        }
        let action = if dismiss {
            "dismissQuestion"
        } else {
            "respondQuestion"
        };
        let mut value = json!({
            "questionRequestId": self.request.request_id,
            "ownerThreadId": self.request.owner_thread_id,
            "version": self.request.version,
        });
        if !dismiss {
            value["answers"] = json!(self.answers()?);
        }
        let event =
            json!({"type": action, "threadId": thread_id, "requestId": request_id, "value": value});
        self.pending = Some(request_id);
        self.error = None;
        Some(event)
    }

    fn status(&self) -> Option<&'static str> {
        if self.confirmed {
            return Some("Response sent. Waiting for the provider.");
        }
        if self.pending.is_some() {
            return Some("Sending response…");
        }
        match self.request.state.as_str() {
            "ready" => None,
            "sending" => Some("Another response is in progress."),
            "read-only" => Some("This session lacks permission to respond."),
            "not-resumable" => Some("The provider session is gone. Interrupt or restart the run."),
            "details-unavailable" => Some("Waiting for the provider’s question details."),
            _ => Some("This question format is unsupported in this client."),
        }
    }

    fn show(&mut self, ui: &mut egui::Ui, thread_id: &str) -> Option<bool> {
        let enabled = self.enabled() && ui.is_enabled();
        ui.strong("Provider question");
        if self.request.owner_thread_id != thread_id {
            ui.label(safe(&self.request.owner_title));
        }
        if let Some(status) = self.status() {
            ui.weak(status);
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, safe(error));
        }
        ui.add_enabled_ui(enabled, |ui| {
            for (field, draft) in self.request.questions.iter().zip(&mut self.drafts) {
                ui.push_id(egui::IdSalt::new(&field.id), |ui| {
                    show_field(ui, field, draft)
                });
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    enabled && self.answers().is_some(),
                    egui::Button::new("Submit answers"),
                )
                .clicked()
            {
                Some(false)
            } else if self.request.dismissible
                && ui
                    .add_enabled(enabled, egui::Button::new("Dismiss without answering"))
                    .clicked()
            {
                Some(true)
            } else {
                None
            }
        })
        .inner
    }
}

fn trim_answer(value: &str) -> &str {
    value.trim_matches(|c: char| c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace()))
}

fn safe(value: &str) -> String {
    let scan = approval_text_parts(value);
    let mut text = String::new();
    fn append(into: &mut String, part: crate::approval_text::Part) {
        if part.named {
            into.push('<');
        }
        into.push_str(&part.text);
        if part.named {
            into.push('>');
        }
    }
    for part in scan.parts {
        append(&mut text, part);
    }
    if scan.hidden_length > 0 {
        text.push_str(&format!(
            "\n… {} characters omitted …\n",
            scan.hidden_length
        ));
        for part in scan.tail {
            append(&mut text, part);
        }
    }
    text
}

fn show_field(ui: &mut egui::Ui, field: &Field, draft: &mut Draft) {
    ui.strong(safe(&field.header));
    ui.label(safe(&field.question));
    if field.multi_select {
        if let Some(minimum) = field.min_selections {
            ui.weak(format!("Choose at least {minimum}."));
        }
        for (index, choice) in field.options.iter().enumerate() {
            ui.push_id(egui::IdSalt::new(index), |ui| {
                let checked = draft.choices.iter().any(|value| value == choice.value());
                let changed = Checkbox::new(Bind::given(checked))
                    .label(safe(&choice.label))
                    .show(ui)
                    .events
                    .committed()
                    .copied()
                    .is_some_and(|value| value != checked);
                if changed {
                    draft.choose(field, choice.value().to_owned());
                }
                choice_details(ui, choice, checked);
            });
        }
    } else if !field.options.is_empty() {
        let active = draft.choices.first().cloned();
        let selection = RadioGroup::new(safe(&field.header), Bind::given(active.clone()))
            .show(ui, |ui, _| {
                for (index, choice) in field.options.iter().enumerate() {
                    ui.push_id(egui::IdSalt::new(index), |ui| {
                        Radio::new(Some(choice.value().to_owned()))
                            .label(safe(&choice.label))
                            .show(ui);
                        choice_details(ui, choice, active.as_deref() == Some(choice.value()));
                    });
                }
            })
            .events
            .committed()
            .cloned()
            .flatten();
        if let Some(selection) = selection {
            draft.choose(field, selection);
        }
    }
    if field.custom_allowed() {
        let response = ui.add(
            egui::TextEdit::multiline(&mut draft.custom)
                .desired_rows(2)
                .hint_text("Custom answer"),
        );
        if response.changed()
            && (field.initial_answer.is_some() || !trim_answer(&draft.custom).is_empty())
        {
            draft.choices.clear();
        }
    }
}

fn choice_details(ui: &mut egui::Ui, choice: &Choice, selected: bool) {
    ui.weak(safe(&choice.description));
    if selected && let Some(preview) = &choice.preview {
        ui.label(RichText::new(safe(preview)).monospace());
    }
}

#[derive(Default)]
pub struct Panel {
    thread: String,
    cards: Vec<Card>,
    sequence: u64,
}

impl Panel {
    pub fn clear(&mut self) {
        self.thread.clear();
        self.cards.clear();
    }

    pub fn update(&mut self, thread: &str, value: &Value) -> Result<(), serde_json::Error> {
        let rows = match Vec::<Request>::deserialize(value) {
            Ok(rows) => rows,
            Err(error) => {
                self.clear();
                return Err(error);
            }
        };
        if self.thread != thread {
            self.clear();
            self.thread = thread.to_owned();
        }
        let mut current = std::mem::take(&mut self.cards);
        self.cards = rows
            .into_iter()
            .map(|request| {
                if let Some(index) = current.iter().position(|card| {
                    card.request.request_id == request.request_id
                        && card.request.owner_thread_id == request.owner_thread_id
                        && card.request.version == request.version
                }) {
                    let mut card = current.swap_remove(index);
                    card.request = request;
                    card
                } else {
                    Card::new(request)
                }
            })
            .collect();
        Ok(())
    }

    pub fn blocks_message(&self) -> bool {
        self.cards.iter().any(|card| {
            card.request.owner_thread_id == self.thread
                && matches!(
                    card.request.response_capability.as_str(),
                    "live" | "message"
                )
        })
    }

    pub fn result(&mut self, value: &Value) {
        let Ok(event) = ResultEvent::deserialize(value) else {
            return;
        };
        if event.thread_id != self.thread {
            return;
        }
        let Some(card) = self.cards.iter_mut().find(|card| {
            card.request.request_id == event.question_request_id
                && card.pending.as_deref() == Some(event.request_id.as_str())
        }) else {
            return;
        };
        card.pending = None;
        card.confirmed = event.ok;
        if !event.ok {
            card.error = event
                .error
                .or_else(|| Some("The response was not confirmed.".into()));
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, selected: Option<&str>) -> Option<Value> {
        let thread = selected.filter(|thread| *thread == self.thread)?;
        if self.cards.is_empty() {
            return None;
        }
        let mut action = None;
        egui::ScrollArea::vertical()
            .id_salt(("provider questions", thread))
            .max_height(290.)
            .show(ui, |ui| {
                for card in &mut self.cards {
                    let id = egui::IdSalt::new((
                        &card.request.owner_thread_id,
                        &card.request.request_id,
                        &card.request.version,
                    ));
                    let dismiss = ui
                        .push_id(id, |ui| ui.group(|ui| card.show(ui, thread)).inner)
                        .inner;
                    if action.is_none()
                        && let Some(dismiss) = dismiss
                    {
                        self.sequence += 1;
                        action = card.begin(thread, format!("question-{}", self.sequence), dismiss);
                    }
                }
            });
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(version: &str, state: &str) -> Value {
        json!([{
            "requestId":"request", "ownerThreadId":"thread", "ownerTitle":"Project",
            "version": version, "state":state, "responseCapability":"live", "dismissible":false,
            "questions":[{"id":"pick","header":"Choice","question":"Which?","options":[
                {"label":"One","description":"First","value":" one "},
                {"label":"Two","description":"Second"}
            ],"multiSelect":true,"required":true,"minSelections":2}]
        }])
    }

    #[test]
    fn requires_minimum_choices_and_preserves_provider_values() {
        let mut panel = Panel::default();
        panel.update("thread", &fixture("1", "ready")).unwrap();
        let card = &mut panel.cards[0];
        let field = &card.request.questions[0];
        card.drafts[0].custom = "freeform cannot replace a required selection".into();
        card.drafts[0].choose(field, " one ".into());
        assert!(card.answers().is_none());
        card.drafts[0].choose(field, "Two".into());
        let sent = card.begin("thread", "send".into(), false).unwrap();
        assert_eq!(sent["value"]["answers"]["pick"], json!([" one ", "Two"]));
        assert!(card.begin("thread", "duplicate".into(), false).is_none());
    }

    #[test]
    fn only_correlated_results_settle_and_new_versions_discard_drafts() {
        let mut panel = Panel::default();
        panel.update("thread", &fixture("1", "ready")).unwrap();
        panel.cards[0].pending = Some("right".into());
        panel.result(
            &json!({"threadId":"thread","requestId":"old","questionRequestId":"request","ok":true}),
        );
        assert!(panel.cards[0].pending.is_some());
        panel.result(&json!({"threadId":"thread","requestId":"right","questionRequestId":"request","ok":true}));
        assert!(panel.cards[0].confirmed);
        panel.update("thread", &fixture("2", "read-only")).unwrap();
        assert!(!panel.cards[0].confirmed && !panel.cards[0].enabled());
        assert!(panel.blocks_message());
    }

    #[test]
    fn optional_freeform_and_initial_whitespace_follow_the_web_answers() {
        let field: Field = serde_json::from_value(json!({
            "id":"text","header":"Choice","question":"Explain?","options":[],"required":false
        }))
        .unwrap();
        assert_eq!(Draft::default().answer(&field), Some(json!("")));
        let draft = Draft {
            custom: "  typed  ".into(),
            ..Draft::default()
        };
        assert_eq!(draft.answer(&field), Some(json!("typed")));
        assert_eq!(trim_answer("\u{feff} \u{85}x "), "\u{85}x");
        let preset = Field {
            initial_answer: Some("  typed  ".into()),
            ..field
        };
        assert_eq!(draft.answer(&preset), Some(json!("  typed  ")));
    }
}
