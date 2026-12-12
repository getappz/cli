//! Shared page preparation for HTML preview and publication.

use super::html_browser;
use crate::serve::{attachments::thread_segment, auth::McpPrincipal, workspace_files};
use base64::{Engine, engine::general_purpose::STANDARD};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::LazyLock,
};

/// The theme sheet and frame bridge of `packages/shared/src/htmlRender.ts`. Regenerate with
/// `node rust/app/tests/html_render_assets.mjs --write`.
const HEAD: &str = include_str!("html_render_head.txt");

const MIB: u64 = 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 10 * MIB;
const MAX_PAGE_BYTES: u64 = 25 * MIB;
const MAX_HTML_UNITS: usize = 512_000;
const MAX_TITLE_UNITS: usize = 200;
const IMAGE_MIME_TYPES: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("avif", "image/avif"),
    ("svg", "image/svg+xml"),
    ("bmp", "image/bmp"),
    ("ico", "image/x-icon"),
];

/// A refusal's code and message.
pub(super) type Failure = (&'static str, String);

fn refuse(message: impl Into<String>) -> Failure {
    ("invalid_request", message.into())
}

fn store_failure<E>(_: E) -> Failure {
    (
        "orchestration_error",
        "The HTML render could not be saved.".into(),
    )
}

macro_rules! pattern {
    ($name:ident, $source:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($source).unwrap());
    };
}

pub(super) fn call(dir: &Path, principal: &McpPrincipal, args: &Value) -> Result<Value, Failure> {
    let thread = principal
        .thread_id
        .as_deref()
        .ok_or(("capability_denied", "Access denied.".to_owned()))?;
    let title = text(args, "title", MAX_TITLE_UNITS)?.ok_or_else(|| invalid("title"))?;
    let height = args["height"]
        .as_f64()
        .filter(|height| height.fract() == 0.0)
        .ok_or_else(|| invalid("height"))?;
    let source = page_source(dir, principal, args)?;
    publish(dir, thread, &source, title, height)
}

fn invalid(field: &str) -> Failure {
    ("invalid_params", format!("Invalid arguments: {field}"))
}

fn text<'a>(args: &'a Value, field: &str, max: usize) -> Result<Option<&'a str>, Failure> {
    args.get(field)
        .map(|value| {
            value
                .as_str()
                .filter(|text| (1..=max).contains(&units(text)))
                .ok_or_else(|| invalid(field))
        })
        .transpose()
}

fn page_source(dir: &Path, principal: &McpPrincipal, args: &Value) -> Result<String, Failure> {
    let html = text(args, "html", MAX_HTML_UNITS)?;
    let path = match args.get("path") {
        None => None,
        Some(path) => Some(path.as_str().ok_or_else(|| invalid("path"))?),
    };
    match (html, path) {
        (Some(html), None) => Ok(html.to_owned()),
        (None, Some(path)) => {
            // The server reads the file for the caller, so only a thread that reads files without
            // asking may pass a path.
            if principal.runtime_mode_ceiling != "full-access" {
                return Err((
                    "capability_denied",
                    "Pass html instead of path: only full-access threads may pass a path.".into(),
                ));
            }
            read_page_file(dir, path)
        }
        _ => Err(refuse("Pass exactly one of html or path.")),
    }
}

const DARK_FRAGMENT: &str = include_str!("html_preview_dark.txt");
const LIGHT_FRAGMENT: &str = include_str!("html_preview_light.txt");
const MEASURE_WIDTHS: &[u64] = &[320, 375, 430, 520, 640, 728, 860, 1000, 1144];

pub(super) fn preview(
    dir: &Path,
    principal: &McpPrincipal,
    args: &Value,
    viewer: Option<&crate::serve::html_preview_theme::Theme>,
) -> Result<Value, Failure> {
    let width = match args.get("width") {
        Some(value) => value
            .as_f64()
            .filter(|width| width.fract() == 0.0)
            .ok_or_else(|| invalid("width"))?
            .clamp(240.0, 1600.0) as u64,
        None => 728,
    };
    let appearance = match args.get("appearance").map(Value::as_str) {
        None => viewer.map_or("dark", |theme| theme.appearance),
        Some(Some("dark")) => "dark",
        Some(Some("light")) => "light",
        _ => return Err(invalid("appearance")),
    };
    let source = page_source(dir, principal, args)?;
    let (html, missing) = prepare_page(&source)?;
    let base = dir.parent().unwrap_or(dir);
    let browser_error = |message| ("orchestration_error", message);
    let executable = html_browser::executable(base).map_err(browser_error)?;
    let fragment = if appearance == "light" {
        LIGHT_FRAGMENT
    } else {
        DARK_FRAGMENT
    };
    let fragment = fragment.trim_end();
    let custom = viewer
        .filter(|theme| theme.appearance == appearance)
        .and_then(|theme| theme.apply(fragment));
    let shot = html_browser::capture(
        &executable,
        &html,
        width,
        custom.as_deref().unwrap_or(fragment),
        appearance,
    )
    .map_err(browser_error)?;
    let mut metadata = json!({
        "width":width, "contentHeight":shot.content_height, "capturedHeight":shot.captured_height,
        "consoleMessages":shot.console,
        "screenshot":{"mimeType":"image/png","width":width,"height":shot.captured_height},
    });
    if !missing.is_empty() {
        metadata["missingImages"] = json!(missing);
    }
    Ok(json!({
        "isError":false, "structuredContent":metadata,
        "content":[{"type":"text","text":metadata.to_string()},
            {"type":"image","mimeType":"image/png","data":shot.png}],
    }))
}

fn publish(
    dir: &Path,
    thread: &str,
    source: &str,
    title: &str,
    height: f64,
) -> Result<Value, Failure> {
    let html = prepare(source)?;
    // The `-html` id suffix makes the asset route serve it as a sandboxed text/html document.
    let segment = thread_segment(thread).map_err(store_failure)?;
    let attachment = format!("{segment}-{}-html", uuid::Uuid::new_v4());
    let attachments = dir.join("attachments");
    fs::create_dir_all(&attachments).map_err(store_failure)?;
    let file = attachments.join(format!("{attachment}.html"));
    if let Err(error) = fs::write(&file, &html) {
        let _ = fs::remove_file(&file);
        return Err(store_failure(error));
    }
    let title = match head_units(title.trim(), MAX_TITLE_UNITS) {
        "" => "HTML",
        title => title,
    };
    let mut reference = json!({"attachmentId":attachment,"title":title,
        "height":height.clamp(80.0, 2000.0) as u64});
    if let Some(executable) = html_browser::installed(dir.parent().unwrap_or(dir))
        && let Ok(heights) =
            html_browser::measure(&executable, &html, MEASURE_WIDTHS, DARK_FRAGMENT.trim_end())
    {
        reference["heights"] = json!(heights);
    }
    Ok(json!({
        "htmlRender":reference,
        "message":"Shown to the reader above your reply. Don't mention or describe the page; reply with only what it doesn't already say.",
    }))
}

fn read_page_file(dir: &Path, requested: &str) -> Result<String, Failure> {
    let unreadable = || {
        refuse(format!(
            "{requested} is not a readable HTML document. Pass an absolute path to a regular .html file that starts with <!doctype html> or <html>, or pass html instead."
        ))
    };
    if !Path::new(requested).is_absolute() || is_network_path(requested) {
        return Err(unreadable());
    }
    // Check the resolved file, so a symlink named .html cannot reach another file.
    let real = Path::new(requested)
        .canonicalize()
        .map_err(|_| unreadable())?;
    let html_extension = real.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
    });
    if !html_extension || workspace_files::internal_path(dir, &real) || !real.is_file() {
        return Err(unreadable());
    }
    let mut file = workspace_files::open(&real).map_err(|_| unreadable())?;
    let info = file.metadata().map_err(|_| unreadable())?;
    // The caller may be sandboxed: a second hard link could give any file an .html name.
    if !info.is_file() || link_count(&file).map_err(|_| unreadable())? != 1 {
        return Err(unreadable());
    }
    if info.len() > MAX_PAGE_BYTES {
        return Err(refuse(format!(
            "{requested} is {}; a page must be at most {}.",
            mib(info.len()),
            mib(MAX_PAGE_BYTES)
        )));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(info.len())
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable())?;
    let html = String::from_utf8_lossy(&bytes).into_owned();
    pattern!(DOCUMENT_START, r"(?i)^[\s\u{feff}]*<(?:!doctype\s+html|html)[\s>]");
    // Like the image check, judge the bytes: a renamed .env or key does not start like a page.
    DOCUMENT_START
        .is_match(&html)
        .then_some(html)
        .ok_or_else(unreadable)
}

#[cfg(unix)]
fn link_count(file: &fs::File) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink())
}

#[cfg(windows)]
fn link_count(file: &fs::File) -> std::io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(u64::from(unsafe { info.assume_init() }.nNumberOfLinks))
}

/// The page as it is stored: checked, given the theme head, with its local images inlined.
fn prepare(source: &str) -> Result<String, Failure> {
    let (html, missing) = prepare_page(source)?;
    if !missing.is_empty() {
        return Err(refuse(format!(
            "These local images could not be read: {}. Use absolute paths to existing image files, or remove them.",
            missing.join(", ")
        )));
    }
    Ok(html)
}

fn prepare_page(source: &str) -> Result<(String, Vec<String>), Failure> {
    if let Some(found) = viewport_height(source) {
        return Err(refuse(format!(
            "The page uses a viewport height unit ({found}). The frame grows to fit the page, so a size that follows the viewport makes it grow again and again. Let content set the height, or use fixed pixel heights."
        )));
    }
    // The head goes in first so its scan never runs over inlined image data.
    inline_local_images(&inject_head(source))
}

// ---- viewport height units -------------------------------------------------------------------

/// The first `vh`-like length in a stylesheet, style attribute or script. Such a size follows the
/// frame, which follows the page.
fn viewport_height(html: &str) -> Option<&str> {
    // Comments are skipped whole; an unclosed comment, tag or quote runs to the end.
    pattern!(
        CSS_SOURCE,
        r#"(?i)<!--[\s\S]*?(?:-->|$)|<script(?:([\s/](?:=\s*(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s>]*)|[^>])*))?(?:>|$)([\s\S]*?)(?:</script\s*>|$)|<style(?:[\s/][^>]*)?(?:>|$)([\s\S]*?)(?:</style\s*>|$)|<[a-z]((?:=\s*(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s>]*)|[^>])*)"#
    );
    // Skips other attributes' quoted values, such as a title that mentions style=.
    pattern!(
        TAG_STYLE,
        r#"(?i)\sstyle\s*=\s*(?:"([^"]*)(?:"|$)|'([^']*)(?:'|$)|([^\s>]+))|=\s*(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s>]*)"#
    );
    // A script is not markup, so take any style block or attribute it spells out.
    pattern!(
        SCRIPT_STYLE,
        r#"(?i)<!--[\s\S]*?(?:-->|$)|<style(?:[\s/][^>]*)?(?:>|$)([\s\S]*?)(?:</style\s*>|$)|\sstyle\s*=\s*(?:"([^"]*)(?:"|$)|'([^']*)(?:'|$)|([^\s>]+))"#
    );
    fn in_matches<'a>(source: &'a str, pattern: &Regex) -> Option<&'a str> {
        pattern.captures_iter(source).find_map(|captures| {
            captures
                .iter()
                .skip(1)
                .flatten()
                .find_map(|css| first_unit(css.as_str()))
        })
    }
    CSS_SOURCE.captures_iter(html).find_map(|captures| {
        if let Some(script) = captures.get(2) {
            let tag = captures.get(1).map_or("", |tag| tag.as_str());
            in_matches(tag, &TAG_STYLE).or_else(|| in_matches(script.as_str(), &SCRIPT_STYLE))
        } else if let Some(sheet) = captures.get(3) {
            unit_in_css(sheet.as_str())
        } else {
            in_matches(captures.get(4)?.as_str(), &TAG_STYLE)
        }
    })
}

/// A viewport height length starting at byte `at`, unless it is part of a longer word, such as a
/// base64 run or a class name like `.h-100vh`.
fn unit_at(text: &str, at: usize) -> Option<&str> {
    pattern!(
        UNIT,
        r"(?i)^[+-]?(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)(?:e[+-]?[0-9]+)?[sld]?v(?:h|b|max)"
    );
    if !matches!(text.as_bytes()[at], b'+' | b'-' | b'.' | b'0'..=b'9') {
        return None;
    }
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    if text[..at]
        .chars()
        .next_back()
        .is_some_and(|c| word(c) || matches!(c, '.' | '+' | '/' | '\\'))
    {
        return None;
    }
    let found = UNIT.find(&text[at..])?.as_str();
    (!text[at + found.len()..].starts_with(word)).then_some(found)
}

fn first_unit(text: &str) -> Option<&str> {
    text.char_indices().find_map(|(at, _)| unit_at(text, at))
}

/// `first_unit` for a stylesheet, where comments, strings, escapes and unquoted `url()` bodies are
/// plain text.
fn unit_in_css(css: &str) -> Option<&str> {
    // An unclosed string ends at a newline, as CSS ends it there.
    pattern!(
        SKIPPED,
        r#"^(?:\\[\s\S]|/\*[\s\S]*?(?:\*/|$)|"(?:\\(?:\r\n|[\s\S])|[^"\\\r\n\x0c])*"?|'(?:\\(?:\r\n|[\s\S])|[^'\\\r\n\x0c])*'?)"#
    );
    let mut at = 0;
    while at < css.len() {
        let rest = &css[at..];
        if matches!(rest.as_bytes()[0], b'\\' | b'/' | b'"' | b'\'')
            && let Some(skipped) = SKIPPED.find(rest)
        {
            at += skipped.end();
            continue;
        }
        if rest.len() >= 4
            && rest.as_bytes()[..4].eq_ignore_ascii_case(b"url(")
            && !rest[4..].trim_start().starts_with(['"', '\''])
        {
            at += rest.find(')').map_or(rest.len(), |end| end + 1);
            continue;
        }
        if let Some(unit) = unit_at(css, at) {
            return Some(unit);
        }
        at += rest.chars().next().map_or(1, char::len_utf8);
    }
    None
}

// ---- head injection --------------------------------------------------------------------------

/// Blanks inert content, keeping byte offsets, so it cannot receive the head.
fn blank_non_markup(html: &str) -> String {
    pattern!(
        INERT,
        r"(?i)<!--[\s\S]*?(?:-->|$)|<script(?-u:\b)[\s\S]*?(?:</script\s*>|$)|<style(?-u:\b)[\s\S]*?(?:</style\s*>|$)|<textarea(?-u:\b)[\s\S]*?(?:</textarea\s*>|$)|<title(?-u:\b)[\s\S]*?(?:</title\s*>|$)|<xmp(?-u:\b)[\s\S]*?(?:</xmp\s*>|$)|<iframe(?-u:\b)[\s\S]*?(?:</iframe\s*>|$)|<noembed(?-u:\b)[\s\S]*?(?:</noembed\s*>|$)|<noframes(?-u:\b)[\s\S]*?(?:</noframes\s*>|$)|<noscript(?-u:\b)[\s\S]*?(?:</noscript\s*>|$)|<plaintext(?-u:\b)[\s\S]*$"
    );
    pattern!(
        TEMPLATE,
        r#"(?i)<(/?)template(?:\s(?:[^"'<>]|"[^"]*"|'[^']*')*)?/?>"#
    );
    let mut scan = html.as_bytes().to_vec();
    for found in INERT.find_iter(html) {
        scan[found.range()].fill(b' ');
    }
    let mut depth = 0;
    let mut start = 0;
    let mut templates = Vec::new();
    // Every blanked range covers whole characters.
    let text = String::from_utf8_lossy(&scan).into_owned();
    for captures in TEMPLATE.captures_iter(&text) {
        let found = captures.get(0).unwrap();
        if captures[1].is_empty() {
            if depth == 0 {
                start = found.start();
            }
            depth += 1;
        } else if depth > 0 {
            depth -= 1;
            if depth == 0 {
                templates.push(start..found.end());
            }
        }
    }
    if depth > 0 {
        templates.push(start..scan.len());
    }
    for range in templates {
        scan[range].fill(b' ');
    }
    String::from_utf8_lossy(&scan).into_owned()
}

fn has_viewport_meta(markup: &str) -> bool {
    pattern!(
        META,
        r#"(?i)<meta([\s/](?:[^"'<>]|"[^"]*"|'[^']*')*)>"#
    );
    pattern!(
        ATTRIBUTE,
        r#"([^\s"'/<=>]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+)))?"#
    );
    META.captures_iter(markup).any(|meta| {
        ATTRIBUTE
            .captures_iter(meta.get(1).unwrap().as_str())
            .find(|attribute| attribute[1].eq_ignore_ascii_case("name"))
            .and_then(|name| name.get(2).or(name.get(3)).or(name.get(4)))
            .is_some_and(|value| value.as_str().eq_ignore_ascii_case("viewport"))
    })
}

fn inject_head(html: &str) -> String {
    pattern!(CHARSET, r"(?i)<meta\s[^<>]*charset");
    pattern!(
        HEAD_OPEN,
        r#"(?i)<head(?:\s(?:[^"'<>]|"[^"]*"|'[^']*')*)?>"#
    );
    pattern!(
        HTML_OPEN,
        r#"(?i)<html(?:\s(?:[^"'<>]|"[^"]*"|'[^']*')*)?>"#
    );
    pattern!(DOCTYPE, r"(?i)^[\s\u{feff}]*<!doctype[^>]*>");
    let scan = blank_non_markup(html);
    let mut markup = String::new();
    if !CHARSET.is_match(head_units(&scan, 4096)) {
        markup.push_str(r#"<meta charset="utf-8">"#);
    }
    if !has_viewport_meta(&scan) {
        markup.push_str(r#"<meta name="viewport" content="width=device-width, initial-scale=1">"#);
    }
    markup.push_str(HEAD.trim_end_matches(['\r', '\n']));
    if let Some(head) = HEAD_OPEN.find(&scan) {
        let (before, after) = html.split_at(head.end());
        return format!("{before}{markup}{after}");
    }
    if let Some(open) = HTML_OPEN.find(&scan).or_else(|| DOCTYPE.find(html)) {
        let (before, after) = html.split_at(open.end());
        return format!("{before}<head>{markup}</head>{after}");
    }
    format!("<!doctype html><head>{markup}</head>{html}")
}

// ---- local images ----------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
struct Reference {
    start: usize,
    end: usize,
    path: String,
}

/// Paths to local images in quoted strings and `url()`, except visible text and comments.
fn find_local_images(html: &str) -> Vec<Reference> {
    // The path group ends at an image extension; only an SVG may carry a `#fragment`.
    macro_rules! image {
        ($body:literal) => {
            concat!(
                r"((?:/|[a-z]:[\\/])",
                $body,
                r"*?(?:\.(?:png|jpg|jpeg|gif|webp|avif|bmp|ico)|\.svg(#",
                $body,
                r"*)?))"
            )
        };
    }
    pattern!(
        LOCAL_IMAGE,
        concat!(
            r#"(?i)""#,
            image!(r#"[^\r\n"]"#),
            r#""|'"#,
            image!(r"[^\r\n']"),
            r"'|`",
            image!(r"[^\r\n`]"),
            r"`|url\(\s*",
            image!(r#"[^\s"'`()]"#),
            r"\s*\)"
        )
    );
    macro_rules! tag_end {
        () => {
            r#"(?:[^"'<>]|"[^"]*(?:"|$)|'[^']*(?:'|$))*(?:>|$)"#
        };
    }
    macro_rules! raw_element {
        ($name:literal) => {
            concat!(
                "<", $name, r"(?:[\s/]", tag_end!(), r"|>)[\s\S]*?(?:</", $name, r"(?:[\s/]",
                tag_end!(), "|>)|$)"
            )
        };
    }
    // Group 1 is an element whose content is raw text.
    pattern!(
        CONTEXT,
        concat!(
            r"(?i)<!--(?:-?>|[\s\S]*?(?:--!?>|$))|(",
            raw_element!("script"),
            "|",
            raw_element!("style"),
            "|",
            raw_element!("textarea"),
            "|",
            raw_element!("title"),
            "|",
            raw_element!("xmp"),
            "|",
            raw_element!("iframe"),
            "|",
            raw_element!("noembed"),
            "|",
            raw_element!("noframes"),
            "|",
            raw_element!("noscript"),
            r")|<plaintext[\s/>][\s\S]*$|<[a-z!/]",
            tag_end!()
        )
    );
    // Blank only comments, without shifting offsets.
    let mut scan = html.as_bytes().to_vec();
    for context in CONTEXT.find_iter(html) {
        if context.as_str().starts_with("<!--") {
            for byte in &mut scan[context.range()] {
                if !matches!(byte, b'\r' | b'\n') {
                    *byte = b' ';
                }
            }
        }
    }
    let scan = String::from_utf8_lossy(&scan);
    let mut contexts = CONTEXT.captures_iter(html);
    let mut context = contexts.next();
    let mut references = Vec::new();
    let mut from = 0;
    while let Some(captures) = LOCAL_IMAGE.captures_at(&scan, from) {
        let whole = captures.get(0).unwrap();
        let group = (0..4).find_map(|at| Some((captures.get(at * 2 + 1)?, captures.get(at * 2 + 2))));
        let Some((path, fragment)) = group else { break };
        let (start, end) = (path.start(), fragment.map_or(path.end(), |f| f.start()));
        let raw = &html[start..end];
        if raw.starts_with("//") || units(raw) > 2_060 {
            from = whole.start() + 1;
            continue;
        }
        from = whole.end();
        while context.as_ref().is_some_and(|c| c.get(0).unwrap().end() <= start) {
            context = contexts.next();
        }
        // A path in the text between tags is visible text, never an image reference.
        let Some(current) = &context else { continue };
        let source = current.get(0).unwrap();
        if start < source.start() {
            continue;
        }
        let opening = source.as_str().as_bytes();
        let attribute = current.get(1).is_none()
            && opening.len() > 1
            && opening[1].is_ascii_alphabetic()
            && !source.as_str().to_ascii_lowercase().starts_with("<plaintext")
            && end <= source.end();
        let path = if attribute {
            decode_attribute(raw)
        } else {
            raw.to_owned()
        };
        if path == raw || !is_network_path(&path) {
            references.push(Reference { start, end, path });
        }
    }
    references
}

/// The character references a path is likely to carry.
fn decode_attribute(value: &str) -> String {
    pattern!(
        REFERENCE,
        r"(?i)&(?:(amp|lt|gt|quot|apos|nbsp);|#(?:([0-9]+)|x([a-f0-9]+));?)"
    );
    REFERENCE
        .replace_all(value, |captures: &regex::Captures| {
            if let Some(name) = captures.get(1) {
                return match name.as_str() {
                    "amp" => "&",
                    "lt" => "<",
                    "gt" => ">",
                    "quot" => "\"",
                    "apos" => "'",
                    "nbsp" => "\u{a0}",
                    _ => &captures[0],
                }
                .to_owned();
            }
            let code = match (captures.get(2), captures.get(3)) {
                (Some(decimal), _) => decimal.as_str().parse().ok(),
                (_, Some(hex)) => u32::from_str_radix(hex.as_str(), 16).ok(),
                _ => None,
            };
            code.filter(|code| *code != 0)
                .and_then(char::from_u32)
                .unwrap_or('\u{fffd}')
                .to_string()
        })
        .into_owned()
}

/// The literal path first, then percent-decoded for URL-style paths.
fn path_candidates(reference: &str) -> Vec<PathBuf> {
    // Inside a JS string literal a Windows path's backslashes are escaped.
    let literal = if reference.as_bytes().get(1) == Some(&b':') {
        reference.replace("\\\\", "\\")
    } else {
        reference.to_owned()
    };
    let well_formed = literal.split('%').skip(1).all(|part| {
        part.len() >= 2 && part.bytes().take(2).all(|byte| byte.is_ascii_hexdigit())
    });
    let decoded = well_formed
        .then(|| percent_encoding::percent_decode_str(&literal).decode_utf8().ok())
        .flatten()
        .filter(|decoded| {
            *decoded != literal && !decoded.contains('\0') && !is_network_path(decoded)
        })
        .map(|decoded| PathBuf::from(&*decoded));
    std::iter::once(PathBuf::from(&literal))
        .chain(decoded)
        .collect()
}

/// Judges bytes, not names, so a renamed file or symlink cannot inline a secret.
fn is_image(bytes: &[u8]) -> bool {
    let at = |from: usize, magic: &[u8]| bytes.get(from..from + magic.len()) == Some(magic);
    at(0, b"\x89PNG")
        || at(0, b"\xff\xd8\xff")
        || at(0, b"GIF8")
        || at(0, b"\0\0\x01\0")
        || (at(0, b"BM") && at(6, b"\0\0\0\0"))
        || (at(0, b"RIFF") && at(8, b"WEBP"))
        || (at(4, b"ftypavif") || at(4, b"ftypavis") || at(4, b"ftypmif1"))
        || has_svg_root(&String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]))
}

fn has_svg_root(text: &str) -> bool {
    fn after(text: &str, token: &str, from: usize) -> Option<usize> {
        text.get(from..)?
            .find(token)
            .map(|at| from + at + token.len())
    }
    fn after_doctype(text: &str, mut at: usize) -> Option<usize> {
        let mut subset = false;
        while at < text.len() {
            let rest = &text[at..];
            let c = rest.chars().next()?;
            if c == '"' || c == '\'' {
                at = after(text, if c == '"' { "\"" } else { "'" }, at + 1)?;
            } else if subset && rest.starts_with("<!--") {
                at = after(text, "-->", at + 4)?;
            } else if subset && rest.starts_with("<?") {
                at = after(text, "?>", at + 2)?;
            } else if c == '>' && !subset {
                return Some(at + 1);
            } else {
                if c == '[' {
                    subset = true;
                } else if c == ']' {
                    subset = false;
                }
                at += c.len_utf8();
            }
        }
        // The text ended inside the doctype.
        Some(at)
    }
    let mut at = Some(0);
    while let Some(from) = at {
        let rest = text[from..].trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        let from = text.len() - rest.len();
        at = if rest.starts_with("<?") {
            after(text, "?>", from + 2)
        } else if rest.starts_with("<!--") {
            after(text, "-->", from + 4)
        } else if rest
            .get(..9)
            .is_some_and(|head| head.eq_ignore_ascii_case("<!doctype"))
        {
            after_doctype(text, from + 9)
        } else {
            // XML names are case-sensitive, and only these characters can end one here.
            return rest
                .strip_prefix("<svg")
                .is_some_and(|tail| tail.starts_with([' ', '\t', '\r', '\n', '/', '>']));
        };
    }
    false
}

/// The page with each readable image as a `data:` URI, and the paths that were not readable.
fn inline_local_images(html: &str) -> Result<(String, Vec<String>), Failure> {
    let references = find_local_images(html);
    let image_too_large = |path: &str, size: u64| {
        refuse(format!(
            "{path} is {}; each local image must be at most {}.",
            mib(size),
            mib(MAX_IMAGE_BYTES)
        ))
    };
    let page_too_large = |size: u64| {
        refuse(format!(
            "With its images inlined the page is {}; the limit is {}. Use smaller images.",
            mib(size),
            mib(MAX_PAGE_BYTES)
        ))
    };
    let prefix = |path: &str| {
        let extension = path.rsplit('.').next().unwrap_or_default();
        let mime = IMAGE_MIME_TYPES
            .iter()
            .find(|(known, _)| extension.eq_ignore_ascii_case(known))
            .map_or("application/octet-stream", |(_, mime)| mime);
        format!("data:{mime};base64,")
    };

    let mut paths: Vec<&str> = Vec::new();
    let mut files: HashMap<&str, (PathBuf, u64)> = HashMap::new();
    for reference in &references {
        let path = reference.path.as_str();
        if paths.contains(&path) {
            continue;
        }
        paths.push(path);
        let file = path_candidates(path).into_iter().find_map(|candidate| {
            let info = fs::metadata(&candidate).ok()?;
            info.is_file().then_some((candidate, info.len()))
        });
        if let Some((candidate, size)) = file {
            if size > MAX_IMAGE_BYTES {
                return Err(image_too_large(path, size));
            }
            files.insert(path, (candidate, size));
        }
    }
    let mut expected = html.len() as i64;
    for reference in &references {
        if let Some((_, size)) = files.get(reference.path.as_str()) {
            expected += (prefix(&reference.path).len() as u64 + size.div_ceil(3) * 4) as i64
                - (reference.end - reference.start) as i64;
        }
    }
    if expected > MAX_PAGE_BYTES as i64 {
        return Err(page_too_large(expected as u64));
    }

    // Files can grow after the size check; bound each read and the total.
    let mut data = HashMap::new();
    let mut read_bytes = 0;
    for path in &paths {
        let Some((file, _)) = files.get(path) else {
            continue;
        };
        let mut bytes = Vec::new();
        let read = fs::File::open(file)
            .and_then(|file| file.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut bytes));
        if read.is_err() || !is_image(&bytes) {
            continue;
        }
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(image_too_large(path, bytes.len() as u64));
        }
        read_bytes += (bytes.len() as u64).div_ceil(3) * 4;
        if read_bytes > MAX_PAGE_BYTES {
            return Err(page_too_large(read_bytes));
        }
        data.insert(*path, prefix(path) + &STANDARD.encode(&bytes));
    }

    let mut inlined = String::with_capacity(html.len());
    let mut cursor = 0;
    for reference in &references {
        let Some(uri) = data.get(reference.path.as_str()) else {
            continue;
        };
        inlined.push_str(&html[cursor..reference.start]);
        inlined.push_str(uri);
        cursor = reference.end;
    }
    inlined.push_str(&html[cursor..]);
    if inlined.len() as u64 > MAX_PAGE_BYTES {
        return Err(page_too_large(inlined.len() as u64));
    }
    let missing = paths
        .iter()
        .filter(|path| !data.contains_key(*path))
        .map(|path| (*path).to_owned())
        .collect();
    Ok((inlined, missing))
}

// ---- shared ----------------------------------------------------------------------------------

fn is_network_path(path: &str) -> bool {
    path.as_bytes()
        .get(..2)
        .is_some_and(|start| start.iter().all(|byte| matches!(byte, b'/' | b'\\')))
}

/// JavaScript string length.
fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The longest prefix of at most `max` UTF-16 units.
fn head_units(text: &str, max: usize) -> &str {
    let mut seen = 0;
    let end = text
        .char_indices()
        .find(|(_, c)| {
            seen += c.len_utf16();
            seen > max
        })
        .map_or(text.len(), |(at, _)| at);
    &text[..end]
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / MIB as f64)
}

#[cfg(test)]
#[path = "html_render_tests.rs"]
mod tests;
