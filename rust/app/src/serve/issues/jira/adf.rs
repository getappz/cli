//! Node's `issue-tracker-jira/adf.ts`: Jira's rich text to and from the markdown every client
//! edits. Writing produces only nodes Jira's schema accepts where markdown put them, since Jira
//! refuses a whole document over one bad node.
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag};
use serde_json::{Value, json};

const ATTACHMENT: &str = "_(attachment, open in Jira to view)_";

fn children(node: &Value) -> impl Iterator<Item = &Value> {
    node["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|child| child["type"].is_string())
}

fn attr<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    node["attrs"][key]
        .as_str()
        .filter(|value| !value.is_empty())
}

fn number(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// Jira's literal characters that markdown would read as syntax; `_` inside a word is inert.
fn escape(text: &str) -> String {
    let mut out = String::new();
    let mut previous = None::<char>;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        if "\\`*~[]<&".contains(c) || (c == '_' && !(word(previous) && word(chars.peek().copied())))
        {
            out.push('\\');
        }
        out.push(c);
        previous = Some(c);
    }
    out
}

/// Line openers that would make a paragraph a heading, quote, list or setext underline.
fn escape_line_starts(text: &str) -> String {
    let lines = text.split('\n').map(|line| {
        let rest = line.trim_start_matches([' ', '\t']);
        let indent = &line[..line.len() - rest.len()];
        if rest.starts_with(['#', '>', '+', '=', '-']) {
            return format!("{indent}\\{rest}");
        }
        let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if after.len() < rest.len() && after.starts_with(['.', ')']) {
            return format!("{indent}{}\\{after}", &rest[..rest.len() - after.len()]);
        }
        line.to_owned()
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// A backtick run longer than any inside `code`, so the code cannot close its own fence.
fn fence(code: &str, least: usize) -> String {
    let longest = code.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(least.max(if longest == 0 { 0 } else { longest + 1 }))
}

fn code_span(code: &str) -> String {
    // A space keeps an edge backtick off the fence; markdown strips one from each end.
    let spaced = code.starts_with(' ') && code.ends_with(' ') && !code.trim().is_empty();
    let pad = if code.starts_with('`') || code.ends_with('`') || spaced {
        " "
    } else {
        ""
    };
    let ticks = fence(code, 1);
    format!("{ticks}{pad}{code}{pad}{ticks}")
}

/// A link destination markdown reads back whole: parentheses escaped, spaces in angle brackets.
fn linked(text: String, marks: &[Value]) -> String {
    let href = marks
        .iter()
        .find(|mark| mark["type"] == "link")
        .and_then(|mark| mark["attrs"]["href"].as_str());
    let Some(href) = href else {
        return text;
    };
    let escaped = |chars: [char; 3]| {
        href.chars()
            .flat_map(|c| chars.contains(&c).then_some('\\').into_iter().chain([c]))
            .collect::<String>()
    };
    if href.chars().any(char::is_whitespace) {
        format!("[{text}](<{}>)", escaped(['\\', '<', '>']))
    } else {
        format!("[{text}]({})", escaped(['\\', '(', ')']))
    }
}

fn inline(node: &Value) -> String {
    let named = |key| attr(node, key).map(str::to_owned);
    match node["type"].as_str().unwrap_or_default() {
        "text" => {
            let marks = node["marks"].as_array().map_or(&[][..], Vec::as_slice);
            let raw = node["text"].as_str().unwrap_or_default();
            if marks.iter().any(|mark| mark["type"] == "code") {
                return linked(code_span(raw), marks);
            }
            // A delimiter beside whitespace does not close, so edge spaces stay outside.
            let core = raw.trim();
            if core.is_empty() {
                return raw.to_owned();
            }
            let before = &raw[..raw.len() - raw.trim_start().len()];
            let after = &raw[raw.trim_end().len()..];
            let mut text = escape(core);
            for mark in marks {
                let around = match mark["type"].as_str() {
                    Some("strong") => "**",
                    Some("em") => "*",
                    Some("strike") => "~~",
                    _ => continue,
                };
                text = format!("{around}{text}{around}");
            }
            format!("{before}{}{after}", linked(text, marks))
        }
        "hardBreak" => "\\\n".into(),
        "mention" => named("text").unwrap_or_else(|| "@someone".into()),
        "emoji" => named("text")
            .or_else(|| named("shortName"))
            .unwrap_or_default(),
        "inlineCard" => named("url").unwrap_or_default(),
        "status" => named("text").unwrap_or_default(),
        "date" => number(&node["attrs"]["timestamp"])
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|at| at.format("%Y-%m-%d").to_string())
            .unwrap_or_default(),
        "mediaInline" => ATTACHMENT.into(),
        _ => inlines(node),
    }
}

fn inlines(node: &Value) -> String {
    children(node).map(inline).collect()
}

fn indent(text: &str, prefix: &str) -> String {
    text.split('\n')
        .map(|line| {
            if line.is_empty() {
                prefix.trim_end().to_owned()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn list(node: &Value, marker: impl Fn(i64) -> String) -> String {
    let items = children(node).zip(0..).map(|(item, index)| {
        let lead = marker(index);
        // Paragraphs keep a blank line between them, or they read back as one; so does a
        // nested ordered list not starting at 1.
        let kids: Vec<&Value> = children(item).collect();
        let mut body = String::new();
        for (at, child) in kids.iter().enumerate() {
            body.push_str(&block(child));
            if let Some(next) = kids.get(at + 1) {
                let loose = next["type"] == "paragraph"
                    || (next["type"] == "orderedList"
                        && number(&next["attrs"]["order"]).is_some_and(|n| n != 1 && n != 0));
                body.push_str(if loose { "\n\n" } else { "\n" });
            }
        }
        let indented = indent(&body, &" ".repeat(lead.len()));
        format!("{lead}{}", indented.get(lead.len()..).unwrap_or_default())
    });
    items.collect::<Vec<_>>().join("\n")
}

fn table(node: &Value) -> String {
    let rows: Vec<Vec<String>> = children(node)
        .map(|row| {
            children(row)
                .map(|cell| {
                    blocks(cell, " ")
                        .replace("\\\n", " ")
                        .replace('\n', " ")
                        .replace('|', "\\|")
                })
                .collect()
        })
        .collect();
    // Merged cells leave rows of different lengths; the widest row sets the column count.
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let Some((head, rest)) = rows.split_first().filter(|_| width > 0) else {
        return String::new();
    };
    let line = |cells: &[String]| {
        let mut cells = cells.to_vec();
        cells.resize(width, String::new());
        format!("| {} |", cells.join(" | "))
    };
    let mut lines = vec![line(head), line(&vec!["---".to_owned(); width])];
    lines.extend(rest.iter().map(|row| line(row)));
    lines.join("\n")
}

fn block(node: &Value) -> String {
    match node["type"].as_str().unwrap_or_default() {
        "paragraph" => escape_line_starts(&inlines(node)),
        "heading" => {
            let level = number(&node["attrs"]["level"]).unwrap_or(1).clamp(1, 6);
            let text = inlines(node);
            // A trailing `#` would read as the heading's closing sequence.
            let trimmed = text.trim_end_matches('#');
            let closing = &text[trimmed.len()..];
            let guard = if closing.is_empty() { "" } else { "\\" };
            format!("{} {trimmed}{guard}{closing}", "#".repeat(level as usize))
        }
        "bulletList" => list(node, |_| "- ".into()),
        "orderedList" => {
            let start = number(&node["attrs"]["order"]).filter(|n| *n != 0);
            list(node, |index| format!("{}. ", start.unwrap_or(1) + index))
        }
        "taskList" => children(node)
            .map(|item| {
                let done = if item["attrs"]["state"] == "DONE" {
                    "x"
                } else {
                    " "
                };
                format!("- [{done}] {}", inlines(item))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "codeBlock" => {
            let code: String = children(node).filter_map(|c| c["text"].as_str()).collect();
            let ticks = fence(&code, 3);
            let language = attr(node, "language").unwrap_or_default();
            format!("{ticks}{language}\n{code}\n{ticks}")
        }
        "blockquote" | "panel" => indent(&blocks(node, "\n\n"), "> "),
        "rule" => "---".into(),
        "expand" | "nestedExpand" => {
            let body = blocks(node, "\n\n");
            match attr(node, "title") {
                Some(title) => format!("**{title}**\n\n{body}"),
                None => body,
            }
        }
        "table" => table(node),
        "mediaSingle" | "mediaGroup" => ATTACHMENT.into(),
        "blockCard" | "embedCard" => attr(node, "url").unwrap_or_default().into(),
        _ if node["content"].is_null() => inline(node),
        _ => blocks(node, "\n\n"),
    }
}

fn blocks(node: &Value, separator: &str) -> String {
    children(node)
        .map(block)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
}

/// Markdown for a description or comment body; empty for none. Jira sends null for no text.
pub(super) fn to_markdown(document: &Value) -> String {
    match document {
        Value::String(text) => text.clone(),
        node if node["type"].is_string() => blocks(node, "\n\n"),
        _ => String::new(),
    }
}

/// What `from_markdown` cannot write back, so rewriting the text would drop it from Jira.
pub(super) fn has_unwritable(node: &Value) -> bool {
    let Some(kind) = node["type"].as_str() else {
        return false;
    };
    let unwritable = matches!(
        kind,
        "media"
            | "mediaSingle"
            | "mediaGroup"
            | "mediaInline"
            | "extension"
            | "bodiedExtension"
            | "inlineExtension"
            | "layoutSection"
            | "decisionList"
            | "mention"
            | "emoji"
            | "status"
            | "date"
            | "expand"
            | "nestedExpand"
            | "panel"
            | "inlineCard"
            | "blockCard"
            | "embedCard"
    );
    let merged = ["colspan", "rowspan"]
        .iter()
        .any(|key| number(&node["attrs"][*key]).is_some_and(|span| span > 1));
    // A table cell is written back as one paragraph, and a line break in it as a space.
    let cell = matches!(kind, "tableCell" | "tableHeader")
        && (children(node).count() > 1
            || children(node).any(|c| c["type"] != "paragraph")
            || children(node).any(|c| children(c).any(|leaf| leaf["type"] == "hardBreak")));
    // A checklist is written back flat, so one nested in another would be lost.
    let nested = kind == "taskList" && children(node).any(|c| c["type"] == "taskList");
    let marked = node["marks"].as_array().into_iter().flatten().any(|mark| {
        !matches!(
            mark["type"].as_str(),
            Some("link" | "code" | "strong" | "em" | "strike")
        )
    });
    unwritable || merged || cell || nested || marked || children(node).any(has_unwritable)
}

enum Md<'a> {
    Node(Tag<'a>, usize, Vec<Md<'a>>),
    Text(String),
    Code(String),
    Break,
    Rule,
    Task(bool),
}

impl Md<'_> {
    fn is_inline(&self) -> bool {
        match self {
            Md::Node(tag, ..) => matches!(
                tag,
                Tag::Emphasis
                    | Tag::Strong
                    | Tag::Strikethrough
                    | Tag::Link { .. }
                    | Tag::Image { .. }
            ),
            Md::Rule => false,
            _ => true,
        }
    }
}

fn tree(markdown: &str) -> Vec<Md<'_>> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut open: Vec<(Option<Tag>, usize, Vec<Md>)> = vec![(None, 0, Vec::new())];
    for (event, range) in Parser::new_ext(markdown, options).into_offset_iter() {
        let leaf = match event {
            Event::Start(tag) => {
                open.push((Some(tag), range.start, Vec::new()));
                continue;
            }
            Event::End(_) => match open.pop() {
                Some((Some(tag), at, kids)) => Md::Node(tag, at, kids),
                _ => continue,
            },
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                Md::Text(text.into_string())
            }
            Event::Code(code) => Md::Code(code.into_string()),
            // mdast keeps a soft break inside its text.
            Event::SoftBreak => Md::Text("\n".into()),
            Event::HardBreak => Md::Break,
            Event::Rule => Md::Rule,
            Event::TaskListMarker(checked) => Md::Task(checked),
            _ => continue,
        };
        if let Some((_, _, kids)) = open.last_mut() {
            kids.push(leaf);
        }
    }
    open.pop().map(|(_, _, kids)| kids).unwrap_or_default()
}

/// Jira takes one mark of each type, and code beside nothing but a link; the outer mark wins.
fn push_text(out: &mut Vec<Value>, value: &str, marks: &[Value]) {
    if value.is_empty() {
        return;
    }
    let code = marks.iter().any(|mark| mark["type"] == "code");
    let mut kept: Vec<&Value> = Vec::new();
    for mark in marks {
        let allowed = !code || mark["type"] == "code" || mark["type"] == "link";
        if allowed && !kept.iter().any(|other| other["type"] == mark["type"]) {
            kept.push(mark);
        }
    }
    let mut node = json!({"type":"text","text":value});
    if !kept.is_empty() {
        node["marks"] = json!(kept);
    }
    if let Some(last) = out.last_mut()
        && last["type"] == "text"
        && last["marks"] == node["marks"]
    {
        let joined = format!("{}{value}", last["text"].as_str().unwrap_or_default());
        last["text"] = joined.into();
        return;
    }
    out.push(node);
}

fn plain(nodes: &[Md]) -> String {
    nodes
        .iter()
        .map(|node| match node {
            Md::Text(text) | Md::Code(text) => text.clone(),
            Md::Node(_, _, kids) => plain(kids),
            _ => String::new(),
        })
        .collect()
}

fn write_inline(node: &Md, marks: &[Value], out: &mut Vec<Value>) {
    let with = |mark: Value| marks.iter().cloned().chain([mark]).collect::<Vec<_>>();
    match node {
        Md::Text(text) => push_text(out, text, marks),
        Md::Code(code) => push_text(out, code, &with(json!({"type":"code"}))),
        Md::Break => out.push(json!({"type":"hardBreak"})),
        Md::Node(Tag::Image { dest_url, .. }, _, kids) => {
            let alt = plain(kids);
            let text = if alt.is_empty() { dest_url } else { &alt[..] };
            let link = json!({"type":"link","attrs":{"href":dest_url.as_ref()}});
            push_text(out, text, &with(link));
        }
        Md::Node(tag, _, kids) => {
            let mark = match tag {
                Tag::Strong => Some(json!({"type":"strong"})),
                Tag::Emphasis => Some(json!({"type":"em"})),
                Tag::Strikethrough => Some(json!({"type":"strike"})),
                Tag::Link { dest_url, .. } => {
                    Some(json!({"type":"link","attrs":{"href":dest_url.as_ref()}}))
                }
                _ => None,
            };
            let marks = mark.map_or_else(|| marks.to_vec(), with);
            for kid in kids {
                write_inline(kid, &marks, out);
            }
        }
        Md::Rule | Md::Task(_) => {}
    }
}

fn paragraph<'a, 'b: 'a>(lead: &str, nodes: impl IntoIterator<Item = &'a Md<'b>>) -> Value {
    let mut content = Vec::new();
    push_text(&mut content, lead, &[]);
    for node in nodes {
        write_inline(node, &[], &mut content);
    }
    json!({"type":"paragraph","content":content})
}

/// A list item as mdast has it: its checkbox, and its inline runs gathered into paragraphs.
enum Part<'a, 'b> {
    Paragraph(Vec<&'a Md<'b>>),
    Block(&'a Md<'b>),
}

fn item<'a, 'b>(node: &'a Md<'b>) -> (Option<bool>, usize, Vec<Part<'a, 'b>>) {
    let Md::Node(_, at, kids) = node else {
        return (None, 0, Vec::new());
    };
    let mut checked = None;
    let mut parts = Vec::new();
    let mut run = Vec::new();
    for kid in kids {
        match kid {
            Md::Task(done) => checked = Some(*done),
            // A loose item carries its box inside its first paragraph.
            Md::Node(Tag::Paragraph, _, inner) => {
                if let Some(Md::Task(done)) = inner.first() {
                    checked = Some(*done);
                }
                parts.push(Part::Paragraph(inner.iter().collect()));
            }
            kid if kid.is_inline() => run.push(kid),
            kid => {
                if !run.is_empty() {
                    parts.push(Part::Paragraph(std::mem::take(&mut run)));
                }
                parts.push(Part::Block(kid));
            }
        }
    }
    if !run.is_empty() {
        parts.push(Part::Paragraph(run));
    }
    (checked, *at, parts)
}

/// `nested` is inside a list item or quote, where Jira takes only text, lists and code.
fn write_block(node: &Md, nested: bool, out: &mut Vec<Value>) {
    let (tag, at, kids) = match node {
        Md::Node(tag, at, kids) => (tag, *at, kids),
        Md::Rule if !nested => return out.push(json!({"type":"rule"})),
        _ => return,
    };
    match tag {
        Tag::Paragraph => out.push(paragraph("", kids)),
        Tag::Heading { level, .. } => {
            let mut heading = paragraph("", kids);
            if !nested {
                heading["type"] = "heading".into();
                heading["attrs"] = json!({"level":*level as u8});
            }
            out.push(heading);
        }
        Tag::CodeBlock(kind) => {
            let code = plain(kids);
            let mut content = Vec::new();
            push_text(&mut content, code.strip_suffix('\n').unwrap_or(&code), &[]);
            let mut block = json!({"type":"codeBlock","content":content});
            if let CodeBlockKind::Fenced(info) = kind
                && let Some(language) = info.split_whitespace().next()
            {
                block["attrs"] = json!({"language":language});
            }
            out.push(block);
        }
        Tag::HtmlBlock => {
            let mut content = Vec::new();
            push_text(&mut content, plain(kids).trim_end(), &[]);
            out.push(json!({"type":"paragraph","content":content}));
        }
        Tag::BlockQuote(_) => {
            let mut content = Vec::new();
            for kid in kids {
                write_block(kid, true, &mut content);
            }
            if nested {
                out.append(&mut content);
            } else {
                out.push(json!({"type":"blockquote","content":content}));
            }
        }
        Tag::List(start) => out.push(write_list(*start, at, kids, nested)),
        Tag::Table(_) => {
            let rows: Vec<Vec<Value>> = kids
                .iter()
                .filter_map(|row| match row {
                    Md::Node(_, _, cells) => Some(
                        cells
                            .iter()
                            .filter_map(|cell| match cell {
                                Md::Node(_, _, inner) => Some(paragraph("", inner)),
                                _ => None,
                            })
                            .collect(),
                    ),
                    _ => None,
                })
                .collect();
            if nested {
                return out.extend(rows.into_iter().flatten());
            }
            let rows: Vec<Value> = rows
                .into_iter()
                .enumerate()
                .map(|(index, cells)| {
                    let kind = if index == 0 {
                        "tableHeader"
                    } else {
                        "tableCell"
                    };
                    let cells: Vec<Value> = cells
                        .into_iter()
                        .map(|cell| json!({"type":kind,"content":[cell]}))
                        .collect();
                    json!({"type":"tableRow","content":cells})
                })
                .collect();
            out.push(json!({"type":"table","content":rows}));
        }
        _ => {
            for kid in kids {
                write_block(kid, nested, out);
            }
        }
    }
}

fn write_list(start: Option<u64>, at: usize, kids: &[Md], nested: bool) -> Value {
    let items: Vec<_> = kids.iter().map(item).collect();
    // Every item a box with a single line of text: what a Jira task list holds.
    let checklist = !nested
        && start.is_none()
        && !items.is_empty()
        && items.iter().all(|(checked, _, parts)| {
            checked.is_some() && matches!(parts[..], [Part::Paragraph(_)])
        });
    if checklist {
        let content: Vec<Value> = items
            .iter()
            .map(|(checked, at, parts)| {
                let line = match &parts[0] {
                    Part::Paragraph(run) => paragraph("", run.iter().copied()),
                    Part::Block(_) => Value::Null,
                };
                json!({"type":"taskItem","attrs":{"localId":format!("task-{at}"),
                    "state":if *checked == Some(true) { "DONE" } else { "TODO" }},
                    "content":line["content"]})
            })
            .collect();
        return json!({"type":"taskList","attrs":{"localId":format!("task-{at}")},
            "content":content});
    }
    let content: Vec<Value> = items
        .iter()
        .map(|(checked, _, parts)| {
            // A box Jira's task nodes cannot hold stays as text.
            let mut lead = match checked {
                Some(true) => "[x] ",
                Some(false) => "[ ] ",
                None => "",
            };
            let mut body = Vec::new();
            if !matches!(parts.first(), Some(Part::Paragraph(_))) {
                body.push(paragraph(std::mem::take(&mut lead), []));
            }
            for part in parts {
                match part {
                    Part::Paragraph(run) => {
                        body.push(paragraph(std::mem::take(&mut lead), run.iter().copied()));
                    }
                    Part::Block(block) => write_block(block, true, &mut body),
                }
            }
            json!({"type":"listItem","content":body})
        })
        .collect();
    let mut list = json!({"type":if start.is_some() { "orderedList" } else { "bulletList" },
        "content":content});
    if let Some(order) = start.filter(|order| *order != 1) {
        list["attrs"] = json!({"order":order});
    }
    list
}

pub(super) fn from_markdown(markdown: &str) -> Value {
    let mut content = Vec::new();
    for node in &tree(markdown) {
        write_block(node, false, &mut content);
    }
    json!({"version":1,"type":"doc","content":content})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(content: Value) -> Value {
        json!({"type":"doc","content":content})
    }

    #[test]
    fn reading_keeps_markdown_and_escapes_what_would_read_as_syntax() {
        let read = |content| to_markdown(&doc(content));
        assert_eq!(
            read(json!([
                {"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"C#"}]},
                {"type":"paragraph","content":[
                    {"type":"text","text":"- not *a* list, snake_case "},
                    {"type":"text","text":"bold ","marks":[{"type":"strong"}]},
                    {"type":"text","text":"a`b","marks":[{"type":"code"}]},
                ]},
                {"type":"orderedList","attrs":{"order":3},"content":[{"type":"listItem",
                    "content":[{"type":"paragraph","content":[{"type":"text","text":"c"}]}]}]},
            ])),
            "## C\\#\n\n\\- not \\*a\\* list, snake_case **bold** ``a`b``\n\n3. c"
        );
        assert_eq!(
            read(json!([{"type":"mediaSingle","content":[]}])),
            ATTACHMENT
        );
        assert_eq!(to_markdown(&Value::Null), "");
    }

    #[test]
    fn writing_makes_only_nodes_jira_takes_where_they_stand() {
        let written = from_markdown(
            "# T\n\n- [x] done\n- [ ] not\n\n> ## q\n\n**`c`** [r][d]\n\n[d]: https://x.test\n",
        );
        assert_eq!(written["version"], 1);
        assert_eq!(
            written["content"],
            json!([
                {"type":"heading","attrs":{"level":1},"content":[{"type":"text","text":"T"}]},
                {"type":"taskList","attrs":{"localId":"task-5"},"content":[
                    {"type":"taskItem","attrs":{"localId":"task-5","state":"DONE"},
                        "content":[{"type":"text","text":"done"}]},
                    {"type":"taskItem","attrs":{"localId":"task-16","state":"TODO"},
                        "content":[{"type":"text","text":"not"}]}]},
                {"type":"blockquote","content":[
                    {"type":"paragraph","content":[{"type":"text","text":"q"}]}]},
                {"type":"paragraph","content":[
                    {"type":"text","text":"c","marks":[{"type":"code"}]},
                    {"type":"text","text":" "},
                    {"type":"text","text":"r","marks":[{"type":"link",
                        "attrs":{"href":"https://x.test"}}]}]},
            ])
        );
        assert_eq!(
            from_markdown("- a\n  - b")["content"][0]["content"][0]["content"][1]["type"],
            "bulletList"
        );
    }

    #[test]
    fn formatting_markdown_cannot_keep_is_named_as_unwritable() {
        assert!(has_unwritable(&doc(json!([{"type":"panel","content":[]}]))));
        assert!(has_unwritable(&doc(json!([{"type":"paragraph","content":[
            {"type":"text","text":"a","marks":[{"type":"textColor"}]}]}]))));
        assert!(!has_unwritable(&from_markdown(
            "a **b**\n\n| h |\n| - |\n| c |"
        )));
    }
}
