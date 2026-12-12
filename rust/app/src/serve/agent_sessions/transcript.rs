//! Reads Claude and Codex transcripts into the thread an import creates, following Node's
//! `AgentSessionScanner` transcript parsing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use chrono::{DateTime, NaiveDateTime, SecondsFormat};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use super::Source;

pub(super) const MAX_IMPORTED_TRANSCRIPT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub(super) const MAX_IMPORTED_MESSAGES: usize = 200;
const MAX_IMPORT_HISTORY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_IMPORT_RECORDS: usize = 100_000;
const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;
const TRANSCRIPT_PREFIX_BYTES: usize = 32 * 1024;
const CLAUDE_SYNTHETIC_MODEL: &str = "<synthetic>";

fn strict<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Clone, Default, Deserialize)]
struct Block {
    #[serde(rename = "type", default, deserialize_with = "strict")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "strict")]
    text: Option<String>,
}

#[derive(Clone, Default, Deserialize)]
#[allow(dead_code)]
struct Message {
    #[serde(default, deserialize_with = "strict")]
    content: Option<Content>,
    #[serde(default, deserialize_with = "strict")]
    model: Option<String>,
    #[serde(default, deserialize_with = "strict")]
    role: Option<String>,
}

#[derive(Clone, Default, Deserialize)]
struct Payload {
    #[serde(default, deserialize_with = "strict")]
    id: Option<String>,
    #[serde(default, deserialize_with = "strict")]
    session_id: Option<String>,
    #[serde(rename = "type", default, deserialize_with = "strict")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "strict")]
    role: Option<String>,
    #[serde(default, deserialize_with = "strict")]
    message: Option<String>,
    #[serde(default, deserialize_with = "strict")]
    model: Option<String>,
    #[serde(default, deserialize_with = "strict")]
    cwd: Option<String>,
    #[serde(default)]
    history_base: Option<Value>,
    #[serde(default, deserialize_with = "strict")]
    content: Option<Vec<Block>>,
    #[serde(default)]
    internal_chat_message_metadata_passthrough: Option<Value>,
}

/// Fields this port does not read stay declared: Node drops a record that mistypes any of them.
#[derive(Clone, Default, Deserialize)]
#[allow(dead_code)]
pub(super) struct Record {
    #[serde(rename = "type", default, deserialize_with = "strict")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "strict")]
    id: Option<String>,
    #[serde(rename = "parentId", default)]
    parent_id: Option<String>,
    #[serde(default, deserialize_with = "strict")]
    name: Option<String>,
    #[serde(default, deserialize_with = "strict")]
    timestamp: Option<String>,
    #[serde(default, deserialize_with = "strict")]
    cwd: Option<String>,
    #[serde(rename = "sessionId", default, deserialize_with = "strict")]
    session_id: Option<String>,
    #[serde(rename = "aiTitle", default, deserialize_with = "strict")]
    ai_title: Option<String>,
    #[serde(rename = "customTitle", default, deserialize_with = "strict")]
    custom_title: Option<String>,
    #[serde(rename = "isSidechain", default, deserialize_with = "strict")]
    is_sidechain: Option<bool>,
    #[serde(rename = "isMeta", default, deserialize_with = "strict")]
    is_meta: Option<bool>,
    #[serde(rename = "isCompactSummary", default, deserialize_with = "strict")]
    is_compact_summary: Option<bool>,
    #[serde(default, deserialize_with = "strict")]
    message: Option<Message>,
    #[serde(default, deserialize_with = "strict")]
    payload: Option<Payload>,
}

impl Record {
    pub(super) fn is(&self, kind: &str) -> bool {
        self.kind.as_deref() == Some(kind)
    }

    fn payload_is(&self, kind: &str) -> bool {
        self.payload
            .as_ref()
            .is_some_and(|payload| payload.kind.as_deref() == Some(kind))
    }

    /// The selected fields' size, which stands in for Node's per-token memory reservation.
    fn cost(&self) -> u64 {
        fn text(value: &Option<String>) -> u64 {
            value.as_ref().map_or(0, |text| 64 + 2 * text.len() as u64)
        }
        fn blocks(content: &[Block]) -> u64 {
            content.iter().map(|block| 128 + text(&block.text)).sum()
        }
        let mut total = 64
            + [
                &self.kind,
                &self.timestamp,
                &self.cwd,
                &self.session_id,
                &self.ai_title,
                &self.custom_title,
            ]
            .into_iter()
            .map(text)
            .sum::<u64>();
        if let Some(message) = &self.message {
            total += text(&message.model);
            total += match &message.content {
                Some(Content::Text(content)) => 64 + 2 * content.len() as u64,
                Some(Content::Blocks(content)) => blocks(content),
                None => 0,
            };
        }
        if let Some(payload) = &self.payload {
            total += text(&payload.message) + text(&payload.cwd) + text(&payload.model);
            total += payload.content.as_deref().map_or(0, blocks);
        }
        total
    }
}

pub(super) fn decode_line(line: &str) -> Option<Record> {
    serde_json::from_str(line).ok()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Role {
    User,
    Assistant,
}

impl Role {
    pub(super) fn name(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ThreadMessage {
    pub role: Role,
    pub text: String,
    pub created_at: String,
}

#[derive(Debug)]
pub(super) struct Thread {
    pub source: Source,
    pub instance: String,
    pub session_id: String,
    pub title: String,
    pub model: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub messages: Vec<ThreadMessage>,
    pub omitted: usize,
}

pub(super) enum Parsed {
    Empty,
    Unusable,
    Thread(Thread),
}

pub(super) struct Meta<'a> {
    pub source: Source,
    pub instance: &'a str,
    pub fallback_session_id: &'a str,
    pub last_active_ms: i64,
}

#[derive(Clone, Default)]
pub(super) struct ClaudeFields {
    session_id: Option<String>,
    title: Option<String>,
    custom_title: Option<String>,
    model: Option<String>,
}

fn js_whitespace(c: char) -> bool {
    c != '\u{85}' && (c.is_whitespace() || c == '\u{feff}')
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(js_whitespace)
}

fn trim_blank_lines(text: &str) -> String {
    let leading = text
        .char_indices()
        .find(|(_, c)| !js_whitespace(*c))
        .map_or(text.len(), |(index, _)| index);
    let start = text[..leading].rfind('\n').map_or(0, |index| index + 1);
    text[start..].trim_end_matches(js_whitespace).to_owned()
}

fn extract_text(content: Option<&Content>) -> String {
    match content {
        Some(Content::Text(text)) => trim_blank_lines(text),
        Some(Content::Blocks(blocks)) => block_text(blocks),
        None => String::new(),
    }
}

fn block_text(blocks: &[Block]) -> String {
    blocks
        .iter()
        .filter(|block| {
            matches!(
                block.kind.as_deref(),
                Some("text" | "input_text" | "output_text")
            )
        })
        .map(|block| trim_blank_lines(block.text.as_deref().unwrap_or("")))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalize_timestamp(value: Option<&str>, fallback: &str) -> String {
    let Some(value) = value else {
        return fallback.to_owned();
    };
    let parsed = DateTime::parse_from_rfc3339(value)
        .map(|date| date.to_utc())
        .or_else(|_| {
            NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f").map(|date| date.and_utc())
        });
    parsed.map_or_else(
        |_| fallback.to_owned(),
        |date| date.to_rfc3339_opts(SecondsFormat::Millis, true),
    )
}

fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|date| date.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default()
}

fn codex_turn_id(metadata: Option<&Value>) -> Option<String> {
    let object = metadata?.as_object()?;
    match object.get("turn_id") {
        Some(Value::String(id)) if !js_trim(id).is_empty() => Some(id.clone()),
        _ => None,
    }
}

fn is_hidden_claude_record(record: &Record) -> bool {
    record.is_sidechain == Some(true)
        || record.is_meta == Some(true)
        || record.is_compact_summary == Some(true)
}

fn fancy(
    cell: &'static OnceLock<fancy_regex::Regex>,
    pattern: &str,
) -> &'static fancy_regex::Regex {
    cell.get_or_init(|| fancy_regex::Regex::new(pattern).unwrap())
}

fn plain(cell: &'static OnceLock<regex::Regex>, pattern: &str) -> &'static regex::Regex {
    cell.get_or_init(|| regex::Regex::new(pattern).unwrap())
}

fn leading_blocks_end(text: &str, block: &fancy_regex::Regex) -> usize {
    let mut end = 0;
    while let Ok(Some(found)) = block.find(&text[end..]) {
        if found.start() != 0 || found.end() == 0 {
            break;
        }
        end += found.end();
    }
    end
}

fn claude_ui_output_end(text: &str) -> usize {
    static PATTERN: OnceLock<fancy_regex::Regex> = OnceLock::new();
    leading_blocks_end(
        text,
        fancy(
            &PATTERN,
            r"^<(local-command-stdout|local-command-stderr|local-command-caveat|bash-stdout|bash-stderr)>[\s\S]*?</\1>\s*",
        ),
    )
}

fn command_block_end(text: &str) -> usize {
    static PATTERN: OnceLock<fancy_regex::Regex> = OnceLock::new();
    leading_blocks_end(
        text,
        fancy(
            &PATTERN,
            r"^<command-(name|message|args)>[\s\S]*?</command-\1>\s*",
        ),
    )
}

fn is_claude_shell_output(text: &str) -> bool {
    static BOTH: OnceLock<regex::Regex> = OnceLock::new();
    if text.starts_with("<bash-stderr>") {
        return text.ends_with("</bash-stderr>");
    }
    if !text.starts_with("<bash-stdout>") {
        return false;
    }
    text.ends_with("</bash-stdout>")
        || (text.ends_with("</bash-stderr>")
            && plain(&BOTH, r"</bash-stdout>\s*<bash-stderr>").is_match(text))
}

struct Visible {
    text: String,
    title_text: String,
}

fn claude_command(text: &str) -> Option<Visible> {
    static NAME: OnceLock<regex::Regex> = OnceLock::new();
    static MESSAGE: OnceLock<regex::Regex> = OnceLock::new();
    static ARGS: OnceLock<regex::Regex> = OnceLock::new();
    if !(text.starts_with("<command-name>") || text.starts_with("<command-message>")) {
        return None;
    }
    if command_block_end(text) != text.len() {
        return None;
    }
    let capture = |cell: &'static OnceLock<regex::Regex>, pattern: &str| {
        plain(cell, pattern)
            .captures(text)
            .map(|found| js_trim(&found[1]).to_owned())
    };
    let name = capture(&NAME, r"<command-name>([^<]*)</command-name>")
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            format!(
                "/{}",
                capture(&MESSAGE, r"<command-message>([^<]*)</command-message>")
                    .unwrap_or_default()
            )
        });
    let args = capture(&ARGS, r"(?s)<command-args>(.*?)</command-args>").unwrap_or_default();
    Some(Visible {
        text: if args.is_empty() {
            name
        } else {
            format!("{name} {args}")
        },
        title_text: args,
    })
}

fn claude_user_text(text: &str) -> Visible {
    static SHELL_INPUT: OnceLock<regex::Regex> = OnceLock::new();
    static INTERRUPTED: OnceLock<regex::Regex> = OnceLock::new();
    let output_end = claude_ui_output_end(text);
    if output_end == text.len()
        || text.starts_with("<task-notification>")
        || is_claude_shell_output(text)
        || plain(
            &INTERRUPTED,
            r"^\[Request interrupted by user(?: for tool use)?\]$",
        )
        .is_match(text)
    {
        return Visible {
            text: String::new(),
            title_text: String::new(),
        };
    }
    if let Some(found) = plain(&SHELL_INPUT, r"(?s)^<bash-input>(.*)</bash-input>$").captures(text)
    {
        return Visible {
            text: format!("!{}", &found[1]),
            title_text: String::new(),
        };
    }
    claude_command(text).unwrap_or_else(|| {
        let from = if output_end == 0 {
            command_block_end(text)
        } else {
            output_end
        };
        Visible {
            text: text.to_owned(),
            title_text: text[from..].to_owned(),
        }
    })
}

fn claude_visible_text(record: &Record) -> Visible {
    let text = extract_text(record.message.as_ref().and_then(|m| m.content.as_ref()));
    if record.is("user") {
        claude_user_text(&text)
    } else {
        Visible {
            title_text: text.clone(),
            text,
        }
    }
}

fn claude_title(title: Option<&str>) -> Option<String> {
    let trimmed = js_trim(title?);
    (!trimmed.is_empty() && claude_user_text(trimmed).text == trimmed).then(|| trimmed.to_owned())
}

fn fold_claude_fields(mut fields: ClaudeFields, record: &Record) -> ClaudeFields {
    if is_hidden_claude_record(record) {
        return fields;
    }
    let model = record
        .message
        .as_ref()
        .and_then(|message| message.model.as_deref())
        .map(js_trim)
        .filter(|model| !model.is_empty() && *model != CLAUDE_SYNTHETIC_MODEL);
    if let Some(id) = record
        .session_id
        .as_deref()
        .map(js_trim)
        .filter(|id| !id.is_empty())
    {
        fields.session_id = Some(id.to_owned());
    }
    if let Some(title) = claude_title(record.ai_title.as_deref()) {
        fields.title = Some(title);
    }
    if let Some(title) = &record.custom_title {
        fields.custom_title = claude_title(Some(title));
    }
    if let Some(model) = model {
        fields.model = Some(model.to_owned());
    }
    fields
}

#[cfg(test)]
fn claude_fields(records: &[Record]) -> ClaudeFields {
    records
        .iter()
        .fold(ClaudeFields::default(), fold_claude_fields)
}

fn derive_title(source: Source, text: &str) -> Option<String> {
    static CODEX_PREAMBLE: OnceLock<fancy_regex::Regex> = OnceLock::new();
    static WAKE: OnceLock<regex::Regex> = OnceLock::new();
    let request = if source == Source::Codex {
        let pattern = fancy(
            &CODEX_PREAMBLE,
            r"^(?:\s*(?:<(recommended_plugins|environment_context|user_instructions|INSTRUCTIONS|in-app-browser-context|external_codex_apps_open_page)(?:\s[^>]*)?>[\s\S]*?</\1>|# AGENTS\.md instructions\b[^\n]*|## My request for Codex:))+",
        );
        match pattern.find(text) {
            Ok(Some(found)) if found.start() == 0 => &text[found.end()..],
            _ => text,
        }
    } else {
        text
    };
    let request =
        plain(&WAKE, r"^\s*<wake(?:\s[^>]*)?>([\s\S]*?)(?:</wake>|$)").replace(request, "${1}");
    let line = js_trim(&request).split('\n').next().unwrap_or("");
    if line.encode_utf16().count() <= 100 {
        return Some(js_trim(line).to_owned()).filter(|title| !title.is_empty());
    }
    let mut title = String::new();
    let mut length = 0;
    for segment in line.graphemes(true) {
        let units = segment.encode_utf16().count();
        if length + units > 100 {
            break;
        }
        title.push_str(segment);
        length += units;
    }
    Some(js_trim(&title).to_owned()).filter(|title| !title.is_empty())
}

pub(super) struct HistoryBase {
    pub thread_id: String,
    pub end_byte_offset: u64,
}

pub(super) fn codex_history_base(records: &[Record]) -> Option<HistoryBase> {
    let base = records
        .iter()
        .find(|record| record.is("session_meta"))?
        .payload
        .as_ref()?
        .history_base
        .as_ref()?
        .as_object()?;
    let thread_id = base.get("thread_id")?.as_str()?.to_owned();
    let offset = base.get("end_byte_offset")?.as_f64()?;
    (offset.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&offset)).then_some(
        HistoryBase {
            thread_id,
            end_byte_offset: offset as u64,
        },
    )
}

/// Codex appends an entry per rename; like Codex, the newest nonempty name wins.
pub(super) fn parse_codex_thread_names(contents: &str) -> HashMap<String, String> {
    #[derive(Deserialize)]
    struct Entry {
        id: String,
        thread_name: String,
    }
    let mut names = HashMap::new();
    for line in contents.split('\n') {
        if let Ok(entry) = serde_json::from_str::<Entry>(line) {
            let name = js_trim(&entry.thread_name);
            if !name.is_empty() {
                names.insert(entry.id, name.to_owned());
            }
        }
    }
    names
}

#[derive(Clone)]
struct Retained {
    message: ThreadMessage,
    codex_response_user: bool,
    seq: usize,
}

struct State {
    source: Source,
    messages: VecDeque<Retained>,
    first_user: Option<Retained>,
    derived_title: Option<String>,
    bare_command_title: Option<String>,
    has_assistant: bool,
    conversation_count: usize,
    next_seq: usize,
}

impl State {
    fn retain(&mut self, message: ThreadMessage, codex_response_user: bool, title_text: &str) {
        let retained = Retained {
            seq: self.next_seq,
            message,
            codex_response_user,
        };
        self.next_seq += 1;
        let user = retained.message.role == Role::User;
        if self.first_user.is_none() && user {
            self.first_user = Some(retained.clone());
        }
        if self.derived_title.is_none() && user {
            self.derived_title = derive_title(self.source, title_text);
            if self.bare_command_title.is_none() {
                self.bare_command_title = derive_title(self.source, &retained.message.text);
            }
        }
        self.has_assistant |= retained.message.role == Role::Assistant;
        self.conversation_count += 1;
        self.messages.push_back(retained);
        if self.messages.len() > MAX_IMPORTED_MESSAGES {
            self.messages.pop_front();
        }
    }

    fn has_matching_codex_event_in_turn(&self, text: &str) -> bool {
        let comparison = js_trim(text);
        for message in self.messages.iter().rev() {
            if message.message.role == Role::Assistant {
                return false;
            }
            if message.message.role == Role::User
                && !message.codex_response_user
                && js_trim(&message.message.text) == comparison
            {
                return true;
            }
        }
        false
    }
}

fn canonical_codex_response_users(records: &[Record]) -> HashSet<usize> {
    struct ResponseUser {
        index: usize,
        turn_id: String,
        text: String,
    }
    fn finish(
        canonical: &mut HashSet<usize>,
        texts: &mut HashSet<String>,
        users: &mut Vec<ResponseUser>,
    ) {
        let turns: HashSet<&str> = users
            .iter()
            .filter(|user| texts.contains(&user.text))
            .map(|user| user.turn_id.as_str())
            .collect();
        let found: Vec<usize> = users
            .iter()
            .filter(|user| turns.contains(user.turn_id.as_str()))
            .map(|user| user.index)
            .collect();
        canonical.extend(found);
        texts.clear();
        users.clear();
    }
    let mut canonical = HashSet::new();
    let mut texts = HashSet::new();
    let mut users = Vec::new();
    for (index, record) in records.iter().enumerate() {
        let message = record.is("response_item") && record.payload_is("message");
        let payload = record.payload.as_ref();
        let role = payload.and_then(|payload| payload.role.as_deref());
        if message && role == Some("assistant") {
            finish(&mut canonical, &mut texts, &mut users);
            continue;
        }
        if record.is("event_msg") && record.payload_is("user_message") {
            let text = js_trim(payload.and_then(|p| p.message.as_deref()).unwrap_or(""));
            if !text.is_empty() {
                texts.insert(text.to_owned());
            }
            continue;
        }
        if message
            && role == Some("user")
            && let Some(payload) = payload
        {
            let turn_id = codex_turn_id(payload.internal_chat_message_metadata_passthrough.as_ref());
            let text = block_text(payload.content.as_deref().unwrap_or(&[]));
            if let Some(turn_id) = turn_id
                && !text.is_empty()
            {
                users.push(ResponseUser {
                    index,
                    turn_id,
                    text: js_trim(&text).to_owned(),
                });
            }
        }
    }
    finish(&mut canonical, &mut texts, &mut users);
    canonical
}

pub(super) fn parse_records(
    meta: &Meta,
    records: &[Record],
    claude: &ClaudeFields,
    dropped: usize,
) -> Parsed {
    let fallback = iso(meta.last_active_ms);
    let codex = meta.source == Source::Codex;
    let mut session_id = if codex {
        String::new()
    } else {
        claude
            .session_id
            .clone()
            .unwrap_or_else(|| meta.fallback_session_id.to_owned())
    };
    let mut model = claude.model.clone();
    let mut state = State {
        source: meta.source,
        messages: VecDeque::new(),
        first_user: None,
        derived_title: None,
        bare_command_title: None,
        has_assistant: false,
        conversation_count: 0,
        next_seq: 0,
    };
    let canonical = if codex {
        canonical_codex_response_users(records)
    } else {
        HashSet::new()
    };
    let (mut synthetic_reply, mut model_reply, mut has_codex_session) = (false, false, false);

    for (index, record) in records.iter().enumerate() {
        let created_at = || normalize_timestamp(record.timestamp.as_deref(), &fallback);
        if !codex {
            if is_hidden_claude_record(record) || !(record.is("user") || record.is("assistant")) {
                continue;
            }
            let visible = claude_visible_text(record);
            if visible.text.is_empty() {
                continue;
            }
            let role = if record.is("user") {
                Role::User
            } else {
                Role::Assistant
            };
            if role == Role::Assistant {
                let synthetic = record
                    .message
                    .as_ref()
                    .and_then(|message| message.model.as_deref())
                    .map(js_trim)
                    == Some(CLAUDE_SYNTHETIC_MODEL);
                if synthetic {
                    synthetic_reply = true;
                } else {
                    model_reply = true;
                }
            }
            let message = ThreadMessage {
                role,
                text: visible.text,
                created_at: created_at(),
            };
            state.retain(message, false, &visible.title_text);
            continue;
        }

        let payload = record.payload.as_ref();
        if record.is("session_meta") {
            let named = |id: Option<&String>| {
                id.map(|id| js_trim(id))
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
            };
            let id = named(payload.and_then(|p| p.id.as_ref()))
                .or_else(|| named(payload.and_then(|p| p.session_id.as_ref())));
            if let Some(id) = id
                && !has_codex_session
            {
                session_id = id;
                has_codex_session = true;
            }
            continue;
        }
        if record.is("turn_context")
            && let Some(name) = payload
                .and_then(|p| p.model.as_deref())
                .map(js_trim)
                .filter(|name| !name.is_empty())
        {
            model = Some(name.to_owned());
            continue;
        }
        if record.is("event_msg") && record.payload_is("user_message") {
            let text = payload.and_then(|p| p.message.clone()).unwrap_or_default();
            if js_trim(&text).is_empty() {
                continue;
            }
            for position in (0..state.messages.len()).rev() {
                let message = &state.messages[position];
                if message.message.role == Role::Assistant {
                    break;
                }
                if message.codex_response_user && js_trim(&message.message.text) == js_trim(&text) {
                    if state.first_user.as_ref().map(|first| first.seq) == Some(message.seq) {
                        state.first_user = None;
                    }
                    state.messages.remove(position);
                    state.conversation_count -= 1;
                    break;
                }
            }
            let message = ThreadMessage {
                role: Role::User,
                text: text.clone(),
                created_at: created_at(),
            };
            state.retain(message, false, &text);
            continue;
        }
        let Some(payload) = payload else { continue };
        if !(record.is("response_item") && payload.kind.as_deref() == Some("message")) {
            continue;
        }
        let role = match payload.role.as_deref() {
            Some("user") => Role::User,
            Some("assistant") => Role::Assistant,
            _ => continue,
        };
        let text = block_text(payload.content.as_deref().unwrap_or(&[]));
        if text.is_empty() {
            continue;
        }
        if role == Role::User
            && (canonical.contains(&index) || state.has_matching_codex_event_in_turn(&text))
        {
            continue;
        }
        let message = ThreadMessage {
            role,
            text: text.clone(),
            created_at: created_at(),
        };
        state.retain(message, role == Role::User, &text);
    }

    if state.messages.is_empty() && dropped == 0 {
        return Parsed::Empty;
    }
    let claude_source = meta.source == Source::Claude;
    let Some(first_user) = state.first_user.clone() else {
        return Parsed::Unusable;
    };
    if js_trim(&session_id).is_empty()
        || (claude_source && state.derived_title.is_none() && !state.has_assistant)
        || (claude_source && dropped == 0 && synthetic_reply && !model_reply)
    {
        return Parsed::Unusable;
    }
    let mut retained: Vec<ThreadMessage> = state
        .messages
        .iter()
        .map(|retained| retained.message.clone())
        .collect();
    if !state
        .messages
        .iter()
        .any(|retained| retained.seq == first_user.seq)
    {
        let from = retained.len().saturating_sub(MAX_IMPORTED_MESSAGES - 1);
        let tail = retained.split_off(from);
        retained = std::iter::once(first_user.message).chain(tail).collect();
    }
    let created_at = retained
        .first()
        .map_or_else(|| fallback.clone(), |message| message.created_at.clone());
    let omitted = (state.conversation_count + dropped).saturating_sub(retained.len());
    Parsed::Thread(Thread {
        source: meta.source,
        instance: meta.instance.to_owned(),
        session_id,
        title: claude
            .custom_title
            .clone()
            .or_else(|| claude.title.clone())
            .or(state.derived_title)
            .or(state.bare_command_title)
            .unwrap_or_else(|| "Imported thread".to_owned()),
        model,
        created_at,
        updated_at: fallback,
        messages: retained,
        omitted,
    })
}

/// Node's `parseAgentSessionTranscript`: a whole transcript read into memory.
#[cfg(test)]
pub(super) fn parse_transcript(meta: &Meta, contents: &str) -> Option<Thread> {
    let trimmed = contents.strip_suffix('\n').unwrap_or(contents);
    let lines: Vec<&str> = trimmed.split('\n').take(MAX_IMPORT_RECORDS + 1).collect();
    if lines.len() > MAX_IMPORT_RECORDS {
        return None;
    }
    let records: Vec<Record> = lines.into_iter().filter_map(decode_line).collect();
    let claude = if meta.source == Source::Claude {
        claude_fields(&records)
    } else {
        ClaudeFields::default()
    };
    match parse_records(meta, &records, &claude, 0) {
        Parsed::Thread(thread) => Some(thread),
        _ => None,
    }
}

fn extract_decoded_cwd(record: &Record) -> Option<String> {
    let trimmed = |value: &Option<String>| {
        value
            .as_deref()
            .map(js_trim)
            .filter(|cwd| !cwd.is_empty())
            .map(str::to_owned)
    };
    trimmed(&record.cwd).or_else(|| trimmed(&record.payload.as_ref()?.cwd))
}

fn should_retain(source: Source, record: &Record) -> bool {
    if source == Source::Claude {
        return !is_hidden_claude_record(record)
            && (record.is("user") || record.is("assistant"))
            && !claude_visible_text(record).text.is_empty();
    }
    if extract_decoded_cwd(record).is_some() {
        return true;
    }
    let role = record.payload.as_ref().and_then(|p| p.role.as_deref());
    record.is("session_meta")
        || record.is("turn_context")
        || (record.is("event_msg") && record.payload_is("user_message"))
        || (record.is("response_item")
            && record.payload_is("message")
            && matches!(role, Some("user" | "assistant")))
}

/// The import shows only the first user message and the latest messages, so a long Claude
/// session holds just those and counts the rest as dropped.
#[derive(Default)]
struct ClaudeWindow {
    recent: VecDeque<(usize, Record, u64)>,
    first_user: Option<(usize, Record)>,
    dropped: usize,
    next: usize,
}

impl ClaudeWindow {
    /// Takes a record `should_retain` kept; returns the bytes it released.
    fn push(&mut self, record: Record, bytes: u64) -> u64 {
        let seq = self.next;
        self.next += 1;
        if self.first_user.is_none() && record.is("user") {
            self.first_user = Some((seq, record.clone()));
        }
        self.recent.push_back((seq, record, bytes));
        if self.recent.len() <= MAX_IMPORTED_MESSAGES {
            return 0;
        }
        let Some((evicted, _, bytes)) = self.recent.pop_front() else {
            return 0;
        };
        if self.first_user.as_ref().map(|first| first.0) == Some(evicted) {
            return 0;
        }
        self.dropped += 1;
        bytes
    }

    fn records(self) -> (Vec<Record>, usize) {
        let held = self.recent;
        let missing = self
            .first_user
            .filter(|(seq, _)| !held.iter().any(|(held, _, _)| held == seq));
        let records = missing
            .into_iter()
            .map(|(_, record)| record)
            .chain(held.into_iter().map(|(_, record, _)| record))
            .collect();
        (records, self.dropped)
    }
}

#[derive(Clone, PartialEq, Debug)]
pub(super) struct Identity {
    pub file_path: String,
    pub size: u64,
    pub mtime_ms: Option<i64>,
    pub device: u64,
    pub inode: Option<String>,
    pub birthtime_ms: Option<i64>,
}

fn system_time_ms(time: std::io::Result<std::time::SystemTime>) -> Option<i64> {
    let time = time.ok()?;
    Some(match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => after.as_millis() as i64,
        Err(before) => -(before.duration().as_millis() as i64),
    })
}

fn file_ids(file: &fs::File, metadata: &fs::Metadata) -> (u64, Option<String>) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = file;
        (metadata.dev(), Some(metadata.ino().to_string()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let _ = metadata;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return (0, None);
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        (
            u64::from(info.dwVolumeSerialNumber),
            Some(index.to_string()),
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, metadata);
        (0, None)
    }
}

pub(super) fn file_identity(file: &fs::File, path: &Path) -> Option<Identity> {
    let metadata = file.metadata().ok()?;
    let (device, inode) = file_ids(file, &metadata);
    Some(Identity {
        file_path: path.to_string_lossy().into_owned(),
        size: metadata.len(),
        mtime_ms: system_time_ms(metadata.modified()),
        device,
        inode,
        birthtime_ms: system_time_ms(metadata.created()),
    })
}

pub(super) fn path_identity(path: &Path) -> Option<Identity> {
    let file = fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    file_identity(&file, path)
}

pub(super) fn is_compressed(path: &Path) -> bool {
    path.to_string_lossy().ends_with(".jsonl.zst")
}

pub(super) struct Snapshot {
    pub records: Vec<Record>,
    pub dropped: usize,
    pub cwd: Option<String>,
    pub claude: ClaudeFields,
    pub history_bytes: u64,
}

pub(super) struct Prefix {
    pub end_byte_offset: u64,
    pub history_bytes: u64,
}

/// Reads one transcript, or up to `prefix.end_byte_offset` of a Codex rollout another one inherits.
/// None when it changed while being read or goes over a budget.
pub(super) fn read_transcript(
    path: &Path,
    expected: &Identity,
    source: Source,
    decompression_remaining: &mut u64,
    prefix: Option<Prefix>,
) -> Option<Snapshot> {
    let compressed = is_compressed(path);
    let read_to_end = compressed && prefix.is_none();
    let read_bytes = prefix.as_ref().map_or_else(
        || {
            if compressed {
                MAX_IMPORTED_TRANSCRIPT_BYTES.min(*decompression_remaining)
            } else {
                expected.size
            }
        },
        |prefix| prefix.end_byte_offset,
    );
    if (!compressed && read_bytes > expected.size) || read_bytes > MAX_IMPORTED_TRANSCRIPT_BYTES {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    if file_identity(&file, path).as_ref() != Some(expected) {
        return None;
    }
    let mut reader: Box<dyn Read> = if compressed {
        Box::new(zstd::stream::read::Decoder::new(file.try_clone().ok()?).ok()?)
    } else {
        Box::new(file.try_clone().ok()?)
    };

    let mut history_bytes = prefix.as_ref().map_or(0, |prefix| prefix.history_bytes);
    let mut records = Vec::new();
    let mut window = ClaudeWindow::default();
    let mut cwd = None;
    let mut claude = ClaudeFields::default();
    let mut line: Vec<u8> = Vec::new();
    let mut started = false;
    let mut finish = |line: &mut Vec<u8>| -> bool {
        let decoded = decode_line(&String::from_utf8_lossy(line));
        line.clear();
        let Some(record) = decoded else { return true };
        let cost = record.cost();
        if history_bytes + cost > MAX_IMPORT_HISTORY_BYTES {
            return false;
        }
        if cwd.is_none() {
            cwd = extract_decoded_cwd(&record);
        }
        if source == Source::Claude {
            claude = fold_claude_fields(std::mem::take(&mut claude), &record);
        }
        if should_retain(source, &record) {
            if source == Source::Claude {
                history_bytes += cost - window.push(record, cost);
            } else {
                records.push(record);
                history_bytes += cost;
            }
        }
        records.len() <= MAX_IMPORT_RECORDS
    };

    let mut bytes_read: u64 = 0;
    let mut chunk = vec![0u8; TRANSCRIPT_PREFIX_BYTES];
    while bytes_read < read_bytes {
        let wanted = (read_bytes - bytes_read).min(TRANSCRIPT_PREFIX_BYTES as u64) as usize;
        let got = match reader.read(&mut chunk[..wanted]) {
            Ok(0) => {
                if read_to_end {
                    break;
                }
                return None;
            }
            Ok(got) => got,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        bytes_read += got as u64;
        if compressed {
            *decompression_remaining = decompression_remaining.saturating_sub(got as u64);
        }
        let mut start = 0;
        while start < got {
            let newline = memchr::memchr(b'\n', &chunk[start..got]).map(|index| start + index);
            let end = newline.unwrap_or(got);
            started = true;
            line.extend_from_slice(&chunk[start..end]);
            if line.len() > MAX_LINE_BYTES {
                return None;
            }
            let Some(newline) = newline else { break };
            if !finish(&mut line) {
                return None;
            }
            started = false;
            start = newline + 1;
        }
    }
    if read_to_end && bytes_read == read_bytes {
        let mut next = [0u8; 1];
        if matches!(reader.read(&mut next), Ok(1)) {
            return None;
        }
    }
    if started && !finish(&mut line) {
        return None;
    }
    if file_identity(&file, path).as_ref() != Some(expected) {
        return None;
    }
    let (records, dropped) = if source == Source::Claude {
        window.records()
    } else {
        (records, 0)
    };
    Some(Snapshot {
        records,
        dropped,
        cwd,
        claude,
        history_bytes,
    })
}
