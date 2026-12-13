use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

static T3_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?i:mcp__(?:t3-code|t3_code|t3code|t3-code-direct|t3_code_direct)__|(?:t3[-_]code[-_]direct|t3-code|t3_code|t3code)(?:[.:/]|\s*\u{c2}?\u{b7}\s*)|(?:mcp[-_]{1,2})?t3[-_ ]?code(?:__|[-_.:/ ]))").unwrap()
});

/// Whether a recorded tool name, in any provider's spelling, is the T3 MCP tool `tool`.
pub(in crate::serve) fn calls_t3_tool(name: &str, tool: &str) -> bool {
    let name = name.trim();
    let (_, last) = name.rsplit_once(char::is_whitespace).unwrap_or(("", name));
    let name = if last.eq_ignore_ascii_case("complete") || last.eq_ignore_ascii_case("completed") {
        name[..name.len() - last.len()].trim_end()
    } else {
        name
    };
    name == tool
        || T3_PREFIX
            .find(name)
            .is_some_and(|prefix| &name[prefix.end()..] == tool)
        || (name
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("t3-code-"))
            && name
                .strip_suffix(tool)
                .is_some_and(|rest| rest.ends_with('_')))
}

fn reads_thread(name: &str) -> bool {
    calls_t3_tool(name, "t3_thread_read")
}
static COMMAND_FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)file not found|no files found|enoent|no such file|commandnotfoundexception|command not found|is not recognized as the name of a cmdlet|a parameter cannot be found that matches parameter name|exit(?:ed)? with exit code\s+[1-9]\d*|exit code\s*[:\s]\s*[1-9]\d*\b").unwrap()
});
static DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:https?|wss?)://(?:\*\.)?[a-z0-9-]+(?:\.[a-z0-9-]+)*(?::[0-9]{1,5})?$")
        .unwrap()
});

pub(super) fn command_failed(item: &Map<String, Value>, output: Option<&Value>) -> bool {
    if let Some(code) = item.get("exitCode").and_then(Value::as_f64) {
        return code != 0.0;
    }
    item.get("outputIndicatesFailure")
        .is_some_and(|value| value == true)
        || output.and_then(Value::as_str).is_some_and(|text| {
            let end = text
                .char_indices()
                .scan(0, |length, (index, ch)| {
                    *length += ch.len_utf16();
                    Some((*length, index))
                })
                .find_map(|(length, index)| (length > 32_768).then_some(index))
                .unwrap_or(text.len());
            let text = text[..end].to_ascii_lowercase();
            COMMAND_FAILURE.is_match(&text)
                || (text.contains("cannot find path") && text.contains("because it does not exist"))
                || (text.contains("is not recognized") && text.contains("the term '"))
        })
}

#[derive(Default)]
struct ResultEnvelope {
    data: Option<Value>,
    failed: bool,
}

struct ReadBudget {
    bytes: usize,
    nodes: usize,
    exceeded: bool,
}

impl ReadBudget {
    fn read(&mut self, value: Value, depth: usize) -> ResultEnvelope {
        if depth > 4 || self.nodes == 0 {
            self.exceeded = true;
            return ResultEnvelope::default();
        }
        self.nodes -= 1;
        match value {
            Value::String(text) => {
                if text.len() > self.bytes {
                    self.exceeded = true;
                    return ResultEnvelope::default();
                }
                self.bytes -= text.len();
                serde_json::from_str(&text)
                    .ok()
                    .map_or_else(ResultEnvelope::default, |parsed| {
                        self.read(parsed, depth + 1)
                    })
            }
            Value::Array(blocks) => {
                if blocks.len() > 32 {
                    self.exceeded = true;
                    return ResultEnvelope::default();
                }
                let mut envelope = ResultEnvelope::default();
                for mut block in blocks {
                    let mut text = block.get_mut("text").map(Value::take).unwrap_or_default();
                    if let Some(nested) = text.get_mut("text").filter(|value| !value.is_null()) {
                        text = nested.take();
                    }
                    let result = self.read(text, depth + 1);
                    envelope.data = envelope.data.or(result.data);
                    envelope.failed |= result.failed;
                    if self.exceeded {
                        break;
                    }
                }
                envelope
            }
            Value::Object(mut fields) => {
                let failed = ["isError", "is_error"]
                    .iter()
                    .any(|key| fields.get(*key).is_some_and(|value| value == true))
                    || fields
                        .get("_tag")
                        .is_some_and(|value| value == "OrchestratorMcpFailure")
                    || fields.get("error").is_some_and(|value| !value.is_null());
                let content = ["structuredContent", "content"]
                    .into_iter()
                    .find_map(|key| {
                        fields
                            .get_mut(key)
                            .filter(|value| !value.is_null())
                            .map(Value::take)
                    })
                    .or_else(|| {
                        let output = fields.get("output")?.as_str()?;
                        let (_, text) = output.split_once("\nCommand output:\n")?;
                        Some(text.into())
                    });
                if let Some(content) = content {
                    let mut result = self.read(content, depth + 1);
                    result.failed |= failed;
                    result
                } else {
                    ResultEnvelope {
                        data: Some(fields.into()),
                        failed,
                    }
                }
            }
            _ => ResultEnvelope::default(),
        }
    }
}

fn bounded_text(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|text| text.encode_utf16().count() <= max)
}

fn id(value: &Value) -> Option<&str> {
    bounded_text(value, 256).filter(|text| !text.trim().is_empty())
}

pub(super) fn app_reference(value: &Value) -> Option<Value> {
    let uri = bounded_text(&value["resourceUri"], 4096)?.strip_prefix("ui://")?;
    let mut app = json!({
        "attachmentId":id(&value["attachmentId"])?,"server":id(&value["server"])?,
        "tool":id(&value["tool"])?,"resourceUri":format!("ui://{uri}"),
    });
    let mut csp = Map::new();
    for key in [
        "connectDomains",
        "resourceDomains",
        "frameDomains",
        "baseUriDomains",
    ] {
        let domains: Vec<_> = value["csp"][key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|domain| bounded_text(domain, 256).filter(|domain| DOMAIN.is_match(domain)))
            .take(32)
            .collect();
        if !domains.is_empty() {
            csp.insert(key.into(), json!(domains));
        }
    }
    if !csp.is_empty() {
        app["csp"] = csp.into();
    }
    let permissions: Map<_, _> = ["camera", "microphone", "geolocation", "clipboardWrite"]
        .into_iter()
        .filter(|key| value["permissions"][key].is_object())
        .map(|key| (key.into(), json!({})))
        .collect();
    if !permissions.is_empty() {
        app["permissions"] = permissions.into();
    }
    if let Some(border) = value["prefersBorder"].as_bool() {
        app["prefersBorder"] = border.into();
    }
    Some(app)
}

fn html_reference(value: &Value) -> Option<Value> {
    let attachment = bounded_text(&value["attachmentId"], 256).filter(|value| !value.is_empty())?;
    let title = value["title"].as_str()?.trim();
    let mut units = 0;
    let title: String = title
        .chars()
        .take_while(|ch| {
            units += ch.len_utf16();
            units <= 200
        })
        .collect();
    let title = if title.is_empty() { "HTML" } else { &title };
    let height = |value: &Value| {
        value
            .as_f64()
            .map(|height| height.round().clamp(80.0, 2000.0) as u64)
    };
    let mut result =
        json!({"attachmentId":attachment,"title":title,"height":height(&value["height"])?});
    if let Some(heights) = value["heights"]
        .as_array()
        .filter(|heights| (1..=24).contains(&heights.len()))
    {
        let measured: Option<Vec<_>> = heights
            .iter()
            .map(|entry| {
                let pair = entry.as_array().filter(|pair| pair.len() == 2)?;
                let width = pair[0]
                    .as_u64()
                    .filter(|width| (1..=10_000).contains(width))?;
                Some((width, height(&pair[1])?))
            })
            .collect();
        if let Some(mut measured) = measured {
            measured.sort_by_key(|(width, _)| *width);
            result["heights"] = json!(measured);
        }
    }
    Some(result)
}

fn entries(value: &Value, read: impl Fn(&Value) -> Option<Value>) -> Option<Value> {
    value
        .as_array()
        .filter(|entries| entries.len() <= 100)?
        .iter()
        .map(read)
        .collect::<Option<Vec<_>>>()
        .map(Value::Array)
}

/// The stored file a tool item points at, as Node's `threadHtmlRenderAttachmentIds` reads it:
/// an HTML render, an MCP app view or a preview recording.
pub(crate) fn tool_attachment(output: Value, tool: Option<&str>) -> Option<String> {
    let name = tool?;
    if calls_t3_tool(name, "preview_recording_stop") {
        let mut budget = ReadBudget {
            bytes: 16_384,
            nodes: 128,
            exceeded: false,
        };
        let result = budget.read(output, 0);
        if result.failed || budget.exceeded {
            return None;
        }
        return id(&result.data?["id"]).map(str::to_owned);
    }
    let compact = compact(output, tool)?;
    let owned = |value: &Value| value.as_str().map(str::to_owned);
    // OpenCode's Code Mode reports its nested T3 calls as one `execute` item.
    if (name == "execute" || calls_t3_tool(name, "html_render")) && compact["isError"] != true {
        if let Some(id) = owned(&compact["htmlRender"]["attachmentId"]) {
            return Some(id);
        }
    }
    let app = &compact["t3McpApp"];
    let (server, tool) = (app["server"].as_str()?, app["tool"].as_str()?);
    (name == format!("{server}.{tool}") || name == claude_mcp_tool_name(server, tool))
        .then(|| owned(&app["attachmentId"]))?
}

/// Claude Code's `mcp__<server>__<tool>`.
fn claude_mcp_tool_name(server: &str, tool: &str) -> String {
    let part = |value: &str| -> String {
        value
            .chars()
            .map(|ch| match ch {
                ch if ch.is_ascii_alphanumeric() || ch == '-' => ch,
                _ => '_',
            })
            .collect()
    };
    let mut prefix = part(server);
    // Claude also collapses and trims `_` in `claude.ai ` connector names.
    if server.starts_with("claude.ai ") {
        prefix = prefix
            .split('_')
            .filter(|piece| !piece.is_empty())
            .collect::<Vec<_>>()
            .join("_");
    }
    format!("mcp__{prefix}__{}", part(tool))
}

pub(crate) fn compact(output: Value, tool: Option<&str>) -> Option<Value> {
    let thread_read = tool.is_some_and(reads_thread);
    let mut budget = ReadBudget {
        bytes: if thread_read { 128 * 1024 } else { 16_384 },
        nodes: 128,
        exceeded: false,
    };
    let result = budget.read(output, 0);
    let mut output = Map::new();
    if result.failed {
        output.insert("isError".into(), true.into());
    }
    if let Some(data) = result.data.filter(|_| !budget.exceeded) {
        for key in ["threadId", "messageId", "taskId", "scheduledTaskId"] {
            if let Some(value) = id(&data[key]) {
                output.insert(key.into(), value.into());
            }
        }
        if data["status"] == "rolled_back" {
            output.insert("status".into(), data["status"].clone());
        }
        for key in ["linkedCount", "unlinkedCount"] {
            if let Some(value) = data[key]
                .as_f64()
                .filter(|value| value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0)
            {
                output.insert(key.into(), (value as i64).into());
            }
        }
        if data["created"].is_boolean() {
            output.insert("created".into(), data["created"].clone());
        }
        if matches!(data["state"].as_str(), Some("open" | "closed" | "merged")) {
            output.insert("state".into(), data["state"].clone());
        }
        if let Some(guides) = entries(&data["guides"], |entry| {
            matches!(
                entry["outcome"].as_str(),
                Some("started" | "running" | "failed")
            )
            .then(|| json!({"outcome":entry["outcome"]}))
        }) {
            output.insert("guides".into(), guides);
        }
        if let Some(checks) = entries(&data["checks"], |entry| {
            entry["rerun"].as_bool().map(|rerun| json!({"rerun":rerun}))
        }) {
            output.insert("checks".into(), checks);
        }
        if let Some(message) =
            bounded_text(&data["sentMessage"], 4000).filter(|value| !value.trim().is_empty())
        {
            output.insert("sentMessage".into(), message.into());
        }
        if let Some(html) = html_reference(&data["htmlRender"]) {
            output.insert("htmlRender".into(), html);
        }
        if let Some(app) = app_reference(&data["t3McpApp"]) {
            output.insert("t3McpApp".into(), app);
        }
        let thread = &data["thread"];
        if let Some(thread_id) = id(&thread["threadId"]) {
            let mut compact = json!({"threadId":thread_id});
            if thread_read && !result.failed {
                if let Some(title) = thread["title"]
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty() && value.encode_utf16().count() <= 1024)
                {
                    compact["title"] = title.into();
                }
                if let Some(link) = bounded_text(&thread["link"], 2048) {
                    compact["link"] = link.into();
                }
            }
            output.insert("thread".into(), compact);
        }
        if data["threads"].is_array() {
            if let Some(threads) = entries(&data["threads"], |entry| {
                let thread_id = id(&entry["threadId"]);
                let rolled_back = entry["status"] == "rolled_back";
                if thread_id.is_none() && !rolled_back {
                    return None;
                }
                let mut thread = Map::new();
                if let Some(id) = thread_id {
                    thread.insert("threadId".into(), id.into());
                }
                if rolled_back {
                    thread.insert("status".into(), "rolled_back".into());
                }
                Some(thread.into())
            }) {
                output.insert("threads".into(), threads);
            } else {
                output.remove("threadId");
                output.remove("status");
            }
        }
    }
    let oversized = |output: &Map<String, Value>| {
        serde_json::to_vec(output).is_ok_and(|bytes| bytes.len() > 8192)
    };
    if oversized(&output) {
        for key in ["threads", "threadId", "status", "guides", "checks"] {
            output.remove(key);
        }
    }
    if oversized(&output)
        && let Some(app) = output.get_mut("t3McpApp").and_then(Value::as_object_mut)
    {
        app.remove("csp");
    }
    if oversized(&output) {
        output.remove("t3McpApp");
    }
    if thread_read
        && oversized(&output)
        && let Some(thread) = output.get_mut("thread")
    {
        *thread = json!({"threadId":thread["threadId"]});
    }
    (!output.is_empty()).then_some(output.into())
}
