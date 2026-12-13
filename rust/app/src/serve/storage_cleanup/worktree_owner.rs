//! Node's worktree ownership and settlement chain, over thread shell rows.

use super::runtime_guards::thread_idle;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

fn id(thread: &Value) -> &str {
    thread["id"].as_str().unwrap_or_default()
}

fn parent(thread: &Value) -> &str {
    thread["lineage"]["parentThreadId"]
        .as_str()
        .unwrap_or_default()
}

fn subagent(thread: &Value) -> bool {
    thread["lineage"]["relationshipToParent"] == "subagent"
}

/// Only a complete subagent or side chat chain within this worktree shares ownership.
pub(super) fn owner<'a>(threads: &[&'a Value]) -> Option<&'a Value> {
    if let [only] = threads {
        return Some(*only);
    }
    let by_id: HashMap<&str, &Value> = threads.iter().map(|t| (id(t), *t)).collect();
    let mut tops = threads.iter().filter(|t| !by_id.contains_key(parent(t)));
    let owner = *tops.next()?;
    if tops.next().is_some() {
        return None;
    }
    for &thread in threads {
        let mut current = thread;
        let mut seen = HashSet::new();
        while id(current) != id(owner) {
            if !seen.insert(id(current))
                || (!subagent(current) && current["lineage"]["sideChat"] != true)
                || current["lineage"]["rootThreadId"] != owner["lineage"]["rootThreadId"]
            {
                return None;
            }
            current = by_id.get(parent(current))?;
        }
    }
    Some(owner)
}

/// From a thread up to the settled ancestor that settles it; empty when nothing does.
pub(super) fn settlement_chain<'a>(
    thread: &'a Value,
    by_id: &HashMap<&str, &'a Value>,
    now_ms: i64,
    auto_resume: bool,
    snooze_limited: bool,
) -> Vec<&'a Value> {
    let mut chain = vec![thread];
    let mut current = thread;
    while current["settledAt"].is_null() {
        if !subagent(current)
            || current["settledOverride"] == "active"
            || !current["pinnedAt"].is_null()
        {
            return Vec::new();
        }
        let Some(&next) = by_id.get(parent(current)) else {
            return Vec::new();
        };
        if chain.iter().any(|member| id(member) == id(next))
            || next["projectId"] != thread["projectId"]
            || next["lineage"]["rootThreadId"] != thread["lineage"]["rootThreadId"]
            || !thread_idle(next, now_ms, auto_resume, snooze_limited)
        {
            return Vec::new();
        }
        chain.push(next);
        current = next;
    }
    chain
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn thread(id: &str, parent: Option<&str>, relation: &str, extra: Value) -> Value {
        let mut thread = json!({
            "id": id, "projectId": "p", "status": "completed", "activeRunId": null,
            "pendingRuntimeRequest": null, "settledAt": null,
            "lineage": {"rootThreadId": "a", "parentThreadId": parent, "relationshipToParent": relation},
        });
        for (key, value) in extra.as_object().unwrap() {
            thread[key] = value.clone();
        }
        thread
    }

    #[test]
    fn only_a_complete_subagent_or_side_chat_chain_shares_a_worktree() {
        let top = thread("a", None, "root", json!({}));
        let sub = thread("b", Some("a"), "subagent", json!({}));
        let deep = thread("c", Some("b"), "subagent", json!({}));
        let owns = |threads: &[&Value]| owner(threads).map(|t| id(t).to_owned());
        assert_eq!(owns(&[&sub]).as_deref(), Some("b"));
        assert_eq!(owns(&[&deep, &top, &sub]).as_deref(), Some("a"));
        // A missing middle link leaves two tops.
        assert_eq!(owns(&[&top, &deep]), None);
        let fork = thread("d", Some("a"), "fork", json!({}));
        assert_eq!(owns(&[&top, &fork]), None);
        let mut side = fork.clone();
        side["lineage"]["sideChat"] = json!(true);
        assert_eq!(owns(&[&top, &side]).as_deref(), Some("a"));
        let mut foreign = sub.clone();
        foreign["lineage"]["rootThreadId"] = json!("other");
        assert_eq!(owns(&[&top, &foreign]), None);
    }

    #[test]
    fn a_subagent_is_settled_by_an_idle_settled_ancestor() {
        let settled = json!({"settledAt": "2026-12-01T00:00:00.000Z"});
        let top = thread("a", None, "root", settled);
        let sub = thread("b", Some("a"), "subagent", json!({}));
        let chain = |thread: &Value, parent: &Value| {
            let by_id = HashMap::from([("a", parent)]);
            settlement_chain(thread, &by_id, 0, false, false).len()
        };
        assert_eq!(chain(&sub, &top), 2);
        assert_eq!(chain(&top, &top), 1);
        for (key, value) in [
            ("settledOverride", json!("active")),
            ("pinnedAt", json!("2026-12-01T00:00:00.000Z")),
        ] {
            let mut held = sub.clone();
            held[key] = value;
            assert_eq!(chain(&held, &top), 0);
        }
        let mut busy = top.clone();
        busy["status"] = json!("running");
        assert_eq!(chain(&sub, &busy), 0);
        let mut moved = top.clone();
        moved["projectId"] = json!("q");
        assert_eq!(chain(&sub, &moved), 0);
        assert_eq!(chain(&sub, &thread("a", None, "root", json!({}))), 0);
    }
}
