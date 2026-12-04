use crate::approval_text::approval_text_parts;
use eframe::egui::{self, RichText, text::LayoutJob};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize, PartialEq)]
struct Choice {
    decision: String,
    label: String,
    warning: Option<String>,
}

#[derive(Deserialize, PartialEq)]
struct HookCommand {
    name: String,
    command: String,
}

#[derive(Deserialize, PartialEq)]
struct Hooks {
    branch: String,
    files: Vec<String>,
    commands: Vec<HookCommand>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Request {
    request_id: String,
    version: String,
    request_kind: String,
    detail: Option<String>,
    reason: Option<String>,
    app_name: Option<String>,
    push_hooks: Option<Hooks>,
    full_access_override: Option<String>,
    options: Vec<Choice>,
    response_capability: String,
    supports_feedback: bool,
    can_respond: bool,
    owner_thread_id: Option<String>,
    owner_title: Option<String>,
}

fn safe_text(ui: &egui::Ui, value: &str) -> LayoutJob {
    let scan = approval_text_parts(value);
    let mut job = LayoutJob::default();
    let mut append = |text: String, named: bool| {
        let mut run = RichText::new(text).monospace();
        if named {
            run = run
                .color(ui.visuals().warn_fg_color)
                .background_color(ui.visuals().extreme_bg_color);
        }
        run.append_to(
            &mut job,
            ui.style(),
            egui::FontSelection::Default,
            egui::Align::Center,
        );
    };
    for part in scan.parts {
        append(part.text, part.named);
    }
    if scan.hidden_length > 0 {
        append(
            format!(
                "\n… {} characters in the middle are not shown. The text ends with:\n",
                scan.hidden_length
            ),
            true,
        );
        for part in scan.tail {
            append(part.text, part.named);
        }
    }
    job
}

fn detail(ui: &mut egui::Ui, name: &str, value: &str) {
    ui.weak(name);
    ui.add(
        egui::Label::new(safe_text(ui, value))
            .wrap()
            .selectable(true),
    );
}

struct Card {
    request: Request,
    feedback: String,
    pending: Option<String>,
    confirmed: bool,
    error: Option<String>,
}

impl Card {
    fn enabled(&self) -> bool {
        self.request.can_respond
            && self.request.response_capability == "live"
            && self.pending.is_none()
    }

    fn begin(&mut self, thread: &str, decision: &str, id: &str) -> Option<Value> {
        if !self.enabled()
            || !self
                .request
                .options
                .iter()
                .any(|option| option.decision == decision)
        {
            return None;
        }
        let mut value = json!({"approvalId":self.request.request_id, "version":self.request.version, "decision":decision});
        value["ownerThreadId"] = json!(self.request.owner_thread_id.as_deref().unwrap_or(thread));
        if decision == "decline"
            && self.request.supports_feedback
            && !self.feedback.trim().is_empty()
        {
            value["feedback"] = json!(self.feedback.trim());
        }
        self.pending = Some(id.into());
        self.confirmed = false;
        self.error = None;
        Some(json!({"type":"respondApproval","threadId":thread,"requestId":id,"value":value}))
    }

    fn choices(&self, ui: &mut egui::Ui, primary: bool) -> Option<String> {
        let mut selected = None;
        for option in &self.request.options {
            let is_primary = matches!(option.decision.as_str(), "accept" | "decline");
            if is_primary != primary {
                continue;
            }
            ui.horizontal_wrapped(|ui| {
                let button = egui::Button::new(safe_text(ui, &option.label)).wrap();
                if ui.add_enabled(self.enabled(), button).clicked() {
                    selected = Some(option.decision.clone());
                }
                match option.decision.as_str() {
                    "acceptForSession" => {
                        ui.weak("Scope: this session");
                    }
                    "acceptAlways" => {
                        ui.weak("Scope: persistent approval");
                    }
                    _ => {}
                }
                if let Some(warning) = &option.warning {
                    ui.colored_label(ui.visuals().warn_fg_color, "Warning");
                    ui.add(egui::Label::new(safe_text(ui, warning)).wrap());
                }
            });
        }
        selected
    }

    fn show(&mut self, ui: &mut egui::Ui, thread: &str) -> Option<String> {
        let request = &self.request;
        let (title, detail_label) = match request.request_kind.as_str() {
            "command" => ("Command approval", "Command"),
            "file-change" => ("File change approval", "File change"),
            "file-read" => ("File read approval", "File to read"),
            "permission" => ("App permission approval", "Permission request"),
            "mcp-elicitation" => ("App access approval", "App access request"),
            _ => ("Approval requested", "Request"),
        };
        if let Some(owner_id) = &request.owner_thread_id
            && owner_id != thread
        {
            detail(
                ui,
                "Approval needed from",
                request.owner_title.as_deref().unwrap_or(owner_id),
            );
        }
        if let Some(hooks) = &request.push_hooks {
            ui.strong("Run this repository’s push hooks?");
            detail(ui, "Branch", &hooks.branch);
            for file in &hooks.files {
                detail(ui, "Hook file", file);
            }
            for hook in &hooks.commands {
                detail(ui, "Configured hook", &hook.name);
                detail(ui, "Command", &hook.command);
            }
        } else {
            ui.strong(title);
            if let Some(text) = &request.detail {
                detail(ui, detail_label, text);
            }
        }
        if let Some(name) = &request.app_name {
            detail(ui, "App", name);
        }
        if let Some(reason) = &request.reason {
            detail(ui, "Reason", reason);
        }
        if let Some(reason) = &request.full_access_override {
            ui.weak("Why approval is required in full-access mode");
            match reason.as_str() {
                "ask_rule" => {
                    ui.label("An ask rule in the agent’s own settings matches this action.");
                }
                "provider_check" => {
                    ui.label("The provider requires this check even in full-access mode.");
                }
                other => {
                    ui.label(safe_text(ui, other));
                }
            }
        }
        if request.response_capability != "live" {
            ui.weak("Provider process is gone. Interrupt or restart the run to respond.");
        } else if !request.can_respond {
            ui.weak("This session lacks permission to respond.");
        } else if self.confirmed {
            ui.weak("Decision sent. Waiting for the provider.");
        } else if self.pending.is_some() {
            ui.weak("Sending decision…");
        } else if request.options.is_empty() {
            ui.weak("The provider supplied no response options.");
        }
        if let Some(error) = &self.error {
            detail(ui, "Response failed", error);
        }
        if request.supports_feedback && request.options.iter().any(|o| o.decision == "decline") {
            ui.add_enabled(
                self.enabled(),
                egui::TextEdit::singleline(&mut self.feedback)
                    .hint_text("Feedback for decline (optional)"),
            );
        }
        let primary = self.choices(ui, true);
        if request
            .options
            .iter()
            .any(|option| !matches!(option.decision.as_str(), "accept" | "decline"))
        {
            let more = egui::CollapsingHeader::new("More approval options")
                .show(ui, |ui| self.choices(ui, false))
                .body_returned
                .flatten();
            return primary.or(more);
        }
        primary
    }
}

#[derive(PartialEq, Eq)]
pub enum Compose {
    Message,
    Feedback,
    Redirect,
    Blocked,
    Waiting,
}

pub enum Settlement {
    Ignore,
    Feedback,
    Redirect(String),
    Failed,
}

struct Submission {
    id: String,
    approval_id: Option<String>,
    draft: String,
    changed: bool,
    reviewed: Vec<(String, String)>,
}

#[derive(Default)]
pub struct Panel {
    thread: String,
    cards: Vec<Card>,
    sequence: u64,
    composer: Option<Submission>,
}

impl Panel {
    pub fn clear(&mut self) {
        self.composer = None;
        self.cards.clear();
        self.thread.clear();
    }

    pub fn update(&mut self, thread: &str, value: &Value) -> Result<(), serde_json::Error> {
        let rows = match Vec::<Request>::deserialize(value) {
            Ok(rows) => rows,
            Err(error) => {
                self.clear();
                return Err(error);
            }
        };
        if let Some(flow) = &mut self.composer
            && (thread != self.thread
                || (flow.approval_id.is_none()
                    && rows.iter().any(|row| {
                        row.owner_thread_id.as_deref().unwrap_or(thread) == thread
                            && row.response_capability == "live"
                            && !flow.reviewed.iter().any(|(id, version)| {
                                &row.request_id == id && &row.version == version
                            })
                    })))
        {
            flow.changed = true;
        }
        let mut prior = std::mem::take(&mut self.cards);
        if thread != self.thread {
            prior.clear();
            self.thread = thread.into();
        }
        self.cards = rows
            .into_iter()
            .map(|request| {
                if let Some(index) = prior.iter().position(|card| card.request == request) {
                    return prior.swap_remove(index);
                }
                Card {
                    request,
                    feedback: String::new(),
                    pending: None,
                    confirmed: false,
                    error: None,
                }
            })
            .collect();
        Ok(())
    }

    fn local(&self, card: &Card) -> bool {
        card.request
            .owner_thread_id
            .as_deref()
            .unwrap_or(&self.thread)
            == self.thread
    }

    pub fn composer_mode(&self) -> Compose {
        if self.thread.is_empty() || self.composer.is_some() {
            return Compose::Waiting;
        }
        let mut own = self
            .cards
            .iter()
            .filter(|card| self.local(card) && card.request.response_capability == "live");
        let Some(first) = own.next() else {
            return Compose::Message;
        };
        let available =
            |c: &Card| c.enabled() && c.request.options.iter().any(|o| o.decision == "decline");
        if !available(first) {
            return Compose::Blocked;
        }
        if first.request.supports_feedback {
            return Compose::Feedback;
        }
        if own.all(available) {
            Compose::Redirect
        } else {
            Compose::Blocked
        }
    }

    pub fn draft_changed(&mut self) {
        if let Some(request) = &mut self.composer {
            request.changed = true;
        }
    }

    pub fn submit_draft(&mut self, draft: &str) -> Option<Value> {
        let mode = self.composer_mode();
        if draft.trim().is_empty() || !matches!(mode, Compose::Feedback | Compose::Redirect) {
            return None;
        }
        self.sequence += 1;
        let id = format!("approval-{}", self.sequence);
        let mut reviewed = vec![];
        let mut targets = self.cards.iter_mut().filter(|card| {
            card.request
                .owner_thread_id
                .as_deref()
                .unwrap_or(&self.thread)
                == self.thread
                && card.request.response_capability == "live"
        });
        let (approval_id, command) = if mode == Compose::Feedback {
            let card = targets.next()?;
            let mut command = card.begin(&self.thread, "decline", &id)?;
            command["value"]["feedback"] = json!(draft.trim());
            (Some(card.request.request_id.clone()), command)
        } else {
            let approvals: Vec<_> = targets
                .map(|card| {
                    reviewed.push((
                        card.request.request_id.clone(),
                        card.request.version.clone(),
                    ));
                    card.pending = Some(id.clone());
                    json!({"approvalId":card.request.request_id, "version":card.request.version})
                })
                .collect();
            (
                None,
                json!({"type":"declineApprovals","threadId":self.thread,"requestId":id,"value":{"approvals":approvals}}),
            )
        };
        self.composer = Some(Submission {
            id,
            approval_id,
            draft: draft.into(),
            changed: false,
            reviewed,
        });
        Some(command)
    }

    pub fn settle(
        &mut self,
        value: &Value,
        bulk: bool,
        selected: Option<&str>,
        draft: &str,
    ) -> Settlement {
        let Some(flow) = &self.composer else {
            return Settlement::Ignore;
        };
        if value["threadId"].as_str() != Some(&self.thread)
            || value["requestId"].as_str() != Some(&flow.id)
            || bulk != flow.approval_id.is_none()
            || (!bulk && value["approvalId"].as_str() != flow.approval_id.as_deref())
        {
            return Settlement::Ignore;
        }
        let Some(ok) = value["ok"].as_bool() else {
            return Settlement::Ignore;
        };
        let Some(flow) = self.composer.take() else {
            return Settlement::Ignore;
        };
        if bulk {
            for card in &mut self.cards {
                if card.pending.as_deref() == Some(&flow.id) {
                    if ok {
                        card.confirmed = true;
                    } else {
                        card.pending = None;
                    }
                }
            }
        }
        if !ok {
            return Settlement::Failed;
        }
        if flow.changed || selected != Some(&self.thread) || flow.draft != draft {
            return Settlement::Ignore;
        }
        if bulk {
            Settlement::Redirect(flow.id)
        } else {
            Settlement::Feedback
        }
    }

    pub fn result(&mut self, value: &Value) {
        if value["threadId"].as_str() != Some(&self.thread) {
            return;
        }
        let (Some(approval), Some(correlation), Some(ok)) = (
            value["approvalId"].as_str(),
            value["requestId"].as_str(),
            value["ok"].as_bool(),
        ) else {
            return;
        };
        if let Some(card) = self.cards.iter_mut().find(|card| {
            card.request.request_id == approval && card.pending.as_deref() == Some(correlation)
        }) {
            if ok {
                card.confirmed = true;
            } else {
                card.pending = None;
                card.error = Some(
                    value["error"]
                        .as_str()
                        .unwrap_or("Decision was not confirmed.")
                        .into(),
                );
            }
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, selected: Option<&str>) -> Option<Value> {
        if self.cards.is_empty() || selected != Some(&self.thread) {
            return None;
        }
        let mut command = None;
        egui::ScrollArea::vertical()
            .id_salt("pending-approvals")
            .max_height((ui.available_height() * 0.55).max(90.))
            .show(ui, |ui| {
                for card in &mut self.cards {
                    let id = egui::IdSalt::new((
                        &card.request.owner_thread_id,
                        &card.request.request_id,
                        &card.request.version,
                    ));
                    ui.push_id(id, |ui| {
                        let decision = egui::Frame::group(ui.style())
                            .show(ui, |ui| card.show(ui, &self.thread))
                            .inner;
                        if let Some(decision) = decision {
                            self.sequence += 1;
                            command = card.begin(
                                &self.thread,
                                &decision,
                                &format!("approval-{}", self.sequence),
                            );
                        }
                    });
                }
            });
        command
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, version: &str) -> Value {
        json!({"requestId":id,"version":version,"requestKind":"command","detail":"echo example",
            "options":[{"decision":"decline","label":"Decline this command"},
                {"decision":"accept","label":"Run once","warning":"Runs a shell command."}],
            "responseCapability":"live","supportsFeedback":true,"canRespond":true})
    }
    #[test]
    fn responds_only_to_a_current_supported_choice_and_holds_it_until_settlement() {
        let mut panel = Panel::default();
        panel.update("one", &json!([row("r", "v1")])).unwrap();
        let card = &mut panel.cards[0];
        assert!(card.begin("one", "acceptAlways", "wrong").is_none());
        card.feedback = "  use dry run  ".into();
        let command = card.begin("one", "decline", "id-1").unwrap();
        assert_eq!(command["threadId"], "one");
        assert_eq!(command["value"]["version"], "v1");
        assert_eq!(command["value"]["feedback"], "use dry run");
        assert!(card.begin("one", "accept", "id-2").is_none());
        panel.update("one", &json!([row("r", "v1")])).unwrap();
        panel.result(&json!({"threadId":"other","approvalId":"r","requestId":"id-1","ok":false}));
        assert!(!panel.cards[0].enabled());
        panel.result(&json!({"threadId":"one","approvalId":"r","requestId":"id-1","ok":true}));
        assert!(!panel.cards[0].enabled());
        panel.update("one", &json!([])).unwrap();
        assert!(panel.cards.is_empty());
    }
    #[test]
    fn read_only_provider_gone_and_stale_requests_cannot_change_a_current_request() {
        let mut panel = Panel::default();
        let mut prior = row("r", "old");
        panel.update("one", &json!([prior])).unwrap();
        panel.cards[0].begin("one", "accept", "old-id").unwrap();
        panel.update("one", &json!([row("r", "new")])).unwrap();
        panel.cards[0].begin("one", "decline", "new-id").unwrap();
        panel.result(&json!({"threadId":"one","approvalId":"r","requestId":"old-id","ok":false}));
        assert!(!panel.cards[0].enabled());
        panel.result(&json!({"threadId":"one","approvalId":"r","requestId":"new-id","ok":false,"error":"Denied"}));
        assert!(panel.cards[0].enabled());
        prior["canRespond"] = json!(false);
        panel.update("one", &json!([prior])).unwrap();
        assert!(panel.cards[0].begin("one", "accept", "next").is_none());
        prior["canRespond"] = json!(true);
        prior["responseCapability"] = json!("not_resumable");
        panel.update("one", &json!([prior])).unwrap();
        assert!(panel.cards[0].begin("one", "accept", "next").is_none());
        prior["responseCapability"] = json!("live");
        prior["options"] = json!([]);
        panel.update("one", &json!([prior])).unwrap();
        assert!(panel.cards[0].begin("one", "accept", "next").is_none());
    }

    #[test]
    fn child_decisions_target_the_owner_but_redirects_only_decline_local_approvals() {
        let mut panel = Panel::default();
        let mut parent = row("same", "parent-version");
        parent["supportsFeedback"] = json!(false);
        let mut child = row("same", "child-version");
        child["ownerThreadId"] = json!("child");
        child["ownerTitle"] = json!("Subagent");
        panel.update("parent", &json!([child, parent])).unwrap();
        let child_action = panel.cards[0]
            .begin("parent", "accept", "choose-child")
            .unwrap();
        assert_eq!(child_action["threadId"], "parent");
        assert_eq!(child_action["value"]["ownerThreadId"], "child");
        assert_eq!(child_action["value"]["version"], "child-version");
        let bulk = panel.submit_draft("continue with tests").unwrap();
        assert_eq!(bulk["type"], "declineApprovals");
        assert_eq!(
            bulk["value"]["approvals"],
            json!([{"approvalId":"same","version":"parent-version"}])
        );
        assert!(panel.submit_draft("duplicate").is_none());
        let ack = json!({"threadId":"parent","requestId":bulk["requestId"],"ok":true});
        assert!(
            matches!(panel.settle(&ack,true,Some("parent"),"continue with tests"),Settlement::Redirect(id) if bulk["requestId"] == id)
        );
    }

    #[test]
    fn bulk_success_never_sends_an_edited_draft_or_a_new_unreviewed_request() {
        for edit in [true, false] {
            let mut panel = Panel::default();
            let mut original = row("r", "v1");
            original["supportsFeedback"] = json!(false);
            panel.update("parent", &json!([original])).unwrap();
            let command = panel.submit_draft("go").unwrap();
            if edit {
                panel.draft_changed();
            } else {
                panel
                    .update("parent", &json!([row("extra", "v2")]))
                    .unwrap();
            }
            let ack = json!({"threadId":"parent","requestId":command["requestId"],"ok":true});
            assert!(matches!(
                panel.settle(&ack, true, Some("parent"), "go"),
                Settlement::Ignore
            ));
        }
    }

    #[test]
    fn feedback_is_one_decline_without_a_followup_chat_send() {
        let mut panel = Panel::default();
        panel.update("parent", &json!([row("r", "v1")])).unwrap();
        let command = panel.submit_draft("  try again  ").unwrap();
        assert_eq!(command["type"], "respondApproval");
        assert_eq!(command["value"]["decision"], "decline");
        assert_eq!(command["value"]["feedback"], "try again");
        let ack = json!({"threadId":"parent","approvalId":"r","requestId":command["requestId"],"ok":true});
        assert!(matches!(
            panel.settle(&ack, false, Some("parent"), "  try again  "),
            Settlement::Feedback
        ));
    }

    #[test]
    fn provider_text_renders_controls_as_highlighted_visible_runs() {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(Default::default(), |ui| {
            let job = safe_text(ui, "before\r\u{202e}after");
            assert!(!job.text.contains('\r'));
            assert!(!job.text.contains('\u{202e}'));
            assert!(job.text.contains("\\r"));
            assert!(job.text.starts_with("before") && job.text.ends_with("after"));
            assert!(
                job.sections
                    .iter()
                    .any(|section| section.format.background != egui::Color32::TRANSPARENT)
            );
        });
        out.textures_delta.clear();
    }

    #[test]
    fn a_pointer_press_cannot_authorize_a_revised_request_on_release() {
        fn position(shape: &egui::Shape) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.job.text == "Run once" => {
                    Some(shape.visual_bounding_rect().center())
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(position),
                _ => None,
            }
        }
        let ctx = egui::Context::default();
        let mut panel = Panel::default();
        panel.update("parent", &json!([row("r", "old")])).unwrap();
        let draw = |panel: &mut Panel, events| {
            let mut command = None;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    command = panel.show(ui, Some("parent"));
                },
            );
            out.textures_delta.clear();
            let target = out
                .shapes
                .iter()
                .find_map(|clipped| position(&clipped.shape));
            (target, command)
        };
        let (target, initial) = draw(&mut panel, vec![]);
        assert!(initial.is_none());
        let point = target.unwrap();
        let click = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(
            &mut panel,
            vec![egui::Event::PointerMoved(point), click(true)],
        );
        panel.update("parent", &json!([row("r", "new")])).unwrap();
        assert!(draw(&mut panel, vec![click(false)]).1.is_none());
        draw(&mut panel, vec![click(true)]);
        let accepted = draw(&mut panel, vec![click(false)]).1.unwrap();
        assert_eq!(accepted["value"]["decision"], "accept");
        assert_eq!(accepted["value"]["version"], "new");
    }
}
