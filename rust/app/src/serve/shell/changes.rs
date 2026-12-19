//! What a shell subscriber gets after its first snapshot. Mirrors the deltas of Node's `ShellStream`.
use super::{Value, json};
use std::collections::{HashMap, HashSet};

fn rows<'a>(snapshot: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    snapshot[key].as_array()
}

fn ids(rows: &[Value]) -> impl Iterator<Item = Option<&str>> {
    rows.iter().map(|row| row["id"].as_str())
}

/// The items that take a client from `before` to `after`, both untrimmed; `held` and `sent` are
/// the same two snapshots as this subscriber's trims leave them. `None` asks for a whole snapshot.
///
/// A client drops an item whose sequence is not above its cursor, so each gets its own, ending at
/// the new snapshot's. Like Node, an update goes out for a row the trims would omit: clients read
/// those rows elsewhere and only hear of changes here.
pub(in crate::serve) fn changes(
    before: &Value,
    after: &Value,
    held: &Value,
    sent: &Value,
) -> Option<Vec<Value>> {
    let from = before["snapshotSequence"].as_i64()?;
    let to = after["snapshotSequence"].as_i64()?;
    let (old_projects, projects) = (rows(before, "projects")?, rows(after, "projects")?);
    if to <= from || !ids(old_projects).eq(ids(projects)) {
        return None;
    }
    let mut items: Vec<Value> = old_projects
        .iter()
        .zip(projects)
        .filter(|(old, new)| old != new)
        .map(|(_, project)| json!({"kind":"project.updated","project":project}))
        .collect();

    let held: HashSet<_> = ids(rows(held, "threads")?).collect();
    let entered: HashSet<_> = ids(rows(sent, "threads")?)
        .filter(|id| !held.contains(id))
        .collect();
    let mut old: HashMap<_, _> = rows(before, "threads")?
        .iter()
        .map(|thread| (thread["id"].as_str(), thread))
        .collect();
    for thread in rows(after, "threads")? {
        let id = thread["id"].as_str();
        if old.remove(&id) != Some(thread) || entered.contains(&id) {
            items.push(updated(thread));
        }
    }
    // Clients compare a removal's sequence with other reads, so it must not be below the real one.
    // Only the last item is sure to be, which leaves room for a single removal.
    let mut removed = old.into_keys();
    if let Some(id) = removed.next() {
        items.push(json!({"kind":"thread.removed","location":"active","threadId":id?}));
    }
    if removed.next().is_some() {
        return None;
    }
    if items.is_empty() {
        // Nothing to show, but a client's pending command may be waiting for the cursor.
        items.push(updated(rows(sent, "threads")?.first()?));
    }
    let first = to - i64::try_from(items.len()).ok()? + 1;
    if first <= from {
        return None;
    }
    for (item, sequence) in items.iter_mut().zip(first..) {
        item["sequence"] = sequence.into();
    }
    Some(items)
}

fn updated(thread: &Value) -> Value {
    json!({"kind":"thread.updated","location":"active","thread":thread})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(sequence: i64, threads: &[(&str, &str)]) -> Value {
        let threads: Vec<_> = threads
            .iter()
            .map(|(id, title)| json!({"id":id,"title":title}))
            .collect();
        json!({"snapshotSequence":sequence,"projects":[{"id":"p","title":"P"}],"threads":threads})
    }

    /// `applyShellStreamEvents` in the client's shellReducer.ts.
    fn apply(client: &mut Value, items: &[Value]) {
        for item in items {
            assert!(item["sequence"].as_i64() > client["snapshotSequence"].as_i64());
            client["snapshotSequence"] = item["sequence"].clone();
            let (list, row) = match item["kind"].as_str().unwrap() {
                "project.updated" => ("projects", &item["project"]),
                _ => ("threads", &item["thread"]),
            };
            let list = client[list].as_array_mut().unwrap();
            if item["kind"] == "thread.removed" {
                list.retain(|held| held["id"] != item["threadId"]);
            } else if let Some(held) = list.iter_mut().find(|held| held["id"] == row["id"]) {
                *held = row.clone();
            } else {
                list.push(row.clone());
            }
        }
    }

    fn same(before: &Value, after: &Value) -> Option<Vec<Value>> {
        changes(before, after, before, after)
    }

    #[test]
    fn applying_the_items_gives_the_new_snapshot() {
        let before = snapshot(10, &[("a", "A"), ("b", "B"), ("c", "C")]);
        let mut after = snapshot(20, &[("a", "A2"), ("c", "C"), ("d", "D")]);
        after["projects"][0]["title"] = "P2".into();
        let items = same(&before, &after).unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[3]["kind"], "thread.removed");
        assert_eq!(items[3]["sequence"], 20);
        let mut client = before;
        apply(&mut client, &items);
        let sorted = |value: &Value| {
            let mut value = value.clone();
            let threads = value["threads"].as_array_mut().unwrap();
            threads.sort_by_key(|thread| thread["id"].to_string());
            value
        };
        assert_eq!(sorted(&client), sorted(&after));
    }

    #[test]
    fn a_change_to_a_trimmed_row_is_still_announced() {
        let (before, after) = (
            snapshot(1, &[("a", "A"), ("child", "idle")]),
            snapshot(2, &[("a", "A"), ("child", "renamed")]),
        );
        let items = changes(
            &before,
            &after,
            &snapshot(1, &[("a", "A")]),
            &snapshot(2, &[("a", "A")]),
        )
        .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["thread"]["title"], "renamed");
    }

    #[test]
    fn a_row_the_trims_start_keeping_is_sent_unchanged() {
        let full = |sequence| snapshot(sequence, &[("a", "A"), ("child", "C")]);
        let items = changes(&full(1), &full(2), &snapshot(1, &[("a", "A")]), &full(2)).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["thread"]["id"], "child");
    }

    #[test]
    fn an_event_that_changes_no_row_still_moves_the_cursor() {
        let mut client = snapshot(5, &[("a", "A")]);
        let after = snapshot(9, &[("a", "A")]);
        let items = same(&client, &after).unwrap();
        assert_eq!(items.len(), 1);
        apply(&mut client, &items);
        assert_eq!(client, after);
    }

    #[test]
    fn changes_the_sequences_cannot_carry_need_a_snapshot() {
        let before = snapshot(5, &[("a", "A"), ("b", "B"), ("c", "C")]);
        // A write without an event, more changes than events, a rewind, and two removals.
        assert!(
            same(
                &before,
                &snapshot(5, &[("a", "A2"), ("b", "B"), ("c", "C")])
            )
            .is_none()
        );
        assert!(
            same(
                &before,
                &snapshot(6, &[("a", "A2"), ("b", "B2"), ("c", "C")])
            )
            .is_none()
        );
        assert!(same(&before, &snapshot(4, &[("a", "A"), ("b", "B"), ("c", "C")])).is_none());
        assert!(same(&before, &snapshot(99, &[("a", "A")])).is_none());
        let mut projects = snapshot(99, &[("a", "A"), ("b", "B"), ("c", "C")]);
        projects["projects"] = json!([]);
        assert!(same(&before, &projects).is_none());
        assert!(same(&snapshot(1, &[]), &snapshot(2, &[])).is_none());
    }
}
