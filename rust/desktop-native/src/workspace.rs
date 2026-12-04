use crate::composer_drafts::{Drafts, Target};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Deserialize)]
struct Project {
    id: String,
    title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    id: String,
    project_id: String,
    title: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Directory {
    projects: Vec<Project>,
    threads: Vec<Thread>,
    selected_thread_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendResult {
    pub thread_id: String,
    pub request_id: String,
    pub ok: bool,
    pub error: Option<String>,
}

struct PendingSend {
    target: Target,
    id: String,
    draft_edited: bool,
}

#[derive(Default)]
pub struct Browser {
    pub sidebar: crate::sidebar::Sidebar,
    selected_thread_id: Option<String>,
    pub projects: Vec<(String, String)>,
    threads_by_project: HashMap<String, Vec<(String, String)>>,
    last_selected: Option<String>,
    pub pending: Option<String>,
    pub drafts: Drafts,
    target: Option<Target>,
    sends: HashMap<String, PendingSend>,
    send_sequence: u64,
}

impl Browser {
    pub fn selected(&self) -> Option<&str> {
        self.selected_thread_id.as_deref()
    }

    pub fn can_interact(&self) -> bool {
        self.pending.is_none() && self.selected().is_some()
    }

    pub fn is_sending(&self) -> bool {
        self.selected()
            .is_some_and(|id| self.sends.contains_key(id))
    }

    pub fn begin_send(&mut self) -> Option<String> {
        if !self.can_interact() || self.is_sending() {
            return None;
        }
        let thread_id = self.selected_thread_id.as_ref()?;
        self.send_sequence += 1;
        let id = self.send_sequence.to_string();
        self.sends.insert(
            thread_id.clone(),
            PendingSend {
                target: self.target.clone()?,
                id: id.clone(),
                draft_edited: false,
            },
        );
        Some(id)
    }

    fn save_text(&self, text: &str) {
        if let Some(key) = &self.target {
            self.drafts.put(
                key.clone(),
                (!text.is_empty()).then(|| Value::String(text.into())),
            );
        }
    }

    pub fn draft_edited(&mut self, text: &str) {
        self.save_text(text);
        if let Some(send) = self
            .selected_thread_id
            .as_ref()
            .and_then(|id| self.sends.get_mut(id))
        {
            send.draft_edited = true;
        }
    }

    pub fn finish_send(&mut self, thread_id: &str, id: &str, ok: bool, draft: &mut String) -> bool {
        let Some(pending) = self.sends.get(thread_id) else {
            return false;
        };
        if pending.id != id {
            return false;
        }
        if ok && !pending.draft_edited {
            self.drafts.put(pending.target.clone(), None);
            self.drafts.checkpoint();
            if self.target.as_ref() == Some(&pending.target) {
                draft.clear();
            }
        }
        self.sends.remove(thread_id);
        true
    }

    pub fn disconnect(&mut self) -> bool {
        self.sidebar = Default::default();
        let unconfirmed = !self.sends.is_empty();
        self.sends.clear();
        unconfirmed
    }

    pub fn restore_candidate(&self, next: &Directory) -> Option<String> {
        self.last_selected
            .as_ref()
            .filter(|id| next.threads.iter().any(|thread| &thread.id == *id))
            .cloned()
    }

    pub fn update(&mut self, next: Directory, draft: &mut String) -> bool {
        let target = next.selected_thread_id.as_ref().and_then(|id| {
            let thread = next.threads.iter().find(|thread| &thread.id == id)?;
            Some(Target::Thread {
                project: thread.project_id.clone(),
                thread: id.clone(),
            })
        });
        let changed = self.target != target;
        if changed {
            self.save_text(draft);
            *draft = target
                .as_ref()
                .and_then(|key| self.drafts.get(key))
                .and_then(|value| match value {
                    Value::String(text) => Some(text),
                    _ => None,
                })
                .unwrap_or_default();
            self.target = target;
        }
        if self.pending == next.selected_thread_id {
            self.pending = None;
        }
        self.last_selected = next
            .selected_thread_id
            .clone()
            .or_else(|| self.restore_candidate(&next));
        self.selected_thread_id = next.selected_thread_id;
        self.projects = next.projects.into_iter().map(|p| (p.id, p.title)).collect();
        self.threads_by_project.clear();
        for thread in next.threads {
            self.threads_by_project
                .entry(thread.project_id)
                .or_default()
                .push((thread.id, thread.title));
        }
        changed
    }

    pub fn title_path(&self, thread: &str) -> Option<(&str, &str)> {
        let Target::Thread { project, .. } = self.target.as_ref()? else {
            return None;
        };
        let name = &self.projects.iter().find(|(id, _)| id == project)?.1;
        let title = &self
            .project_threads(project)
            .iter()
            .find(|(id, _)| id == thread)?
            .1;
        Some((name, title))
    }

    pub fn project_threads(&self, project: &str) -> &[(String, String)] {
        self.threads_by_project
            .get(project)
            .map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn archive_retains_an_unsent_draft_even_when_the_thread_leaves_the_directory() {
        let mut browser = Browser::default();
        let mut draft = String::new();
        browser.update(directory(Some("a")), &mut draft);
        draft = "unfinished".into();
        let mut archived = directory(None);
        archived.threads.retain(|t| t.id != "a");
        browser.update(archived, &mut draft);
        assert!(draft.is_empty());
        browser.update(directory(Some("b")), &mut draft);
        assert!(draft.is_empty());
        browser.update(directory(Some("a")), &mut draft);
        assert_eq!(draft, "unfinished");
    }

    fn directory(active: Option<&str>) -> Directory {
        serde_json::from_value(json!({
            "projects": [{"id":"p","title":"Work"}],
            "threads": [
                {"id":"a","title":"First","projectId":"p"},
                {"id":"b","title":"Second","projectId":"p"}
            ],
            "selectedThreadId": active
        }))
        .unwrap()
    }

    #[test]
    fn switch_keeps_each_draft_with_its_thread() {
        let mut browser = Browser::default();
        let mut draft = String::new();
        assert!(browser.update(directory(Some("a")), &mut draft));
        draft.push_str("first draft");
        assert!(!browser.update(directory(Some("a")), &mut draft));
        assert!(browser.update(directory(Some("b")), &mut draft));
        assert!(draft.is_empty());
        draft.push_str("second draft");
        assert!(browser.update(directory(None), &mut draft));
        assert!(draft.is_empty());
        assert!(browser.update(directory(Some("a")), &mut draft));
        assert_eq!(draft, "first draft");
        assert!(browser.update(directory(Some("b")), &mut draft));
        assert_eq!(draft, "second draft");
    }

    #[test]
    fn pending_switch_survives_an_older_workspace_update() {
        let mut browser = Browser::default();
        let mut draft = String::new();
        browser.update(directory(Some("a")), &mut draft);
        browser.pending = Some("b".into());
        assert!(!browser.can_interact());
        browser.update(directory(Some("a")), &mut draft);
        assert!(!browser.can_interact());
        browser.update(directory(Some("b")), &mut draft);
        assert!(browser.can_interact());
        browser.update(directory(None), &mut draft);
        assert!(!browser.can_interact());
    }

    #[test]
    fn reconnect_only_restores_an_existing_thread_and_its_unsent_draft() {
        let mut browser = Browser::default();
        let mut draft = String::new();
        browser.update(directory(Some("a")), &mut draft);
        draft.push_str("unfinished");
        browser.pending = Some("b".into());
        let fresh = directory(None);
        assert_eq!(browser.restore_candidate(&fresh).as_deref(), Some("a"));
        browser.update(fresh, &mut draft);
        assert!(draft.is_empty());
        browser.update(directory(Some("a")), &mut draft);
        assert_eq!(draft, "unfinished");
        let mut archived = directory(None);
        archived.threads.retain(|thread| thread.id != "a");
        assert_eq!(browser.restore_candidate(&archived), None);
        assert_eq!(Browser::default().restore_candidate(&directory(None)), None);
    }

    #[test]
    fn inactive_thread_acknowledgement_only_clears_its_matching_draft() {
        let mut browser = Browser::default();
        let mut draft = String::new();
        browser.update(directory(Some("a")), &mut draft);
        draft.push_str("message a");
        let a = browser.begin_send().unwrap();
        assert_eq!(browser.begin_send(), None);
        browser.update(directory(Some("b")), &mut draft);
        draft.push_str("message b");
        let b = browser.begin_send().unwrap();
        assert!(!browser.finish_send("b", &a, true, &mut draft));
        assert!(browser.finish_send("a", &a, true, &mut draft));
        assert_eq!(draft, "message b");
        assert!(browser.finish_send("b", &b, false, &mut draft));
        assert_eq!(draft, "message b");
        browser.update(directory(Some("a")), &mut draft);
        assert!(draft.is_empty());
        browser.update(directory(Some("b")), &mut draft);
        assert_eq!(draft, "message b");
    }

    #[test]
    fn edits_and_unconfirmed_sends_survive_acknowledgement_and_disconnect() {
        let mut browser = Browser::default();
        let mut draft = String::new();
        browser.update(directory(Some("a")), &mut draft);
        draft.push_str("first");
        let first = browser.begin_send().unwrap();
        draft.push_str(" revised");
        browser.draft_edited(&draft);
        assert!(browser.finish_send("a", &first, true, &mut draft));
        assert_eq!(draft, "first revised");
        let second = browser.begin_send().unwrap();
        assert!(browser.disconnect());
        assert_eq!(draft, "first revised");
        assert!(!browser.is_sending());
        let third = browser.begin_send().unwrap();
        assert_ne!(second, third);
        assert!(!browser.finish_send("a", &second, true, &mut draft));
        assert!(browser.finish_send("a", &third, true, &mut draft));
        assert!(draft.is_empty());
    }
}
