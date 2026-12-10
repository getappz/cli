use super::{Value, json};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Default)]
pub(in crate::serve) struct Encoding {
    pub compact_turn_items: bool,
    pub dedupe_bodies: bool,
    pub compact_ids: bool,
}

impl Encoding {
    pub fn snapshot(self, snapshot: &mut Value) {
        let bounded = snapshot.get("historyCursor").is_some();
        let projection = &mut snapshot["projection"];
        let thread = projection["thread"]["id"].clone();
        if self.dedupe_bodies {
            dedupe_snapshot(projection, &thread);
        }
        if bounded && self.compact_turn_items {
            let local = projection["visibleTurnItems"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| is_local(row, &thread));
            let turn_items = projection["turnItems"].as_array().unwrap();
            let mut omitted = 0;
            for row in local {
                if turn_items.get(omitted) != row.get("item") {
                    return self.ids(snapshot, bounded);
                }
                omitted += 1;
            }
            if omitted > 0 {
                projection["turnItems"]
                    .as_array_mut()
                    .unwrap()
                    .drain(..omitted);
                snapshot["turnItemsOmitLocalVisible"] = true.into();
            }
        }
        self.ids(snapshot, bounded);
    }

    fn ids(self, snapshot: &mut Value, bounded: bool) {
        if bounded && self.compact_ids {
            id_table(snapshot, Some("projection"));
        }
    }
}

pub(super) fn id_table(response: &mut Value, container: Option<&str>) {
    fn reference(value: &mut Value, index: &mut HashMap<Value, usize>, ids: &mut Vec<Value>) {
        if value.is_string() || value.is_number() {
            let position = index.entry(value.clone()).or_insert_with(|| {
                ids.push(value.take());
                ids.len() - 1
            });
            *value = json!(*position);
        }
    }

    fn record(value: &mut Value, index: &mut HashMap<Value, usize>, ids: &mut Vec<Value>) {
        if let Some(fields) = value.as_object_mut() {
            for (key, value) in fields {
                if key == "id" || key.ends_with("Id") {
                    reference(value, index, ids);
                } else if key.ends_with("Ids") {
                    if let Some(values) = value.as_array_mut() {
                        for value in values {
                            reference(value, index, ids);
                        }
                    }
                } else if key == "item" {
                    record(value, index, ids);
                }
            }
        }
    }

    let target = match container {
        Some(key) => &mut response[key],
        None => &mut *response,
    };
    let mut index = HashMap::new();
    let mut ids = Vec::new();
    if let Some(fields) = target.as_object_mut() {
        for value in fields.values_mut() {
            if let Some(records) = value.as_array_mut() {
                for value in records {
                    record(value, &mut index, &mut ids);
                }
            } else {
                record(value, &mut index, &mut ids);
            }
        }
    }
    response["ids"] = ids.into();
}

const COLLECTIONS: [&str; 3] = ["messages", "checkpoints", "subagents"];
const BODY_FIELDS: [&[(&str, &str)]; 3] = [
    &[("text", "textOmitted")],
    &[("files", "filesOmitted")],
    &[("prompt", "promptOmitted"), ("result", "resultOmitted")],
];

fn source(item: &Value) -> Option<(usize, &str)> {
    let (collection, key) = match item["type"].as_str()? {
        "user_message" | "assistant_message" => (0, "messageId"),
        "checkpoint" => (1, "checkpointId"),
        "subagent" => (2, "subagentId"),
        _ => return None,
    };
    Some((collection, item[key].as_str()?))
}

fn dedupe(item: &mut Value, collection: usize, previous: &Value) {
    for &(body, marker) in BODY_FIELDS[collection] {
        let blank = match body {
            "files" => json!([]),
            "result" => Value::Null,
            _ => "".into(),
        };
        if let Some(current) = item.get(body)
            && current != &blank
            && previous.get(body) == Some(current)
        {
            item[body] = blank;
            item[marker] = true.into();
        }
    }
}

fn is_local(row: &Value, thread: &Value) -> bool {
    row["visibility"] == "local" || &row["sourceThreadId"] == thread
}

fn dedupe_snapshot(projection: &mut Value, thread: &Value) {
    let fields = projection.as_object_mut().unwrap();
    let mut items = fields.remove("turnItems").unwrap();
    let mut visible = fields.remove("visibleTurnItems").unwrap();
    let records = COLLECTIONS.map(|key| {
        fields[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|value| Some((value["id"].as_str()?, value)))
            .collect::<HashMap<_, _>>()
    });
    for item in items.as_array_mut().into_iter().flatten().chain(
        visible
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter(|row| is_local(row, thread))
            .map(|row| &mut row["item"]),
    ) {
        if let Some((collection, id)) = source(item)
            && let Some(previous) = records[collection].get(id)
        {
            dedupe(item, collection, previous);
        }
    }
    fields.insert("turnItems".into(), items);
    fields.insert("visibleTurnItems".into(), visible);
}

#[derive(Default)]
pub(in crate::serve) struct BodyDeduper {
    records: [VecDeque<(String, Value)>; 3],
}

impl BodyDeduper {
    fn remember(&mut self, collection: usize, payload: &Value) {
        let Some(id) = payload["id"].as_str() else {
            return;
        };
        let records = &mut self.records[collection];
        records.retain(|(previous, _)| previous != id);
        let fields = BODY_FIELDS[collection]
            .iter()
            .filter_map(|&(body, _)| Some((body.to_owned(), payload.get(body)?.clone())))
            .collect();
        records.push_back((id.to_owned(), Value::Object(fields)));
        if records.len() > 32 {
            records.pop_front();
        }
    }

    fn previous(&self, collection: usize, id: &str) -> Option<&Value> {
        self.records[collection]
            .iter()
            .find(|(previous, _)| previous == id)
            .map(|(_, value)| value)
    }

    pub fn apply(&mut self, item: &mut Value) {
        if item["kind"] == "snapshot" {
            *self = Self::default();
            for (collection, key) in COLLECTIONS.into_iter().enumerate() {
                for record in item["projection"][key].as_array().into_iter().flatten() {
                    self.remember(collection, record);
                }
            }
            return;
        }

        let event = &mut item["event"];
        let collection = match event["type"].as_str() {
            Some("message.updated") => 0,
            Some("checkpoint.captured") => 1,
            Some("subagent.updated") => 2,
            Some("turn-item.updated") => {
                let payload = &mut event["payload"];
                if let Some((collection, id)) = source(payload)
                    && let Some(previous) = self.previous(collection, id)
                {
                    dedupe(payload, collection, previous);
                }
                return;
            }
            _ => return,
        };
        let payload = &mut event["payload"];
        if collection == 2 {
            let previous = payload["id"]
                .as_str()
                .and_then(|id| self.previous(collection, id))
                .cloned();
            self.remember(collection, payload);
            if let Some(previous) = previous {
                dedupe(payload, collection, &previous);
            }
        } else {
            self.remember(collection, payload);
        }
    }
}
