//! Claude's tool calls as work items, in the shape Node's `ClaudeAdapterV2` records them.
//! Subagent frames, `Agent` launches and task lists are not covered.
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// Node's `MAX_DETAIL_STRING_BYTES`, its storage bound for diffs.
const MAX_DIFF_BYTES: usize = 32_768;
const WEB_FETCH_SNIPPET_UNITS: usize = 8_000;

struct Call {
    name: String,
    input: Value,
    presentation: Map<String, Value>,
}

/// The calls of one turn that still wait for their result.
#[derive(Default)]
pub(super) struct Calls(HashMap<String, Call>);

impl Calls {
    /// The items one root `assistant` or `user` frame starts or settles.
    pub(super) fn record(&mut self, row: &Value) -> Vec<Value> {
        let blocks = row["message"]["content"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let mut items = Vec::new();
        if row["type"] == "assistant" {
            for block in blocks {
                let (Some(id), Some(name), Some(input)) = (
                    block["id"].as_str(),
                    block["name"].as_str(),
                    block.get("input"),
                ) else {
                    continue;
                };
                if name == "Agent" {
                    continue;
                }
                let call = Call {
                    name: name.into(),
                    input: input.clone(),
                    presentation: presentation(row, id, name),
                };
                items.push(item(id, &call, None, "in_progress", None));
                self.0.insert(id.into(), call);
            }
        }
        let results = || {
            blocks
                .iter()
                .filter(|block| block["tool_use_id"].is_string())
        };
        // The structured result belongs to the frame, so it is only usable with a single result.
        let structured = row
            .get("tool_use_result")
            .filter(|_| row["type"] == "user" && results().count() == 1);
        for block in results() {
            let Some(id) = block["tool_use_id"].as_str() else {
                continue;
            };
            let Some(call) = self.0.remove(id) else {
                continue;
            };
            let not_run = row["tool_result_meta"]
                .as_array()
                .and_then(|meta| meta.iter().find(|meta| meta["id"] == id))
                .and_then(|meta| meta["non_execution_kind"].as_str());
            let status = match not_run {
                Some(kind @ ("cancelled" | "interrupted")) => kind,
                _ if is_error(block) => "failed",
                _ => "completed",
            };
            items.push(item(
                id,
                &call,
                Some((block.get("content"), structured)),
                status,
                not_run,
            ));
        }
        items
    }
}

fn is_error(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("tool_result" | "mcp_tool_result") => block["is_error"] == true,
        _ => block["content"]["type"]
            .as_str()
            .is_some_and(|kind| kind.ends_with("_tool_result_error")),
    }
}

type Outcome<'a> = (Option<&'a Value>, Option<&'a Value>);

fn item(
    id: &str,
    call: &Call,
    outcome: Option<Outcome>,
    status: &str,
    not_run: Option<&str>,
) -> Value {
    let normalized: String = call
        .name
        .to_lowercase()
        .chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '_' | '-'))
        .collect();
    let item_type = match normalized.as_str() {
        "bash" => "command_execution",
        "edit" | "multiedit" | "notebookedit" | "write" => "file_change",
        "webfetch" | "websearch" => "web_search",
        _ => "dynamic_tool",
    };
    let mut output = outcome.and_then(|(content, structured)| output_value(content, structured));
    // Only the server may attach an MCP app to a result; one an MCP server wrote is demoted.
    if call.name.starts_with("mcp__")
        && let Some(value) = &output
        && crate::serve::compact_tool_output(value.clone(), None)
            .is_some_and(|compact| !compact["t3McpApp"].is_null())
    {
        output = Some(json!({"result": value}));
    }
    let mut fields = Map::new();
    match item_type {
        "command_execution" => {
            fields.insert(
                "input".into(),
                first_text(&call.input, &["command", "cmd", "script"])
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{}: {}", call.name, stringify(&call.input)))
                    .into(),
            );
            let text = command_text(output.as_ref(), outcome);
            if !text.is_empty() {
                fields.insert("output".into(), text.into());
            }
        }
        "file_change" => {
            let name = first_text(
                &call.input,
                &["file_path", "notebook_path", "path", "filename", "fileName"],
            )
            .map_or_else(|| format!("{} result", call.name), str::to_owned);
            fields.insert("fileName".into(), name.into());
            let diff = outcome
                .and_then(|(_, structured)| patch(structured?))
                .unwrap_or_else(|| output.as_ref().map(stringify).unwrap_or_default());
            if !diff.is_empty() {
                fields.insert(
                    "diffStr".into(),
                    crate::serve::truncate_detail(&diff, MAX_DIFF_BYTES).into(),
                );
            }
        }
        "web_search" => web_search(&mut fields, &normalized, &call.input, output.as_ref()),
        _ => {
            for key in ["toolIcon", "toolSource"] {
                if let Some(value) = call.presentation.get(key) {
                    fields.insert(key.into(), value.clone());
                }
            }
            fields.insert("toolName".into(), call.name.clone().into());
            if let Some(path) = read_path(&normalized, &call.input)
                && path.encode_utf16().count() <= 4096
                && !path.contains(['\r', '\n'])
                && crate::migrations::viewed_image(path)
            {
                fields.insert("viewedImagePath".into(), path.into());
            }
            fields.insert("input".into(), call.input.clone());
            if let Some(mut value) = output {
                crate::migrations::strip_output_images(&mut value);
                fields.insert("output".into(), value);
            }
        }
    }
    if let Some(kind) = not_run {
        fields.insert("toolNonExecutionKind".into(), kind.into());
    }
    json!({"id": id, "type": "tool", "item_type": item_type, "status": status,
        "title": title(call, &normalized), "fields": fields})
}

fn first_text<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        input[*key]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    })
}

fn stringify(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

/// Node's `claudeNativeToolOutputValue`: the structured result when the frame has one.
fn output_value(content: Option<&Value>, structured: Option<&Value>) -> Option<Value> {
    let Some(structured) = structured else {
        return content.cloned();
    };
    if crate::migrations::has_output_image(structured) {
        return Some(structured.clone());
    }
    let empty = structured.as_array().is_some_and(Vec::is_empty)
        || structured.as_object().is_some_and(Map::is_empty);
    if empty || structured.is_null() {
        return content.cloned();
    }
    match content {
        Some(content) if crate::migrations::has_output_image(content) => {
            Some(json!({"content": content, "structuredContent": structured}))
        }
        _ => Some(structured.clone()),
    }
}

fn command_text(output: Option<&Value>, outcome: Option<Outcome>) -> String {
    let Some(output) = output else {
        return String::new();
    };
    let (stdout, stderr) = (output["stdout"].as_str(), output["stderr"].as_str());
    if stdout.is_none() && stderr.is_none() {
        return stringify(output);
    }
    let [out, err] =
        [stdout, stderr].map(|text| text.filter(|text| !text.trim().is_empty()).unwrap_or(""));
    // Claude trims each stream's trailing newline, so stderr may need one to start its line.
    let join = if !out.is_empty() && !err.is_empty() && !out.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    let text = format!("{out}{join}{err}");
    match outcome {
        Some((Some(content), Some(_))) if text.is_empty() => {
            let parts: Vec<&str> = content
                .as_array()
                .into_iter()
                .flatten()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect();
            if parts.iter().all(|part| part.is_empty()) {
                stringify(content)
            } else {
                parts.join("\n")
            }
        }
        _ => text,
    }
}

/// The unified diff of an Edit or Write result, as jsdiff's `formatPatch` writes it.
fn patch(result: &Value) -> Option<String> {
    let path = result["filePath"].as_str()?;
    let mut hunks = Vec::new();
    for hunk in result["structuredPatch"].as_array()? {
        let number = |key: &str| hunk[key].as_i64();
        let (mut old, old_lines) = (number("oldStart")?, number("oldLines")?);
        let (mut new, new_lines) = (number("newStart")?, number("newLines")?);
        // A zero-length side starts one line earlier in the unified format.
        old -= i64::from(old_lines == 0);
        new -= i64::from(new_lines == 0);
        hunks.push(format!("@@ -{old},{old_lines} +{new},{new_lines} @@"));
        for line in hunk["lines"].as_array()? {
            hunks.push(line.as_str()?.to_owned());
        }
    }
    let mut old_path = path;
    if hunks.is_empty()
        && result["type"] == "create"
        && let Some(content) = result["content"]
            .as_str()
            .filter(|content| !content.is_empty())
    {
        old_path = "/dev/null";
        let lines = content.split_inclusive('\n');
        hunks.push(format!("@@ -0,0 +1,{} @@", lines.clone().count()));
        hunks.extend(lines.map(|line| format!("+{}", line.strip_suffix('\n').unwrap_or(line))));
        if !content.ends_with('\n') {
            hunks.push("\\ No newline at end of file".into());
        }
    }
    if hunks.is_empty() {
        return Some(String::new());
    }
    Some(format!(
        "--- {}\n+++ {}\n{}\n",
        quote_path(old_path),
        quote_path(path),
        hunks.join("\n")
    ))
}

/// `quoteGitPatchPath` from `packages/shared/src/gitPatchPath.ts`.
pub(super) fn quote_path(path: &str) -> String {
    let mut body = String::new();
    let mut quoting = false;
    for ch in path.chars() {
        let escape = match ch {
            '\x07' => Some("\\a"),
            '\x08' => Some("\\b"),
            '\t' => Some("\\t"),
            '\n' => Some("\\n"),
            '\x0b' => Some("\\v"),
            '\x0c' => Some("\\f"),
            '\r' => Some("\\r"),
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            _ => None,
        };
        if let Some(escape) = escape {
            body.push_str(escape);
        } else if ch < ' ' || ch == '\x7f' {
            body.push_str(&format!("\\{:03o}", ch as u32));
        } else {
            body.push(ch);
            continue;
        }
        quoting = true;
    }
    if quoting { format!("\"{body}\"") } else { body }
}

fn web_search(fields: &mut Map<String, Value>, name: &str, input: &Value, output: Option<&Value>) {
    let found = output.filter(|output| {
        output["query"].is_string()
            && output["results"].is_array()
            && output["durationSeconds"].is_number()
    });
    let pattern = first_text(input, &["query", "url", "pattern"])
        .or_else(|| found?["query"].as_str())
        .filter(|pattern| !pattern.trim().is_empty());
    if let Some(pattern) = pattern {
        fields.insert("patterns".into(), json!([pattern]));
    }
    let results: Vec<Value> = found
        .and_then(|found| found["results"].as_array())
        .into_iter()
        .flatten()
        .flat_map(|result| result["content"].as_array().into_iter().flatten())
        .map(|content| json!({"title": content["title"], "url": content["url"]}))
        .collect();
    let text = output.map(stringify).unwrap_or_default();
    if !results.is_empty() {
        fields.insert("results".into(), results.into());
    } else if name == "webfetch" && !text.trim().is_empty() {
        let mut units = 0;
        let snippet: String = text
            .chars()
            .take_while(|ch| {
                units += ch.len_utf16();
                units <= WEB_FETCH_SNIPPET_UNITS
            })
            .collect();
        let mut result = json!({"snippet": snippet});
        if let Some(url) = first_text(input, &["url"]) {
            result = json!({"url": url, "snippet": result["snippet"]});
        }
        fields.insert("results".into(), json!([result]));
    }
}

fn read_path<'a>(name: &str, input: &'a Value) -> Option<&'a str> {
    matches!(name, "read" | "read file")
        .then(|| first_text(input, &["file_path", "path"]))
        .flatten()
}

fn title(call: &Call, name: &str) -> Option<String> {
    if let Some(path) = read_path(name, &call.input) {
        return Some(format!("Read {path}"));
    }
    if matches!(name, "grep" | "glob" | "ls")
        && let Some(label) = search_label(&call.input)
    {
        return Some(label);
    }
    if call.name == "Skill"
        && let Some(skill) = first_text(&call.input, &["skill"])
    {
        return Some(format!("Skill: {skill}"));
    }
    call.presentation
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// `formatSearchToolLabel` from `packages/shared/src/toolActivity.ts`.
pub(super) fn search_label(input: &Value) -> Option<String> {
    let query = first_text(
        input,
        &["pattern", "query", "searchTerm", "regex", "grep", "needle"],
    );
    let glob = first_text(
        input,
        &[
            "glob",
            "globPattern",
            "glob_pattern",
            "include",
            "filePattern",
            "file_pattern",
        ],
    );
    let target = first_text(
        input,
        &[
            "path",
            "target_directory",
            "targetDirectory",
            "directory",
            "cwd",
            "root",
        ],
    )
    .and_then(|path| {
        path.split(['/', '\\'])
            .rfind(|part| !part.is_empty() && *part != ".")
    });
    Some(match (query, glob, target) {
        (Some(query), _, Some(target)) => format!("Searched {query} in {target}"),
        (_, Some(glob), Some(target)) => format!("Searched files {glob} in {target}"),
        (_, Some(glob), None) => format!("Searched files {glob}"),
        (Some(query), None, None) => format!("Searched {query}"),
        (None, None, Some(target)) => format!("Searched in {target}"),
        (None, None, None) => return None,
    })
}

/// `normalizeMcpText`: one line of at most `max` UTF-16 units.
fn text(value: &str, max: usize) -> Option<String> {
    let text = value.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty() && text.encode_utf16().count() <= max).then_some(text)
}

/// `mcpToolPresentation`, fed by the frame's `tool_use_meta` when Claude sends one.
fn presentation(row: &Value, id: &str, name: &str) -> Map<String, Value> {
    let name = name
        .strip_prefix("mcp__claude_ai_")
        .map_or_else(|| name.to_owned(), |rest| format!("mcp__{rest}"));
    let meta = row["tool_use_meta"]
        .as_array()
        .and_then(|meta| meta.iter().find(|meta| meta["id"] == id));
    let field = |key: &str| meta.and_then(|meta| meta[key].as_str());
    let qualified = name
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("mcp__"))
        .and_then(|_| {
            let rest = &name[5..];
            // The server is the shortest non-empty prefix before `__`, the tool what follows it.
            let at = rest
                .char_indices()
                .skip(1)
                .find(|(at, _)| rest[*at..].starts_with("__"))?
                .0;
            (rest.len() > at + 2).then(|| (&rest[..at], &rest[at + 2..]))
        });
    let display = field("server_display_name");
    let server = qualified
        .map(|(server, _)| server)
        .or(display)
        .and_then(|server| text(server, 160));
    let tool = text(qualified.map_or(name.as_str(), |(_, tool)| tool), 160);
    // T3's own tools are labelled by the client.
    if tool.is_some()
        && server.as_deref().is_some_and(|server| {
            matches!(
                server.to_ascii_lowercase().as_str(),
                "t3-code" | "t3_code" | "t3code"
            )
        })
    {
        return Map::new();
    }
    mcp_presentation(
        server,
        tool,
        field("display_name"),
        display,
        field("icon_url"),
        None,
    )
}

/// `mcpToolPresentation` for a tool that is not one of T3's own.
pub(super) fn mcp_presentation(
    server: Option<String>,
    tool: Option<String>,
    title: Option<&str>,
    display: Option<&str>,
    logo: Option<&str>,
    source: Option<&Value>,
) -> Map<String, Value> {
    let spaced = |value: &str| {
        text(
            &value
                .split(['_', '-'])
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" "),
            160,
        )
    };
    let url = |value: Option<&str>| {
        value
            .filter(|url| url.encode_utf16().count() <= 4096)
            .and_then(|url| url::Url::parse(url).ok())
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.as_str().len() <= 4096)
    };
    let sent = |key: &str| source.and_then(|source| source[key].as_str());
    let mut result = Map::new();
    let title = title
        .and_then(|title| text(title, 160))
        .or_else(|| spaced(tool.as_deref().filter(|_| server.is_some())?));
    if let Some(title) = title {
        result.insert("title".into(), title.into());
    }
    let Some(server) = server else { return result };
    let name = display
        .and_then(|name| text(name, 160))
        .or_else(|| text(sent("name")?, 160))
        .or_else(|| spaced(&server))
        .unwrap_or_else(|| server.clone());
    let mut source = json!({"key": format!("mcp:{}", server.to_lowercase()), "name": name, "kind": "integration"});
    if let Some(logo) = url(logo).or_else(|| url(sent("logoUrl"))) {
        let mut icon = json!({"_tag": "themed-logo", "logoUrl": logo.as_str()});
        if let Some(dark) = url(sent("logoUrlDark")) {
            icon["logoUrlDark"] = dark.as_str().into();
        }
        source["icon"] = icon.clone();
        result.insert("toolIcon".into(), icon);
    }
    result.insert("toolSource".into(), source);
    result
}
