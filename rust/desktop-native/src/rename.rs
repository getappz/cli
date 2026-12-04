use eframe::egui;
use serde_json::{Value, json};

pub struct Rename {
    thread: String,
    original: String,
    title: String,
    focus: bool,
    pending: Option<String>,
}
impl Rename {
    pub fn new(thread: &str, title: &str) -> Self {
        Self {
            thread: thread.into(),
            original: title.into(),
            title: title.into(),
            focus: true,
            pending: None,
        }
    }
    pub fn matches(&self, id: &str) -> bool {
        self.thread == id
    }
    pub fn acknowledged(&self, id: Option<&str>) -> bool {
        id.is_some() && self.pending.as_deref() == id
    }
    pub fn field(&mut self, ui: &mut egui::Ui) -> Option<Result<Option<Value>, &'static str>> {
        let escape = ui.input(|i| i.key_pressed(egui::Key::Escape));
        let field = ui.add_enabled(
            self.pending.is_none(),
            egui::TextEdit::singleline(&mut self.title).id_salt(("rename-thread", &self.thread)),
        );
        if self.focus {
            field.request_focus();
            self.focus = false;
            return None;
        }
        if self.pending.is_some() {
            return None;
        }
        if escape && (field.has_focus() || field.lost_focus()) {
            return Some(Ok(None));
        }
        if field.lost_focus() || (field.has_focus() && crate::submit_enter(ui)) {
            return Some(self.submit());
        }
        None
    }
    fn submit(&mut self) -> Result<Option<Value>, &'static str> {
        let title = self.title.trim();
        if title.is_empty() {
            return Err("Thread title cannot be empty.");
        }
        if title == self.original {
            return Ok(None);
        }
        let id = crate::new_thread::request_id();
        self.pending = Some(id.clone());
        Ok(Some(
            json!({"type":"renameThread","requestId":id,"value":{"threadId":self.thread,"original":self.original,"title":title}}),
        ))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trimmed_titles_keep_the_original_thread_and_correlated_request() {
        let mut r = Rename::new("thread", "Old");
        assert!(r.submit().unwrap().is_none());
        r.title = "  ".into();
        assert!(r.submit().is_err());
        r.title = "  New  ".into();
        let cmd = r.submit().unwrap().unwrap();
        assert_eq!(
            cmd["value"],
            json!({"threadId":"thread","original":"Old","title":"New"})
        );
        assert!(r.acknowledged(cmd["requestId"].as_str()));
        assert!(!r.acknowledged(Some("stale")));
    }
}
