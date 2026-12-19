//! `tool_search`, `tool_call` and deferred listing, as Node's `McpToolExposure`.

use serde_json::{Value, json};
use std::{collections::HashSet, sync::Mutex};

pub(super) const SEARCH: &str = "tool_search";
pub(super) const CALL: &str = "tool_call";
const SEARCH_DESCRIPTION: &str = "Find T3 Code tools you do not have yet. If tool_call is available, pass it the returned tool's name and your arguments. Otherwise search loads the tools so you can call them by name. Search by name or purpose: threads (t3_thread_*), projects (t3_project_*), worktrees, preview_* browser, device_*, html_preview/html_render, schedule_task, pull requests and guides, attachments, request_secret, environment links. Exact names work too.";
const CALL_DESCRIPTION: &str =
    "Invoke any T3 Code MCP tool by exact name (find schemas with tool_search first).";
const MAX_RESULTS: usize = 10;
/// Antigravity caps inline MCP results near 10 KB, so schemas stay under this.
const MAX_PROXY_SCHEMA_BYTES: usize = 8_000;
/// Ended sessions are never reported here, so only the newest are kept.
const MAX_SESSIONS: usize = 256;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Deferred,
    Proxy,
}

impl Mode {
    pub(super) fn parse(header: Option<&str>) -> Option<Self> {
        match header {
            Some("deferred") => Some(Self::Deferred),
            Some("deferred-proxy") => Some(Self::Proxy),
            _ => None,
        }
    }
}

/// The tools each provider session has searched up, oldest session first.
#[derive(Default)]
pub(crate) struct Loaded(Mutex<Vec<(String, HashSet<String>)>>);

impl Loaded {
    fn load(&self, session: &str, names: Vec<String>) {
        let Ok(mut sessions) = self.0.lock() else {
            return;
        };
        let mut entry = match sessions.iter().position(|(id, _)| id == session) {
            Some(at) => sessions.remove(at),
            None => (session.to_owned(), HashSet::new()),
        };
        entry.1.extend(names);
        sessions.push(entry);
        let excess = sessions.len().saturating_sub(MAX_SESSIONS);
        sessions.drain(..excess);
    }

    pub(super) fn is_listed(&self, session: &str, tool: &str, mode: Mode) -> bool {
        let direct = matches!(
            tool,
            "orchestrator_capabilities" | "delegate_task" | "task_status" | SEARCH
        );
        match mode {
            Mode::Proxy => direct || tool == CALL,
            Mode::Deferred => {
                direct
                    || self.0.lock().is_ok_and(|sessions| {
                        sessions
                            .iter()
                            .any(|(id, names)| id == session && names.contains(tool))
                    })
            }
        }
    }
}

/// The two tools as `tools/list` shows them.
pub(super) fn listings() -> [Value; 2] {
    [
        json!({"name":SEARCH,"description":SEARCH_DESCRIPTION,"inputSchema":{
            "type":"object",
            "properties":{"query":{"type":"string","maxLength":500}},
            "required":["query"],
        }}),
        json!({"name":CALL,"description":CALL_DESCRIPTION,"inputSchema":{
            "type":"object",
            "properties":{
                "name":{"type":"string","description":"Exact T3 MCP tool name."},
                "arguments":{"type":"object","description":"Arguments object for that tool."},
            },
            "required":["name"],
        }}),
    ]
}

/// The call `tool_call` stands for, or the message that refuses it.
pub(super) fn unwrap(params: &Value) -> Result<Value, String> {
    let record = &params["arguments"];
    let name = record["name"].as_str().unwrap_or("").trim();
    if name.is_empty() {
        return Err("name is required.".into());
    }
    if name == CALL || name == SEARCH {
        return Err(format!("Cannot invoke '{name}' via tool_call."));
    }
    let arguments = match record.get("arguments") {
        None => json!({}),
        Some(value) if value.is_object() => value.clone(),
        Some(_) => return Err("arguments must be a JSON object.".into()),
    };
    Ok(json!({"name":name,"arguments":arguments}))
}

/// `tools` is what this caller would list without deferring.
pub(super) fn search(
    loaded: &Loaded,
    session: &str,
    mode: Option<Mode>,
    query: &str,
    tools: &[Value],
) -> Value {
    let query = query.to_lowercase();
    let mut terms: Vec<&str> = query
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
        .filter(|term| !term.is_empty())
        .collect();
    let explicit_term_count = terms.len();
    let proxy = mode == Some(Mode::Proxy);
    if proxy
        && terms
            .iter()
            .any(|term| matches!(*term, "remind" | "reminder" | "reminders"))
    {
        terms.push("schedule_task");
    }
    let mut found: Vec<_> = tools
        .iter()
        .filter_map(|tool| {
            let name = tool["name"].as_str()?.to_lowercase();
            let description = tool["description"].as_str()?.to_lowercase();
            let parameters = tool["inputSchema"]["properties"]
                .as_object()
                .into_iter()
                .flatten()
                .flat_map(|(name, property)| {
                    [
                        name.as_str(),
                        property["description"].as_str().unwrap_or_default(),
                    ]
                })
                .collect::<Vec<_>>()
                .join("\n")
                .to_lowercase();
            let exact = terms[..explicit_term_count].contains(&name.as_str());
            let score: u32 = terms
                .iter()
                .map(|term| {
                    if *term == name {
                        100
                    } else if name.contains(term) {
                        3
                    } else {
                        u32::from(description.contains(term))
                    }
                })
                .sum();
            let parameter_matches = terms
                .iter()
                .filter(|term| parameters.contains(**term))
                .count();
            (score > 0 || parameter_matches > 0)
                .then_some(((exact, score, parameter_matches), tool))
        })
        .collect();
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    found.truncate(MAX_RESULTS);
    let compact = |tool: &Value| json!({"name":tool["name"],"description":tool["description"]});
    if !proxy {
        if !found.is_empty() {
            let names = found
                .iter()
                .filter_map(|(_, tool)| tool["name"].as_str().map(str::to_owned));
            loaded.load(session, names.collect());
        }
        return json!({"tools":found.iter().map(|(_, tool)| compact(tool)).collect::<Vec<_>>()});
    }
    let mut results: Vec<Value> = Vec::new();
    let fits = |results: &mut Vec<Value>, entry: Value| {
        results.push(entry);
        let fits = json!({"tools":results}).to_string().len() <= MAX_PROXY_SCHEMA_BYTES;
        if !fits {
            results.pop();
        }
        fits
    };
    for (_, tool) in found {
        let mut full = compact(tool);
        full["inputSchema"] = tool["inputSchema"].clone();
        if fits(&mut results, full) || fits(&mut results, compact(tool)) {
            continue;
        }
        if results.is_empty() {
            let description: String = tool["description"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect();
            results.push(json!({"name":tool["name"],
                "description":format!("{description} (Truncated: exceeds response budget.)")}));
        }
        break;
    }
    json!({"tools":results})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, description: &str, schema: Value) -> Value {
        json!({"name":name,"description":description,"inputSchema":schema})
    }
    fn names(result: &Value) -> Vec<&str> {
        result["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect()
    }

    #[test]
    fn search_ranks_and_loads_what_it_found() {
        let tools = [
            tool("t3_thread_read", "Read a thread.", json!({})),
            tool("t3_thread_send", "Send a message to a thread.", json!({})),
            tool("t3_queue", "Queued messages.", json!({})),
            tool(
                "t3_thread_search",
                "Find threads.",
                json!({"properties":{"cursor":{"description":"Resume pagination here."}}}),
            ),
        ];
        let loaded = Loaded::default();
        assert!(!loaded.is_listed("s", "t3_queue", Mode::Deferred));
        let result = search(
            &loaded,
            "s",
            Some(Mode::Deferred),
            "t3_thread_send message",
            &tools,
        );
        assert_eq!(names(&result), ["t3_thread_send", "t3_queue"]);
        assert!(result["tools"][0].get("inputSchema").is_none());
        assert!(loaded.is_listed("s", "t3_queue", Mode::Deferred));
        assert!(!loaded.is_listed("other", "t3_queue", Mode::Deferred));
        assert!(!loaded.is_listed("s", "t3_queue", Mode::Proxy));
        assert!(loaded.is_listed("s", CALL, Mode::Proxy));
        assert!(!loaded.is_listed("s", CALL, Mode::Deferred));

        for query in ["cursor", "pagination"] {
            let result = search(&loaded, "s", Some(Mode::Deferred), query, &tools);
            assert_eq!(names(&result), ["t3_thread_search"]);
        }
        let result = search(
            &loaded,
            "s",
            Some(Mode::Deferred),
            "t3_queue thread cursor",
            &tools,
        );
        assert_eq!(names(&result)[..2], ["t3_queue", "t3_thread_search"]);
        assert!(loaded.is_listed("s", "t3_thread_search", Mode::Deferred));
    }

    #[test]
    fn a_proxy_search_carries_schemas_within_the_budget() {
        let large = json!({"text":"x".repeat(7_900)});
        let tools = [
            tool("schedule_task", "Later.", json!({"type":"object"})),
            tool("big_later", "Later.", large),
        ];
        let loaded = Loaded::default();
        let result = search(&loaded, "s", Some(Mode::Proxy), "remind later", &tools);
        assert_eq!(names(&result), ["schedule_task", "big_later"]);
        assert_eq!(result["tools"][0]["inputSchema"], json!({"type":"object"}));
        assert!(result["tools"][1].get("inputSchema").is_none());
        assert!(!loaded.is_listed("s", "schedule_task", Mode::Deferred));

        let result = search(&loaded, "s", Some(Mode::Proxy), "big_later remind", &tools);
        assert_eq!(names(&result)[0], "big_later");
    }

    #[test]
    fn tool_call_refuses_what_node_refuses() {
        let call = |arguments: Value| unwrap(&json!({"name":CALL,"arguments":arguments}));
        assert_eq!(
            call(json!({"name":" t3_queue "})).unwrap(),
            json!({"name":"t3_queue","arguments":{}})
        );
        assert_eq!(call(json!({})).unwrap_err(), "name is required.");
        assert_eq!(
            call(json!({"name":SEARCH})).unwrap_err(),
            "Cannot invoke 'tool_search' via tool_call."
        );
        assert_eq!(
            call(json!({"name":"t3_queue","arguments":[]})).unwrap_err(),
            "arguments must be a JSON object."
        );
    }
}
