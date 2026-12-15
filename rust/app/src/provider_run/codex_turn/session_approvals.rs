use super::Value;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct SessionApprovals(HashSet<(String, &'static str)>);

impl SessionApprovals {
    pub(super) fn insert(&mut self, params: &Value, kind: &'static str) {
        if let Some(thread) = native_thread(params) {
            self.0.insert((thread.to_owned(), kind));
        }
    }

    pub(super) fn contains(&self, params: &Value, kind: &str) -> bool {
        native_thread(params).is_some_and(|thread| {
            self.0
                .iter()
                .any(|(owner, allowed)| owner == thread && *allowed == kind)
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

fn native_thread(params: &Value) -> Option<&str> {
    params["threadId"]
        .as_str()
        .or_else(|| params["conversationId"].as_str())
        .filter(|thread| !thread.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_allowance_is_local_to_the_requesting_native_thread() {
        let mut approvals = SessionApprovals::default();
        approvals.insert(&json!({"threadId":"child"}), "command");
        assert!(approvals.contains(&json!({"threadId":"child","turnId":"next"}), "command"));
        for thread in ["root", "sibling", "grandchild"] {
            assert!(
                !approvals.contains(&json!({"threadId":thread}), "command"),
                "allowance leaked to {thread}"
            );
        }
        assert!(!approvals.contains(&json!({"threadId":"child"}), "file-change"));
        assert!(!approvals.contains(&json!({}), "command"));
        approvals.insert(&json!({"conversationId":"legacy-child"}), "file-change");
        assert!(approvals.contains(&json!({"threadId":"legacy-child"}), "file-change"));
        assert!(!approvals.contains(&json!({"conversationId":"root"}), "file-change"));
    }
}
