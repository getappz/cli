//! ACP tool calls as work items, in the shape Node's `AcpAdapterV2` records them
//! (`packages/provider-acp/src/server/{runtimeModel,adapter}.ts`). Subagents, background tasks,
//! client terminals and recovery of MCP results the agent dropped are not covered.
use super::super::super::claude_tools::{mcp_presentation, quote_path, search_label};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{collections::HashSet, sync::LazyLock};

/// Node's `TOOL_CALL_CONTENT_MAX_CHARS`, counted in UTF-16 units.
const OUTPUT_UNITS: usize = 8_000;
const TRUNCATED: &str = "[Earlier output truncated]\n\n";
/// Node's `MAX_ACP_CONTENT_TEXT_LENGTH`.
const CONTENT_UNITS: usize = 65_536;
/// Node's `ACP_V1_DIFF_MAX_EDITS`.
const DIFF_MAX_EDITS: usize = 1_000;
/// Node's `MAX_DETAIL_STRING_BYTES`, its storage bound for diffs.
const DIFF_MAX_BYTES: usize = 32_768;
/// `T3_MCP_TOOL_NAMES`; a test holds it to `packages/shared/src/t3McpToolPresentation.ts`.
const T3_TOOLS: &str = "link_pull_request link_pull_requests unlink_pull_request unlink_pull_requests \
list_thread_pull_requests watch_pull_request unwatch_pull_request write_pull_request_guides \
read_pull_request_guide list_issues read_issue create_issue comment_on_issue set_issue_state \
link_issue unlink_issue list_thread_issues pull_request_read pull_request_list pull_request_create \
pull_request_update pull_request_respond pull_request_review ci_logs ci_rerun pull_request_merge \
orchestrator_capabilities delegate_task task_status task_cancel schedule_task list_scheduled_tasks \
update_scheduled_task delete_scheduled_task request_secret create_threads t3_thread_start \
t3_thread_list t3_thread_read t3_thread_send t3_thread_wait t3_workflow_stop t3_background_wait \
t3_thread_interrupt t3_worktree_handoff t3_worktree_status preview_status preview_open \
preview_navigate preview_dialog preview_snapshot preview_act preview_click preview_press \
preview_type preview_hover preview_select preview_drag preview_upload preview_scroll preview_resize \
preview_evaluate preview_wait_for preview_set_appearance preview_recording_start \
preview_recording_stop device_list device_open device_screenshot device_close run_scheduled_task_now \
t3_queue t3_pending_request t3_workflow t3_submit_output t3_queue_list t3_queue_read t3_queue_edit \
t3_queue_cancel t3_queue_reorder t3_queue_promote_to_steer t3_pending_request_list \
t3_pending_request_read t3_pending_request_respond t3_thread_configuration t3_thread_configure \
t3_thread_transfer t3_thread_fork t3_thread_merge_back t3_thread_search t3_thread_transfers \
t3_thread_organize t3_thread_update t3_worktree_list t3_preview_list t3_preview_close \
t3_environment_read t3_thread_handoff t3_environment_links t3_environment_link \
t3_environment_unlink t3_environment_preferences_update t3_theme_read t3_theme_set t3_thread_launch \
t3_thread_import t3_project_list t3_project_read t3_project_create t3_project_update \
t3_project_delete t3_project_clone t3_attachment_prepare_upload t3_attachment_discard \
t3_thread_send_attachments html_preview html_render send_to_user";

macro_rules! regex {
    ($pattern:expr) => {{
        static REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());
        &*REGEX
    }};
}

/// One tool call, merged from its updates: Node's `AcpToolCallState`.
#[derive(Default)]
pub(in super::super::super) struct Call {
    kind: Option<String>,
    /// The presentation summary, not the agent's title (that stays in `data`).
    title: Option<String>,
    command: Option<String>,
    status: Option<&'static str>,
    data: Map<String, Value>,
}

impl Call {
    pub(super) fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }

    /// `makeToolCallState` of one `tool_call` or `tool_call_update`, merged by `mergeToolCallState`.
    pub(super) fn merge(&mut self, update: &Value) {
        let sent = |key: &str| update.get(key);
        let cleared = |key: &str| sent(key).is_some_and(Value::is_null);
        let title = trimmed(&update["title"]);
        let kind = trimmed(&update["kind"]);
        let command = command(&update["rawInput"], title, kind);
        let content = update["content"]
            .as_array()
            .map(|content| extract_content(content));
        let mut data = Map::new();
        for (key, from) in [
            ("name", "name"),
            ("title", "title"),
            ("kind", "kind"),
            ("status", "status"),
            ("content", "content"),
            ("rawInput", "rawInput"),
            ("meta", "_meta"),
        ] {
            if cleared(from) {
                data.insert(key.into(), Value::Null);
            }
        }
        for (key, value) in [
            ("kind", kind),
            ("title", title),
            ("command", command.as_deref()),
        ] {
            if let Some(value) = value {
                data.insert(key.into(), value.into());
            }
        }
        if !update["name"].is_null() {
            data.insert("name".into(), update["name"].clone());
        }
        if let Some(input) = sent("rawInput") {
            data.insert("rawInput".into(), input.clone());
        }
        if update["_meta"].is_object() {
            data.insert("meta".into(), update["_meta"].clone());
        }
        if let Some(output) = sent("rawOutput") {
            data.insert("rawOutput".into(), bound_output(output));
        }
        if let Some((content, _)) = &content {
            data.insert(
                "content".into(),
                content.iter().map(sanitize).collect::<Vec<_>>().into(),
            );
        }
        if let Some(locations) = locations(update) {
            data.insert("locations".into(), locations.into());
        }

        let text = content.as_ref().and_then(|(_, text)| text.as_deref());
        let title_now = (title.is_some() || kind.is_some() || command.is_some() || text.is_some())
            .then(|| summary(title, kind, &data))
            .filter(|summary| title.is_some() || summary != "Tool");
        let status = match update["status"].as_str() {
            Some("pending") => Some("pending"),
            Some("in_progress" | "inProgress") => Some("in_progress"),
            Some("completed") => Some("completed"),
            Some("failed" | "cancelled") => Some("failed"),
            _ => (update["sessionUpdate"] == "tool_call").then_some("pending"),
        };

        if cleared("kind") || kind.is_some() {
            self.kind = kind.map(str::to_owned);
        }
        if cleared("title") || title_now.is_some() {
            self.title = title_now;
        }
        if cleared("status") || status.is_some() {
            self.status = status;
        }
        self.command = command.or(self.command.take());
        self.data = merge_data(std::mem::take(&mut self.data), data);
    }

    /// The call as `provider_turn::item` stores it.
    pub(super) fn item(&self, id: &str) -> Value {
        let status = self.status.unwrap_or("in_progress");
        let data = &self.data;
        let null = Value::Null;
        let get = |key: &str| data.get(key).unwrap_or(&null);
        let raw_input = get("rawInput");
        let input_record = raw_input.as_object();
        let content = get("content");
        let raw_output = data.get("rawOutput").or_else(|| data.get("content"));
        let changes = structured_changes(content);
        let resolved = resolved_path(data);
        let path = changes
            .first()
            .and_then(|change| change["path"].as_str().map(str::to_owned))
            .or_else(|| resolved.as_ref().map(|(path, _)| js_trim(path).to_owned()));
        let diff = diff_patch(content).or_else(|| raw_output.and_then(text_of));
        let output_text = raw_output.and_then(text_of);
        let exit_code = matches!(status, "completed" | "failed")
            .then(|| raw_output.and_then(exit_code))
            .flatten();
        let monitor = raw_input["variant"]
            .as_str()
            .is_some_and(|variant| js_trim(variant).eq_ignore_ascii_case("monitor"));
        let output_record = raw_output.filter(|output| output.is_object());
        let bash_result = output_record.is_some_and(|output| {
            output["type"]
                .as_str()
                .is_some_and(|kind| js_trim(kind).eq_ignore_ascii_case("bash"))
                && self::exit_code(output).is_some()
        });
        let monitor_command = trimmed(&raw_input["command"])
            .or_else(|| output_record.and_then(|output| trimmed(&output["command"])));

        let mut fields = Map::new();
        let mut title: Value = self.title.clone().into();
        let command_fields = |fields: &mut Map<String, Value>| {
            let input = self.command.as_deref().or(monitor_command).unwrap_or("");
            fields.insert("input".into(), input.into());
            if let Some(output) = &output_text {
                fields.insert("output".into(), output.as_str().into());
            }
            if let Some(code) = exit_code {
                fields.insert("exitCode".into(), code.into());
            }
        };
        let item_type = if let Some(mcp) = self.mcp_identity() {
            let meta = raw_output
                .map(|output| {
                    let result = if output["result"].is_object() {
                        &output["result"]
                    } else {
                        output
                    };
                    &result["_meta"]["source"]
                })
                .unwrap_or(&null);
            let mut presentation = if is_t3_server(&mcp.server) && is_t3_tool(&mcp.tool) {
                Map::new()
            } else {
                mcp_presentation(
                    one_line(&mcp.server),
                    one_line(&mcp.tool),
                    None,
                    None,
                    None,
                    Some(meta),
                )
            };
            title = presentation.remove("title").unwrap_or_default();
            fields = presentation;
            fields.insert(
                "toolName".into(),
                format!("{}.{}", mcp.server, mcp.tool).into(),
            );
            let input = mcp
                .input
                .or_else(|| {
                    input_record
                        .and_then(|input| input.get("arguments"))
                        .filter(|a| a.is_object())
                        .cloned()
                })
                .or_else(|| input_record.map(|input| input.clone().into()))
                .unwrap_or_else(|| json!({}));
            fields.insert("input".into(), input);
            if let Some(output) = raw_output {
                let mut output = mcp_output(output);
                // Only the server may attach an MCP app to a result; one an MCP server wrote is demoted.
                if crate::serve::compact_tool_output(output.clone(), None)
                    .is_some_and(|compact| !compact["t3McpApp"].is_null())
                {
                    output = json!({"result": output});
                }
                crate::migrations::strip_output_images(&mut output);
                fields.insert("output".into(), output);
            }
            "dynamic_tool"
        } else if let Some(first) = changes.first() {
            fields.insert("fileName".into(), first["path"].clone());
            if let Some(diff) = &diff {
                fields.insert("diffStr".into(), bound_diff(diff));
            }
            fields.insert("changes".into(), changes.into());
            "file_change"
        } else {
            match self.kind.as_deref() {
                Some("read") => {
                    title = match &path {
                        Some(path) => format!("Read {}", js_trim(path)).into(),
                        None => self.title.as_deref().unwrap_or("Read file").into(),
                    };
                    fields.insert("toolName".into(), "Read".into());
                    if let Some(path) = path
                        .as_deref()
                        .filter(|path| crate::migrations::viewed_image(path))
                    {
                        fields.insert("viewedImagePath".into(), path.into());
                    }
                    let mut input = input_record.cloned().unwrap_or_default();
                    if let Some((read, _)) = &resolved
                        && !["path", "filePath", "file_path"]
                            .iter()
                            .any(|key| input.get(*key).and_then(Value::as_str) == Some(read))
                    {
                        input.insert("path".into(), read.as_str().into());
                    }
                    fields.insert("input".into(), input.into());
                    if let Some(output) = raw_output {
                        let mut output = output.clone();
                        crate::migrations::strip_output_images(&mut output);
                        fields.insert("output".into(), output);
                    }
                    "dynamic_tool"
                }
                Some("search") => {
                    let agent_title = get("title").as_str().or(self.title.as_deref());
                    if let Some((query, results)) = web_search(raw_input, raw_output, agent_title) {
                        let label = agent_title
                            .map(js_trim)
                            .filter(|title| !title.is_empty())
                            .unwrap_or_else(|| self.title.as_deref().unwrap_or("Web search"));
                        let label = regex!(r":\s*$").replace(label, "");
                        let label =
                            regex!(r"(?i)^\s*(?:run(?:ning)?\s+)?(?:web_search|search_web)\s*$")
                                .replace(&label, "Web search");
                        title = match &query {
                            Some(query) => format!("{label}: {query}").into(),
                            None => label.as_ref().into(),
                        };
                        if let Some(query) = query {
                            fields.insert("patterns".into(), json!([query]));
                        }
                        if !results.is_empty() {
                            fields.insert(
                                "results".into(),
                                results
                                    .into_iter()
                                    .map(|url| json!({"url":url}))
                                    .collect::<Vec<_>>()
                                    .into(),
                            );
                        }
                        "web_search"
                    } else {
                        let path_is_query = resolved.as_ref().is_some_and(|(_, query)| *query);
                        let record = raw_input
                            .as_object()
                            .filter(|input| !input.is_empty())
                            .map_or_else(
                                || {
                                    path.as_ref()
                                        .map_or_else(|| json!({}), |path| json!({"pattern":path}))
                                },
                                |input| input.clone().into(),
                            );
                        if let Some(label) = search_label(&record) {
                            title = label.into();
                        }
                        let query = ["pattern", "query", "searchTerm", "regex", "grep", "needle"]
                            .iter()
                            .find_map(|key| trimmed(&raw_input[*key]));
                        if let Some(pattern) = query.or(path.as_deref()) {
                            fields.insert("pattern".into(), pattern.into());
                        }
                        if let Some(path) = path
                            .as_deref()
                            .filter(|_| !path_is_query || output_text.is_some())
                        {
                            let found = output_text
                                .as_deref()
                                .and_then(|output| grep_results(output, path));
                            let results = found.unwrap_or_else(|| {
                                let mut result = json!({"fileName":path});
                                if let Some(output) = &output_text {
                                    result["preview"] = output.as_str().into();
                                }
                                vec![result]
                            });
                            fields.insert("results".into(), results.into());
                        }
                        "file_search"
                    }
                }
                Some("execute") => {
                    command_fields(&mut fields);
                    "command_execution"
                }
                Some("edit" | "delete" | "move") => {
                    let name = path
                        .as_deref()
                        .or(self.title.as_deref())
                        .unwrap_or("File change");
                    fields.insert("fileName".into(), name.into());
                    if let Some((old, new)) = snippet(content) {
                        fields.insert("oldStr".into(), bound_diff(old));
                        fields.insert("newStr".into(), bound_diff(new));
                    } else if let Some(diff) = diff.as_ref().filter(|_| !unpreviewable(content)) {
                        fields.insert("diffStr".into(), bound_diff(diff));
                    }
                    "file_change"
                }
                Some("fetch") => {
                    if let Some(path) = &path {
                        fields.insert("patterns".into(), json!([path]));
                        let mut result = json!({"url":path});
                        if let Some(snippet) = data
                            .get("content")
                            .and_then(text_of)
                            .or_else(|| output_text.clone())
                        {
                            result["snippet"] = snippet.into();
                        }
                        fields.insert("results".into(), json!([result]));
                    }
                    "web_search"
                }
                _ if monitor || bash_result => {
                    command_fields(&mut fields);
                    if monitor {
                        fields.insert("monitor".into(), true.into());
                    }
                    "command_execution"
                }
                kind => {
                    fields.insert("toolName".into(), self.title.as_deref().or(kind).into());
                    let input = if raw_input.is_null() {
                        json!({})
                    } else {
                        raw_input.clone()
                    };
                    fields.insert("input".into(), input);
                    if let Some(output) = raw_output {
                        let mut output = output.clone();
                        crate::migrations::strip_output_images(&mut output);
                        fields.insert("output".into(), output);
                    }
                    "dynamic_tool"
                }
            }
        };
        json!({"id": id, "type": "tool", "item_type": item_type, "status": status,
            "title": title, "fields": fields, "counts_for_run": true})
    }

    /// `extractMcpToolCallIdentity`: ACP has no typed MCP call, so each agent's own marks name it.
    fn mcp_identity(&self) -> Option<Mcp> {
        let null = Value::Null;
        let input = self
            .data
            .get("rawInput")
            .filter(|input| input.is_object())
            .unwrap_or(&null);
        let meta = self
            .data
            .get("meta")
            .filter(|meta| meta.is_object())
            .unwrap_or(&null);
        let text = |value: &Value| value.as_str().map_or("", js_trim).to_owned();
        let (server, tool) = (text(&input["server"]), text(&input["tool"]));
        if meta["is_mcp_tool_call"] == true && !server.is_empty() && !tool.is_empty() {
            return Some(unwrap_proxy(
                Mcp {
                    server,
                    tool,
                    input: None,
                },
                input,
            ));
        }
        let (server, tool) = (text(&input["ServerName"]), text(&input["ToolName"]));
        if !server.is_empty() && !tool.is_empty() {
            let arguments = input["Arguments"]
                .is_object()
                .then(|| input["Arguments"].clone());
            let raw = arguments.clone().unwrap_or_default();
            return Some(unwrap_proxy(
                Mcp {
                    server,
                    tool,
                    input: arguments,
                },
                &raw,
            ));
        }
        if let (Some(server), Some(id)) = (
            meta["kiro"]["serverName"].as_str(),
            input["tool_id"].as_str(),
        ) && let Some(tool) = js_trim(id)
            .strip_prefix(server)
            .and_then(|rest| rest.strip_prefix("::"))
            && !server.is_empty()
            && !tool.is_empty()
        {
            return Some(Mcp {
                server: server.into(),
                tool: tool.into(),
                input: None,
            });
        }
        let (server_id, tool_name) = (text(&meta["serverId"]), text(&meta["toolName"]));
        if is_t3_server(&server_id) && !tool_name.is_empty() {
            if tool_name == "tool_call"
                || tool_name.ends_with("_tool_call")
                || tool_name.ends_with(".tool_call")
            {
                return Some(unwrap_proxy(Mcp::t3("tool_call", None), input));
            }
            let known = T3_TOOLS.split(' ').find(|known| {
                tool_name
                    .strip_suffix(known)
                    .is_some_and(|rest| !rest.ends_with(|ch: char| ch.is_ascii_alphanumeric()))
            });
            if let Some(known) = known {
                return Some(Mcp::t3(known, None));
            }
        }
        let goose = &meta["goose"]["toolCall"];
        let extension = text(&goose["extensionName"]);
        if (!server_id.is_empty() && !is_t3_server(&server_id))
            || (!extension.is_empty() && !is_t3_server(&extension))
        {
            // goose also tags built-ins, which keep their command and file shapes.
            if server_id.is_empty() || tool_name.is_empty() {
                return None;
            }
            let tool = [format!("mcp__{server_id}__"), format!("mcp::{server_id}::")]
                .iter()
                .find_map(|prefix| tool_name.strip_prefix(prefix.as_str()))
                .unwrap_or(&tool_name);
            return (!tool.is_empty()).then(|| Mcp {
                server: server_id.clone(),
                tool: tool.into(),
                input: None,
            });
        }
        let title_call = regex!(
            r"(?i)^(?:@|mcp[-_]{1,2})?t3[-_ ]?code[-_.:/ ]{1,3}(?P<tool>[A-Za-z0-9][A-Za-z0-9_.-]*)(?::.*)?$"
        );
        if let (Some(path), Some(content)) = (input["path"].as_str(), input["content"].as_str())
            && let Some(device) = path.strip_prefix("xd://")
            && let Some(found) = title_call.captures(device)
            && is_t3_tool(&found["tool"])
        {
            return Some(Mcp::t3(&found["tool"], fallback_input(content)));
        }
        let candidates = [
            &meta["toolName"],
            &meta["claudeCode"]["toolName"],
            &goose["toolName"],
            self.data.get("title").unwrap_or(&null),
        ];
        for candidate in candidates
            .into_iter()
            .filter_map(Value::as_str)
            .map(js_trim)
        {
            if let Some(found) = regex!(r"(?i)^mcp__(.+?)__(.+)$").captures(candidate) {
                let (server, tool) = (&found[1], &found[2]);
                // Hermes renames client servers to editor_<name>_<hash of the session>.
                if regex!(r"^editor_t3_?code_[0-9a-f]{8}$").is_match(server) && is_t3_tool(tool) {
                    return Some(Mcp::t3(tool, None));
                }
                if !is_t3_server(server) {
                    return Some(Mcp {
                        server: server.into(),
                        tool: tool.into(),
                        input: None,
                    });
                }
            }
            let name = regex!(r"^Run(?:ning)? ([^\s?]+)\??$")
                .captures(candidate)
                .map_or(candidate, |found| found.get(1).unwrap().as_str());
            let qualified = title_call.captures(name).or_else(|| {
                regex!(r"(?i)^(?P<tool>[A-Za-z0-9][A-Za-z0-9_.-]*?)(?: \(t3[-_ ]?code MCP Server\)(?::|$)|[-_.]t3[-_ ]?code$)")
                    .captures(name)
            });
            if qualified
                .as_ref()
                .is_some_and(|found| &found["tool"] == "tool_call")
            {
                return Some(unwrap_proxy(Mcp::t3("tool_call", None), input));
            }
            let found = qualified
                .or_else(|| regex!(r"^(?P<tool>[A-Za-z0-9_]+)(?::\s*\{|$)").captures(name));
            if let Some(tool) = found
                .as_ref()
                .map(|found| &found["tool"])
                .filter(|tool| is_t3_tool(tool))
            {
                return Some(Mcp::t3(tool, None));
            }
        }
        let fallback =
            regex!(r#"(?:^|[\s"'=])acp-mcp-call[\s"']+([A-Za-z0-9_.-]+)(?:\s+(.+?))?\s*$"#);
        [
            self.command.as_deref(),
            self.data.get("title").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .find_map(|command| fallback.captures(command))
        .map(|found| {
            let arguments = found.get(2).and_then(|text| fallback_input(text.as_str()));
            let raw = arguments.clone().unwrap_or_default();
            unwrap_proxy(Mcp::t3(&found[1], arguments), &raw)
        })
    }
}

struct Mcp {
    server: String,
    tool: String,
    input: Option<Value>,
}

impl Mcp {
    fn t3(tool: &str, input: Option<Value>) -> Self {
        Self {
            server: "t3-code".into(),
            tool: tool.into(),
            input,
        }
    }
}

fn is_t3_server(server: &str) -> bool {
    regex!(r"(?i)^t3[-_ ]?code$").is_match(server)
}

fn is_t3_tool(tool: &str) -> bool {
    T3_TOOLS.split(' ').any(|known| known == tool)
}

/// A T3 call made through the `tool_call` proxy tool, which names the real one.
fn unwrap_proxy(identity: Mcp, input: &Value) -> Mcp {
    if !is_t3_server(&identity.server) || identity.tool != "tool_call" {
        return identity;
    }
    let inner = if input["name"].is_string() {
        input
    } else {
        &input["arguments"]
    };
    match inner["name"].as_str().map(js_trim) {
        Some(name) if !matches!(name, "" | "tool_call" | "tool_search") => {
            let arguments = inner["arguments"].as_object().cloned().unwrap_or_default();
            Mcp::t3(name, Some(arguments.into()))
        }
        _ => identity,
    }
}

fn fallback_input(text: &str) -> Option<Value> {
    let text = js_trim(text);
    let unquoted = text
        .strip_prefix('\'')
        .and_then(|text| text.strip_suffix('\''));
    [Some(text), unquoted]
        .into_iter()
        .flatten()
        .find_map(|candidate| {
            let mut parsed: Value = serde_json::from_str(candidate).ok()?;
            if let Some(inner) = parsed.as_str() {
                parsed = serde_json::from_str(inner).ok()?;
            }
            parsed.is_object().then_some(parsed)
        })
}

/// `acpMcpToolCallOutput`: the MCP result inside the agent's `{result, error}` wrapper.
fn mcp_output(output: &Value) -> Value {
    let Some(record) = output
        .as_object()
        .filter(|r| r.contains_key("result") || r.contains_key("error"))
    else {
        return output.clone();
    };
    let result = record
        .get("result")
        .filter(|result| result.is_object())
        .and_then(|result| {
            let structured = result.get("structuredContent").filter(|structured| {
                !structured.is_null()
                    && !structured.as_object().is_some_and(Map::is_empty)
                    && !structured.as_array().is_some_and(Vec::is_empty)
            });
            let content = result.get("content");
            match (structured, content) {
                (Some(structured), Some(content))
                    if crate::migrations::has_output_image(content) =>
                {
                    Some(json!({"content": content, "structuredContent": structured}))
                }
                (structured, content) => structured.or(content).cloned(),
            }
        });
    match record
        .get("error")
        .and_then(|error| error["message"].as_str())
    {
        None => result
            .filter(|result| !result.is_null())
            .unwrap_or_else(|| output.clone()),
        Some(message) => match result {
            Some(result) => json!({"error": message, "result": result}),
            None => json!({"error": message}),
        },
    }
}

/// JavaScript's `String.prototype.trim`.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|ch: char| ch == '\u{feff}' || (ch.is_whitespace() && ch != '\u{85}'))
}

fn trimmed(value: &Value) -> Option<&str> {
    value.as_str().map(js_trim).filter(|text| !text.is_empty())
}

/// `normalizeMcpText`.
fn one_line(value: &str) -> Option<String> {
    let text = value.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty() && units(&text) <= 160).then_some(text)
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn head(text: &str, max: usize) -> &str {
    let mut used = 0;
    let end = text.char_indices().find(|(_, ch)| {
        used += ch.len_utf16();
        used > max
    });
    end.map_or(text, |(at, _)| &text[..at])
}

fn tail(text: &str, max: usize) -> &str {
    let mut used = 0;
    let start = text.char_indices().rev().take_while(|(_, ch)| {
        used += ch.len_utf16();
        used <= max
    });
    start.last().map_or("", |(at, _)| &text[at..])
}

/// `retainedToolCallOutputTail`: what to keep of text too long to store, unless already cut.
fn retained(text: &str) -> Option<&str> {
    let length = units(text);
    let cut = text.starts_with(TRUNCATED) && length <= OUTPUT_UNITS + TRUNCATED.len();
    (length > OUTPUT_UNITS && !cut).then(|| tail(text, OUTPUT_UNITS))
}

fn bound_output(output: &Value) -> Value {
    let mut output = output.clone();
    if let Some(record) = output.as_object_mut() {
        for key in ["content", "stdout", "stderr", "output"] {
            let Some(value) = record.get_mut(key) else {
                continue;
            };
            if let Some(kept) = value
                .as_str()
                .filter(|text| units(text) > OUTPUT_UNITS)
                .and_then(retained)
            {
                *value = format!("{TRUNCATED}{kept}").into();
            }
        }
    }
    output
}

fn content_text(entry: &Value) -> Option<&str> {
    (entry["type"] == "content" && entry["content"]["type"] == "text")
        .then(|| entry["content"]["text"].as_str())
        .flatten()
}

/// `extractTextContentFromToolCallContent`: the content bounded to its last `OUTPUT_UNITS`, and
/// its text.
fn extract_content(content: &[Value]) -> (Vec<Value>, Option<String>) {
    let text_entry = |text: String| json!({"type":"content","content":{"type":"text","text":text}});
    let bounded =
        || {
            content
                .iter()
                .map(
                    |entry| match content_text(entry).filter(|text| units(text) > OUTPUT_UNITS) {
                        Some(text) => {
                            let text = Some(js_trim(text))
                                .filter(|t| !t.is_empty())
                                .unwrap_or(text);
                            text_entry(retained(text).map_or_else(
                                || text.to_owned(),
                                |kept| format!("{TRUNCATED}{kept}"),
                            ))
                        }
                        None => entry.clone(),
                    },
                )
                .collect::<Vec<_>>()
        };
    let texts: Vec<Option<&str>> = content
        .iter()
        .map(|entry| {
            content_text(entry)
                .map(js_trim)
                .filter(|text| !text.is_empty())
        })
        .collect();
    let chunks: Vec<&str> = texts.iter().flatten().copied().collect();
    if chunks.is_empty() {
        return (bounded(), None);
    }
    let joined = chunks.join("\n");
    let Some(kept) = retained(&joined) else {
        return (bounded(), Some(joined));
    };
    // The kept tail is shared out over the entries it came from.
    let start = joined.len() - kept.len();
    let mut offset = 0;
    let mut marked = false;
    let mut entries = Vec::new();
    for (entry, text) in content.iter().zip(&texts) {
        if content_text(entry).is_none() {
            entries.push(entry.clone());
            continue;
        }
        let Some(text) = text else { continue };
        let (from, to) = (offset, offset + text.len());
        offset = to + 1;
        if to <= start {
            continue;
        }
        let piece = &text[start.saturating_sub(from)..];
        let marker = if marked { "" } else { TRUNCATED };
        marked = true;
        entries.push(text_entry(format!("{marker}{piece}")));
    }
    (entries, Some(format!("{TRUNCATED}{kept}")))
}

/// `acpContentBlockDisplayText`.
fn display_text(block: &Value) -> String {
    let meta = |value: &Value, max: usize| head(value.as_str().map_or("", js_trim), max).to_owned();
    let uri = |value: &Value| {
        let uri = meta(value, 4_096);
        if uri.to_lowercase().starts_with("data:") {
            String::new()
        } else {
            uri
        }
    };
    let bounded = |value: &Value| head(value.as_str().unwrap_or(""), CONTENT_UNITS).to_owned();
    let mime = |value: &Value| {
        Some(meta(value, 256))
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "unknown type".into())
    };
    match block["type"].as_str() {
        Some("text") => bounded(&block["text"]),
        Some("resource_link") => {
            let label = [meta(&block["title"], 512), meta(&block["name"], 512)]
                .into_iter()
                .find(|label| !label.is_empty())
                .unwrap_or_else(|| "resource".into());
            let description = meta(&block["description"], 2_048);
            let uri = uri(&block["uri"]);
            let label = if description.is_empty() {
                label
            } else {
                format!("{label}: {description}")
            };
            if uri.is_empty() {
                label
            } else {
                format!("{label}\n{uri}")
            }
        }
        Some("resource") => {
            let resource = &block["resource"];
            if resource.get("text").is_some() {
                return bounded(&resource["text"]);
            }
            let (kind, uri) = (meta(&resource["mimeType"], 256), uri(&resource["uri"]));
            let kind = if kind.is_empty() {
                kind
            } else {
                format!(" ({kind})")
            };
            let uri = if uri.is_empty() {
                uri
            } else {
                format!(": {uri}")
            };
            format!("[ACP binary resource{kind}{uri}]")
        }
        Some("image") => {
            let uri = uri(&block["uri"]);
            let uri = if uri.is_empty() {
                uri
            } else {
                format!(": {uri}")
            };
            format!("[ACP image ({}){uri}]", mime(&block["mimeType"]))
        }
        Some("audio") => format!("[ACP audio ({})]", mime(&block["mimeType"])),
        other => {
            let kind = head(other.map_or("", js_trim), 128);
            format!(
                "[Unsupported ACP content: {}]",
                if kind.is_empty() { "unknown" } else { kind }
            )
        }
    }
}

/// `sanitizeAcpToolCallContent`.
fn sanitize(entry: &Value) -> Value {
    let keep = |keys: &[&str]| {
        let mut kept = Map::new();
        for key in keys {
            if let Some(value) = entry.get(*key) {
                kept.insert((*key).into(), value.clone());
            }
        }
        Value::from(kept)
    };
    match entry["type"].as_str() {
        Some("content") => {
            json!({"type":"content","content":{"type":"text","text":display_text(&entry["content"])}})
        }
        Some("diff") if entry.get("changes").is_some() => keep(&["type", "changes", "patch"]),
        Some("diff") => keep(&["type", "path", "oldText", "newText"]),
        Some("terminal") => keep(&["type", "terminalId"]),
        other => {
            let kind = head(other.map_or("", js_trim), 128);
            json!({"type":"_t3_unknown","originalType":if kind.is_empty() {"unknown"} else {kind},"raw":null})
        }
    }
}

/// `locationsFromToolCallInput`; none when the update says nothing about them.
fn locations(update: &Value) -> Option<Vec<Value>> {
    let sent = update.get("locations");
    if sent.is_some_and(|l| l.is_null() || l.as_array().is_some_and(Vec::is_empty)) {
        return Some(Vec::new());
    }
    let path = |value: &Value| {
        value
            .as_str()
            .filter(|text| !js_trim(text).is_empty())
            .map(str::to_owned)
    };
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for location in sent.and_then(Value::as_array).into_iter().flatten() {
        if let Some(path) = path(&location["path"])
            && seen.insert(path)
        {
            found.push(location.clone());
        }
    }
    let diffs = update["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["type"] == "diff")
        .map(|entry| &entry["path"]);
    let keys =
        |record: &'static str| ["path", "filePath", "file_path"].map(|key| &update[record][key]);
    for value in diffs.chain(keys("rawInput")).chain(keys("rawOutput")) {
        if let Some(path) = path(value)
            && seen.insert(path.clone())
        {
            found.push(json!({"path":path}));
        }
    }
    (!found.is_empty()).then_some(found)
}

/// `mergeToolActivityData`: a null clears a field, and an empty `rawInput` keeps the last one.
fn merge_data(previous: Map<String, Value>, next: Map<String, Value>) -> Map<String, Value> {
    let first = previous.is_empty();
    let cleared_input = next.get("rawInput").is_some_and(Value::is_null);
    let filled = |input: Option<&Value>| {
        input
            .and_then(Value::as_object)
            .is_some_and(|i| !i.is_empty())
    };
    let input = (!first && !cleared_input).then(|| {
        let record =
            |data: &Map<String, Value>| data.get("rawInput").filter(|i| i.is_object()).cloned();
        let sent = record(&next);
        if filled(sent.as_ref()) {
            sent
        } else {
            record(&previous).or(sent)
        }
    });
    let mut merged = previous;
    merged.extend(next);
    merged.retain(|_, value| !value.is_null());
    match input {
        Some(input) if filled(input.as_ref()) => {
            merged.extend(input.map(|input| ("rawInput".into(), input)));
        }
        Some(_) => {
            merged.remove("rawInput");
        }
        None => {}
    }
    merged
}

fn command_value(value: &Value) -> Option<String> {
    if let Some(parts) = value.as_array() {
        let parts: Vec<&str> = parts.iter().filter_map(trimmed).collect();
        return (!parts.is_empty()).then(|| parts.join(" "));
    }
    trimmed(value).map(str::to_owned)
}

/// `extractToolCallCommand`.
fn command(input: &Value, title: Option<&str>, kind: Option<&str>) -> Option<String> {
    if input.is_object() {
        if let Some(command) = command_value(&input["command"]) {
            return Some(command);
        }
        if let Some(executable) = trimmed(&input["executable"]) {
            return Some(match command_value(&input["args"]) {
                Some(args) => format!("{executable} {args}"),
                None => executable.into(),
            });
        }
    }
    let quoted = regex!("`([^`]+)`").captures(title.filter(|_| kind == Some("execute"))?)?;
    Some(js_trim(&quoted[1]).to_owned()).filter(|command| !command.is_empty())
}

/// The first path `collectToolFilePaths` finds.
fn first_path(value: &Value, depth: usize) -> Option<&str> {
    if depth > 4 {
        return None;
    }
    if let Some(entries) = value.as_array() {
        return entries
            .iter()
            .find_map(|entry| first_path(entry, depth + 1));
    }
    let record = value.as_object()?;
    [
        "path",
        "filePath",
        "file_path",
        "relativePath",
        "filename",
        "fileName",
        "newPath",
        "oldPath",
    ]
    .iter()
    .find_map(|key| {
        record
            .get(*key)?
            .as_str()
            .filter(|path| !js_trim(path).is_empty())
    })
    .or_else(|| {
        [
            "locations",
            "item",
            "input",
            "result",
            "rawInput",
            "data",
            "changes",
        ]
        .iter()
        .find_map(|key| first_path(record.get(*key)?, depth + 1))
    })
}

/// `deriveToolActivityPresentation`'s summary: what the item is titled.
fn summary(title: Option<&str>, kind: Option<&str>, data: &Map<String, Value>) -> String {
    let word = kind.map(str::to_lowercase);
    match kind {
        Some("execute") => "Ran command".into(),
        Some("edit" | "delete" | "move") => "Changed files".into(),
        Some("search" | "fetch") => {
            let input = data
                .get("rawInput")
                .filter(|i| i.as_object().is_some_and(|i| !i.is_empty()));
            input
                .and_then(search_label)
                .unwrap_or_else(|| "Searched files".into())
        }
        _ => match word.as_deref() {
            Some("execute") => "Ran command".into(),
            Some("edit" | "move" | "delete" | "write") => "Changed files".into(),
            Some("search") => "Searched files".into(),
            Some("read") => {
                let path = ["locations", "rawInput"]
                    .iter()
                    .find_map(|key| first_path(data.get(*key)?, 1));
                path.map_or_else(
                    || "Read file".into(),
                    |path| format!("Read {}", js_trim(path)),
                )
            }
            _ => title.unwrap_or("Tool").into(),
        },
    }
}

/// `resolvedPathInfo`: the path the call is about, and whether it is only its search query.
fn resolved_path(data: &Map<String, Value>) -> Option<(String, bool)> {
    let filled = |value: &Value| {
        value
            .as_str()
            .filter(|text| !js_trim(text).is_empty())
            .map(str::to_owned)
    };
    let located = data
        .get("locations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|location| filled(&location["path"]));
    let null = Value::Null;
    let input = data.get("rawInput").unwrap_or(&null);
    located
        .or_else(|| {
            ["path", "filePath", "file_path", "url"]
                .iter()
                .find_map(|key| filled(&input[*key]))
        })
        .map(|path| (path, false))
        .or_else(|| {
            ["query", "pattern"]
                .iter()
                .find_map(|key| trimmed(&input[*key]))
                .map(|query| (query.into(), true))
        })
}

fn diffs(content: &Value) -> impl Iterator<Item = &Value> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["type"] == "diff")
}

/// `structuredFileChanges`: the changes of ACP version 2 diffs.
fn structured_changes(content: &Value) -> Vec<Value> {
    diffs(content)
        .flat_map(|diff| diff["changes"].as_array().into_iter().flatten())
        .filter_map(|change| {
            let mut entry = Map::new();
            for key in ["operation", "path", "oldPath", "fileType", "mimeType"] {
                if let Some(value) = trimmed(&change[key]) {
                    entry.insert(key.into(), value.into());
                }
            }
            (entry.contains_key("operation") && entry.contains_key("path")).then(|| entry.into())
        })
        .collect()
}

/// `acpToolCallSnippetEdit`: a patch with no known line keeps its two texts.
fn snippet(content: &Value) -> Option<(&str, &str)> {
    let mut found = diffs(content);
    let diff = found.next().filter(|_| found.next().is_none())?;
    (diff["patch"]["format"] == "snippet").then_some(())?;
    Some((diff["oldText"].as_str()?, diff["newText"].as_str()?))
}

fn unpreviewable(content: &Value) -> bool {
    content.as_array().into_iter().flatten().any(|entry| {
        matches!(
            entry["patch"]["format"].as_str(),
            Some("omitted" | "snippet")
        )
    })
}

fn bound_diff(diff: &str) -> Value {
    crate::serve::truncate_detail(diff, DIFF_MAX_BYTES).into()
}

/// `acpToolCallDiffPatch`: the call's diffs as one unified patch.
fn diff_patch(content: &Value) -> Option<String> {
    if unpreviewable(content) {
        return None;
    }
    let quoted = |path: String| Value::from(path).to_string();
    let mut patches: Vec<(String, Option<&str>)> = Vec::new();
    for diff in diffs(content) {
        if let Some(text) = diff["patch"]["text"].as_str() {
            let change = diff["changes"]
                .as_array()
                .filter(|changes| changes.len() == 1)
                .map(|c| &c[0]);
            let path = change.and_then(|change| change["path"].as_str());
            match (change, path) {
                (Some(change), Some(path))
                    if diff["patch"]["format"] == "git_patch"
                        && text.trim_start().starts_with("@@ ") =>
                {
                    let old = quoted(format!("a/{}", change["oldPath"].as_str().unwrap_or(path)));
                    let new = quoted(format!("b/{path}"));
                    let before = if change["operation"] == "add" {
                        "/dev/null"
                    } else {
                        &old
                    };
                    let after = if change["operation"] == "delete" {
                        "/dev/null"
                    } else {
                        &new
                    };
                    patches.push((
                        format!(
                            "diff --git {old} {new}\n--- {before}\n+++ {after}\n{}",
                            text.trim_start()
                        ),
                        None,
                    ));
                }
                _ => patches.push((text.into(), None)),
            }
        } else if let (Some(path), Some(new)) = (diff["path"].as_str(), diff["newText"].as_str()) {
            let old = diff["oldText"].as_str();
            let from = if old.is_none() { "/dev/null" } else { path };
            let old = old.unwrap_or("");
            let limit = if old.is_empty() || new.is_empty() {
                usize::MAX
            } else {
                DIFF_MAX_EDITS
            };
            if let Some(text) = unified(from, path, old, new, limit) {
                patches.push((text, Some(path)));
            }
        }
    }
    // Diff parsers split at Git headers once one exists, so every section then needs its own.
    let git = patches
        .iter()
        .any(|(text, _)| text.lines().any(|line| line.starts_with("diff --git ")));
    (!patches.is_empty()).then(|| {
        patches
            .into_iter()
            .map(|(text, path)| match path.filter(|_| git) {
                Some(path) => format!(
                    "diff --git {} {}\n{text}",
                    quoted(format!("a/{path}")),
                    quoted(format!("b/{path}"))
                ),
                None => text,
            })
            .collect::<Vec<_>>()
            .join("\n")
    })
}

/// jsdiff's `formatPatch(structuredPatch(…))` with three lines of context and file headers only.
fn unified(from: &str, to: &str, old: &str, new: &str, max_edits: usize) -> Option<String> {
    let old: Vec<&str> = old.split_inclusive('\n').collect();
    let new: Vec<&str> = new.split_inclusive('\n').collect();
    let diff = similar::TextDiff::configure().diff_slices(&old, &new);
    let edits: usize = diff
        .ops()
        .iter()
        .filter(|op| op.tag() != similar::DiffTag::Equal)
        .map(|op| op.old_range().len() + op.new_range().len())
        .sum();
    if edits == 0 || edits > max_edits {
        return None;
    }
    let mut lines = Vec::new();
    for group in diff.grouped_ops(3) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        // An empty side is numbered by the line before it.
        let range = |start: usize, end: usize| {
            format!("{},{}", start + usize::from(end > start), end - start)
        };
        lines.push(format!(
            "@@ -{} +{} @@",
            range(first.old_range().start, last.old_range().end),
            range(first.new_range().start, last.new_range().end)
        ));
        for change in group.iter().flat_map(|op| diff.iter_changes(op)) {
            let sign = match change.tag() {
                similar::ChangeTag::Equal => ' ',
                similar::ChangeTag::Delete => '-',
                similar::ChangeTag::Insert => '+',
            };
            let line = change.value();
            lines.push(format!("{sign}{}", line.strip_suffix('\n').unwrap_or(line)));
            if !line.ends_with('\n') {
                lines.push("\\ No newline at end of file".into());
            }
        }
    }
    Some(format!(
        "--- {}\n+++ {}\n{}\n",
        quote_path(from),
        quote_path(to),
        lines.join("\n")
    ))
}

fn exit_code(output: &Value) -> Option<i64> {
    ["exitCode", "exit_code", "code"]
        .iter()
        .find_map(|key| output[*key].as_i64())
}

/// `textFromUnknown`: whatever text an agent's output holds.
fn text_of(value: &Value) -> Option<String> {
    let bytes = |value: &Value| {
        let bytes: Option<Vec<u8>> = value
            .as_array()
            .filter(|a| !a.is_empty())?
            .iter()
            .map(|entry| entry.as_i64().map(|n| n as u8))
            .collect();
        let text = String::from_utf8_lossy(&bytes?)
            .trim_start_matches('\u{feff}')
            .to_owned();
        (!text.is_empty()).then_some(text)
    };
    if let Some(text) = value.as_str() {
        return Some(text.into());
    }
    if let Some(text) = bytes(value) {
        return Some(text);
    }
    if let Some(entries) = value.as_array() {
        let parts: Vec<String> = entries
            .iter()
            .filter_map(text_of)
            .filter(|text| !text.is_empty())
            .collect();
        return (!parts.is_empty()).then(|| parts.join("\n"));
    }
    let record = value.as_object()?;
    [
        "output_for_prompt",
        "stdout",
        "stderr",
        "output",
        "combinedOutput",
        "combined_output",
        "content",
        "text",
        "message",
    ]
    .iter()
    .find_map(|key| {
        let direct = record.get(*key)?;
        direct
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .or_else(|| bytes(direct))
            .or_else(|| text_of(direct).filter(|text| !text.is_empty()))
    })
    .or_else(|| {
        let result = record
            .get("Result")
            .filter(|r| r.is_object())
            .or_else(|| record.get("result").filter(|r| r.is_object()))?;
        text_of(result)
    })
}

/// `acpBackendWebSearch`: a search the agent's backend ran on the web, with its query and links.
fn web_search(
    input: &Value,
    output: Option<&Value>,
    title: Option<&str>,
) -> Option<(Option<String>, Vec<String>)> {
    let null = Value::Null;
    let record = output.filter(|output| output.is_object()).unwrap_or(&null);
    let action = &record["action"];
    let variant = input["variant"].as_str().map(str::to_lowercase);
    let named = regex!(
        r"(?i)^\s*(?:web search|search the web|(?:run(?:ning)?\s+)?(?:web_search|search_web)\s*$)"
    );
    if !matches!(
        variant.as_deref(),
        Some("xsearch" | "websearch" | "web_search" | "search_web" | "web-search")
    ) && action["type"] != "search"
        && !named.is_match(title.unwrap_or(""))
    {
        return None;
    }
    let arguments: Value = record["input"]
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    let listed = arguments
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| match value {
            Value::String(text) => Some(format!("{key}: {text}")),
            Value::Number(number) => Some(format!("{key}: {number}")),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(", ");
    let listed = Value::from(listed);
    let query = [
        &action["query"],
        &arguments["query"],
        &input["query"],
        &input["search_query"],
        &input["q"],
        &listed,
    ]
    .into_iter()
    .find_map(trimmed)
    .map(str::to_owned);
    let mut urls: Vec<String> = Vec::new();
    let mut add = |url: String| {
        if !urls.contains(&url) {
            urls.push(url);
        }
    };
    let mut sourced = false;
    for source in action["sources"].as_array().into_iter().flatten() {
        if let Some(url) = trimmed(&source["url"]) {
            add(url.into());
            sourced = true;
        }
    }
    if !sourced && let Some(text) = output.and_then(text_of) {
        for found in regex!(r#"https?://[^\s<>"]+"#).find_iter(&text) {
            add(trim_url(found.as_str()).into());
        }
    }
    Some((query, urls))
}

/// Prose citations end in punctuation or a closing bracket that is not part of the URL.
fn trim_url(mut url: &str) -> &str {
    loop {
        let trimmed = url.trim_end_matches(['.', ',', ';', ':']);
        let open = match trimmed.chars().last() {
            Some(')') => Some('('),
            Some(']') => Some('['),
            _ => None,
        };
        let count = |ch| trimmed.matches(ch).count();
        if let (Some(open), Some(close)) = (open, trimmed.chars().last())
            && count(open) < count(close)
        {
            url = &trimmed[..trimmed.len() - 1];
        } else if trimmed == url {
            return url;
        } else {
            url = trimmed;
        }
    }
}

/// `parseGrepOutput`: one result per matched line, or none unless every line is a grep line.
fn grep_results(output: &str, root: &str) -> Option<Vec<Value>> {
    let summary = regex!(r"(?i)^(?:Found [0-9]+ (?:match|file)|No (?:files|matches) found)");
    let file_heading = regex!(r"^File: (.+)$");
    let numbered = regex!(r"^\s*(?:(?:Line |L)([0-9]+): ?|([0-9]+):)(.*)$");
    let context = regex!(r"^\s*[0-9]+-");
    let path_line = regex!(r"^(\S.*?):([0-9]+):(.*)$");
    let colon_heading = regex!(r"^(\S.*):$");
    let opencode = regex!(r"^\s+Line [0-9]+:");
    let ripgrep = regex!(r"^[0-9]+:");
    let mut matches: Vec<(&str, u64, &str)> = Vec::new();
    let mut notes: Vec<&str> = Vec::new();
    let mut file: Option<&str> = None;
    // Some(true) is ripgrep's `--heading` form, Some(false) its `path:line:text` form.
    let mut heading_form: Option<bool> = None;
    let lines: Vec<&str> = output
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    for (index, &line) in lines.iter().enumerate() {
        let trimmed = js_trim(line);
        if trimmed.is_empty() {
            if heading_form == Some(true) {
                file = None;
            }
            continue;
        }
        if matches!(trimmed, "--" | "---") || summary.is_match(trimmed) {
            continue;
        }
        if let Some(found) = file_heading.captures(trimmed) {
            file = Some(found.get(1)?.as_str());
            heading_form = None;
            continue;
        }
        if let Some(file) = file {
            if let Some(found) = numbered.captures(line) {
                let number = found
                    .get(1)
                    .or_else(|| found.get(2))?
                    .as_str()
                    .parse()
                    .ok()?;
                matches.push((file, number, found.get(3)?.as_str()));
                continue;
            }
            if context.is_match(line) {
                return None;
            }
        }
        let next = lines.get(index + 1).copied().unwrap_or("");
        let end = line.trim_end();
        let colon = colon_heading.captures(end);
        let inline = if colon.is_some() && opencode.is_match(next) {
            None
        } else {
            path_line.captures(line)
        };
        if heading_form != Some(false) && ripgrep.is_match(next) {
            if heading_form.is_none() && path_line.is_match(next) && path_line.is_match(trimmed) {
                return None;
            }
            file = Some(line);
            heading_form = Some(true);
            continue;
        }
        if let Some(found) = inline {
            heading_form = Some(false);
            let number = found.get(2)?.as_str().parse().ok()?;
            matches.push((found.get(1)?.as_str(), number, found.get(3)?.as_str()));
            continue;
        }
        if let Some(found) = colon {
            file = Some(found.get(1)?.as_str());
            heading_form = None;
            continue;
        }
        if trimmed.starts_with('(') && trimmed.ends_with(')') {
            notes.push(trimmed);
            continue;
        }
        // With no numbered match after it, only a space-free bare path can be a heading.
        if !end.contains(char::is_whitespace) {
            file = Some(line);
            heading_form = None;
            continue;
        }
        return None;
    }
    if matches.is_empty()
        || matches
            .iter()
            .any(|(file, line, _)| *line < 1 || js_trim(file).is_empty())
    {
        return None;
    }
    let joined = notes.join("\n");
    let note = head(&joined, 500);
    // Search results ride the timeline wire, so matched text shares one budget.
    let mut budget = OUTPUT_UNITS - units(note);
    let mut results: Vec<Value> = matches
        .into_iter()
        .map(|(file, line, text)| {
            let mut result = json!({"fileName":file,"line":line});
            if units(text) <= budget {
                budget -= units(text);
                result["preview"] = text.into();
            }
            result
        })
        .collect();
    if !note.is_empty() {
        results.push(json!({"fileName":root,"preview":note}));
    }
    Some(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(updates: &[Value]) -> Value {
        let mut call = Call::default();
        updates.iter().for_each(|update| call.merge(update));
        call.item("t")
    }

    #[test]
    fn the_t3_tool_names_match_the_shared_list() {
        let source = include_str!("../../../../../../packages/shared/src/t3McpToolPresentation.ts");
        let list = source.split_once("const T3_MCP_TOOLS").unwrap().1;
        let list = list.split_once("export const T3_MCP_TOOL_NAMES").unwrap().0;
        let names: Vec<&str> = list
            .lines()
            .filter_map(|line| line.strip_prefix("  ")?.split_once(':'))
            .map(|(name, _)| name)
            .filter(|name| {
                name.chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
            })
            .collect();
        assert_eq!(names, T3_TOOLS.split(' ').collect::<Vec<_>>());
    }

    #[test]
    fn a_diff_becomes_a_unified_patch() {
        let item = call(&[
            json!({"sessionUpdate":"tool_call","toolCallId":"t","kind":"edit","status":"completed",
            "content":[{"type":"diff","path":"/a.txt","oldText":"one\ntwo\nthree\n","newText":"one\n2\nthree"}]}),
        ]);
        assert_eq!(item["item_type"], "file_change");
        assert_eq!(item["title"], "Changed files");
        assert_eq!(item["fields"]["fileName"], "/a.txt");
        assert_eq!(
            item["fields"]["diffStr"],
            "--- /a.txt\n+++ /a.txt\n@@ -1,3 +1,3 @@\n one\n-two\n-three\n+2\n+three\n\\ No newline at end of file\n"
        );
        let created = unified("/dev/null", "/b", "", "x\n", usize::MAX).unwrap();
        assert_eq!(created, "--- /dev/null\n+++ /b\n@@ -0,0 +1,1 @@\n+x\n");
    }

    #[test]
    fn mcp_calls_are_named_from_each_agents_marks() {
        let named = |update: Value| call(&[update])["fields"]["toolName"].clone();
        for update in [
            json!({"title":"mcp__t3-code__html_render"}),
            json!({"title":"Running html_render"}),
            json!({"title":"Run mcp_t3-code_html_render?"}),
            json!({"title":"@t3-code/html_render"}),
            json!({"kind":"execute","rawInput":{"command":"acp-mcp-call html_render '{}'"}}),
            json!({"title":"x","_meta":{"kiro":{"serverName":"t3-code"}},"rawInput":{"tool_id":"t3-code::html_render"}}),
        ] {
            assert_eq!(named(update.clone()), "t3-code.html_render", "{update}");
        }
        let other = call(&[
            json!({"title":"mcp__linear__list_issues","status":"completed",
            "rawOutput":{"result":{"content":[{"type":"text","text":"ok"}]}}}),
        ]);
        assert_eq!(other["title"], "list issues");
        assert_eq!(
            other["fields"]["toolSource"],
            json!({"key":"mcp:linear","name":"linear","kind":"integration"})
        );
        assert_eq!(
            other["fields"]["output"],
            json!([{"type":"text","text":"ok"}])
        );
    }

    #[test]
    fn long_output_keeps_its_tail() {
        let long = format!("{}end", "x".repeat(9_000));
        let item = call(&[
            json!({"sessionUpdate":"tool_call","toolCallId":"t","kind":"execute",
            "content":[{"type":"content","content":{"type":"text","text":long}}]}),
        ]);
        let output = item["fields"]["output"].as_str().unwrap();
        assert!(output.starts_with(TRUNCATED) && output.ends_with("end"));
        assert_eq!(output.len(), TRUNCATED.len() + OUTPUT_UNITS);
        assert_eq!(item["status"], "pending");
    }

    #[test]
    fn grep_lines_become_results() {
        let results = grep_results("src/a.rs:3:fn a()\n(truncated)\n", "src").unwrap();
        assert_eq!(
            results,
            [
                json!({"fileName":"src/a.rs","line":3,"preview":"fn a()"}),
                json!({"fileName":"src","preview":"(truncated)"})
            ]
        );
        assert_eq!(grep_results("no matches here at all", "src"), None);
    }
}
