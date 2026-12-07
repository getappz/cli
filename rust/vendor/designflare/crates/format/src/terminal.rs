//! Terminal display (port of `lib/formatters/terminal.ts`).
//!
//! Formats an extraction into a tree of sections with colour swatches. Pure: it returns the
//! lines the reference would `console.log` and prints nothing, reads no clock and no
//! environment, and never starts a browser. The caller owns the writer and the locale.
//!
//! Every section degrades to silence on a partial or foreign-shaped payload. Free text from the
//! page is stripped of control and bidi characters before it is painted, so a hostile value
//! cannot inject escape sequences, end a hyperlink early or fake an extra line.
use super::tailwind::{J, Json, at, entries, items, jstr, nullish, or, truthy};
use super::theme::{color, paint};
use designflare_color::colors::{convert_color, format_color, grade_wcag_pair, passes_aa};
use designflare_model::model::BrandingResult;
use designflare_model::normalize::parse_float;
use designflare_tokens::drift::{JS_WS, js_num, js_round};
use regex::Regex;
use serde_json::Value;
use std::cmp::Ordering;
use std::sync::LazyLock;
use url::Url;

/// Renderer options. The reference reads `colorFormat` and the process locale; here the zone is
/// explicit so the output is deterministic.
#[derive(Debug, Clone)]
pub struct TerminalOptions {
    /// One of [`designflare_color::colors::COLOR_FORMATS`]; anything else renders as `hex`.
    pub color_format: String,
    /// `false` strips SGR colour codes (a pipe, `NO_COLOR`). Hyperlinks are kept.
    pub color: bool,
    /// Zone for the extraction time shown beside the URL, minutes east of UTC.
    pub utc_offset_minutes: i32,
}

impl Default for TerminalOptions {
    fn default() -> Self {
        Self {
            color_format: "hex".into(),
            color: true,
            utc_offset_minutes: 0,
        }
    }
}

/* --------------------------------- escaping -------------------------------- */

/// Page text made safe for a terminal: line breaks become spaces; other control characters
/// (ESC, BEL, C1) and bidi overrides are dropped.
pub fn clean(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => Some(' '),
            c if c.is_control() => None,
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' => None,
            c => Some(c),
        })
        .collect()
}

/// An OSC 8 hyperlink. Supported by iTerm2, VS Code, GNOME Terminal and Windows Terminal; a
/// terminal without support shows only `text`. Both parts are cleaned, so neither can end the
/// sequence early.
pub fn terminal_link(url: &str, text: &str) -> String {
    format!("\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\", clean(url), clean(text))
}

fn strip_sgr(line: &str) -> String {
    static SGR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").expect("constant"));
    SGR.replace_all(line, "").into_owned()
}

/* --------------------------------- painting -------------------------------- */

fn dim(t: &str) -> String {
    color::faint(t)
}
fn bold(t: &str) -> String {
    color::heading(t)
}
fn blue(t: &str) -> String {
    paint(34, 39, t)
}
fn red(t: &str) -> String {
    color::error(t)
}
fn gray(t: &str) -> String {
    color::muted(t)
}

/// What color-convert's `hex.rgb` makes of a string: the first 6 or 3 hex digits, else black.
fn hex_rgb(value: &str) -> [u8; 3] {
    static HEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)[a-f0-9]{6}|[a-f0-9]{3}").expect("constant"));
    let Some(m) = HEX.find(value) else {
        return [0, 0, 0];
    };
    let mut digits = m.as_str().to_string();
    if digits.len() == 3 {
        digits = digits.chars().flat_map(|c| [c, c]).collect();
    }
    let n = u32::from_str_radix(&digits, 16).unwrap_or(0);
    [(n >> 16) as u8, (n >> 8) as u8, n as u8]
}

/// `chalk.bgHex(v)('  ')`; two plain spaces when `v` is absent, as the reference's catch.
fn swatch(v: J) -> String {
    if nullish(v) {
        return "  ".into();
    }
    bg_hex(&jstr(v), "  ")
}

fn bg_hex(hex: &str, text: &str) -> String {
    let [r, g, b] = hex_rgb(hex);
    paint_raw(&format!("48;2;{r};{g};{b}"), 49, text)
}

fn fg_hex(hex: &str, text: &str) -> String {
    let [r, g, b] = hex_rgb(hex);
    paint_raw(&format!("38;2;{r};{g};{b}"), 39, text)
}

fn paint_raw(open: &str, close: u8, text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let (open, close) = (format!("\x1b[{open}m"), format!("\x1b[{close}m"));
    format!("{open}{}{close}", text.replace(&close, &open))
}

/* ---------------------------------- values --------------------------------- */

/// `${v}` of a loosely typed field, safe to print.
fn s(v: J) -> String {
    clean(&jstr(v))
}

/// `v || fallback`.
fn or_text(v: J, fallback: &str) -> String {
    if truthy(v) { s(v) } else { fallback.into() }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `String.prototype.padEnd`.
fn pad_end(text: &str, width: usize) -> String {
    let pad = width.saturating_sub(utf16_len(text));
    format!("{text}{}", " ".repeat(pad))
}

fn is_str(v: J, expected: &str) -> bool {
    matches!(v, Some(Json::Leaf(Value::String(x))) if x == expected)
}

/// `v !== 'literal'` for a string literal.
fn not_str(v: J, expected: &str) -> bool {
    !is_str(v, expected)
}

/// `a === b` over scalars.
fn strict_eq(a: J, b: J) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Json::Leaf(x)), Some(Json::Leaf(y))) => match (x, y) {
            (Value::Number(p), Value::Number(q)) => p.as_f64() == q.as_f64(),
            _ => x == y,
        },
        _ => false,
    }
}

fn pf(v: J) -> f64 {
    parse_float(&jstr(v)).unwrap_or(f64::NAN)
}

fn branch(last: bool) -> &'static str {
    if last { "└─" } else { "├─" }
}

fn indent(last: bool) -> &'static str {
    if last { "   " } else { "│  " }
}

/// Substring of at most `n` characters.
fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn conf_in(v: J, levels: &[&str]) -> bool {
    levels.iter().any(|l| is_str(v, l))
}

fn is_array_nonempty(v: J) -> bool {
    !items(v).is_empty()
}

/* ---------------------------------- entry ---------------------------------- */

/// Lines for a [`BrandingResult`], each one a `console.log` call (a line may start with `\n`).
pub fn display_results_lines(result: &BrandingResult, options: &TerminalOptions) -> Vec<String> {
    let json = serde_json::to_string(result)
        .ok()
        .and_then(|text| Json::parse(&text).ok())
        .unwrap_or(Json::Leaf(Value::Null));
    display_results_json(&json, options)
}

/// The whole report as one string, newline-terminated.
pub fn display_results(result: &BrandingResult, options: &TerminalOptions) -> String {
    join_lines(&display_results_lines(result, options))
}

/// As [`display_results_lines`], over any loose JSON (keys in sorted order).
pub fn display_results_value(result: &Value, options: &TerminalOptions) -> Vec<String> {
    display_results_json(&Json::from_value(result), options)
}

/// As [`display_results_lines`], over JSON text, keeping the document's key order.
pub fn display_results_str(
    text: &str,
    options: &TerminalOptions,
) -> Result<Vec<String>, serde_json::Error> {
    Ok(display_results_json(&Json::parse(text)?, options))
}

pub fn join_lines(lines: &[String]) -> String {
    lines.iter().map(|l| format!("{l}\n")).collect()
}

pub fn display_results_json(data: &Json, options: &TerminalOptions) -> Vec<String> {
    let d = Some(data);
    let fmt = options.color_format.as_str();
    let mut out: Vec<String> = vec![];

    out.push(format!("\n{}", bold(&color::info("🎨 Brand Extraction"))));
    out.push(dim("│"));
    out.push(format!(
        "{} {}",
        dim("├─"),
        blue(&terminal_link(&jstr(at(d, "url")), &jstr(at(d, "url"))))
    ));
    out.push(format!(
        "{} {}",
        dim("├─"),
        dim(&time_string(
            at(d, "extractedAt"),
            options.utc_offset_minutes
        ))
    ));
    let pages = items(at(d, "pages"));
    if pages.len() > 1 {
        let urls: Vec<J> = pages.iter().map(|p| at(Some(p), "url")).collect();
        out.push(format!(
            "{} {}",
            dim("├─"),
            dim(&format!(
                "{} pages: {}",
                pages.len(),
                format_page_list(&urls)
            ))
        ));
    }
    display_coverage(&mut out, at(d, "coverage"));
    out.push(dim("│"));

    display_logo(&mut out, at(d, "logo"));
    display_favicons(&mut out, at(d, "favicons"));
    display_colors(&mut out, at(d, "colors"), fmt);
    display_typography(&mut out, at(d, "typography"));
    display_spacing(&mut out, at(d, "spacing"));
    display_border_radius(&mut out, at(d, "borderRadius"));
    display_borders(&mut out, at(d, "borders"), fmt);
    display_shadows(&mut out, at(d, "shadows"));
    display_gradients(&mut out, at(d, "gradients"));
    let components = at(d, "components");
    display_buttons(&mut out, at(components, "buttons"), fmt);
    display_badges(&mut out, at(components, "badges"), fmt);
    display_inputs(&mut out, at(components, "inputs"), fmt);
    display_links(&mut out, at(components, "links"), fmt);
    display_breakpoints(&mut out, at(d, "breakpoints"));
    display_icon_system(&mut out, at(d, "iconSystem"));
    display_frameworks(&mut out, at(d, "frameworks"));
    display_motion(&mut out, at(d, "motion"));
    display_wcag(&mut out, at(d, "wcag"));

    out.push(dim("│"));
    out.push(format!("{} {}", dim("└─"), color::success("✓ Complete")));
    out.push(String::new());

    if options.color {
        out
    } else {
        out.iter().map(|l| strip_sgr(l)).collect()
    }
}

/// `new Date(v).toLocaleTimeString('en-US', { minute: '2-digit', second: '2-digit' })` in a
/// fixed zone: `MM:SS`, or `Invalid Date`.
fn time_string(v: J, offset_minutes: i32) -> String {
    match parse_epoch_seconds(&jstr(v), offset_minutes) {
        Some(secs) => {
            let local = secs + i64::from(offset_minutes) * 60;
            format!(
                "{:02}:{:02}",
                local.div_euclid(60).rem_euclid(60),
                local.rem_euclid(60)
            )
        }
        None => "Invalid Date".into(),
    }
}

/// ISO 8601 (`YYYY-MM-DD`, optional `THH:MM[:SS[.fff]]`, optional `Z` or `±HH:MM`) to epoch
/// seconds. A time without a zone is read in `local_offset_minutes`, as `Date` reads it locally.
fn parse_epoch_seconds(text: &str, local_offset_minutes: i32) -> Option<i64> {
    static ISO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([0-9]{4})-([0-9]{2})-([0-9]{2})(?:[T ]([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:\.[0-9]+)?)?(Z|[+-][0-9]{2}:?[0-9]{2})?)?$")
            .expect("constant")
    });
    let m = ISO.captures(text.trim())?;
    let n = |i: usize| {
        m.get(i)
            .map_or(0, |g| g.as_str().parse::<i64>().unwrap_or(0))
    };
    let (y, mo, d) = (n(1), n(2), n(3));
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || n(4) > 24 || n(5) > 59 || n(6) > 59 {
        return None;
    }
    // Days from civil (Howard Hinnant).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let wall = days * 86_400 + n(4) * 3600 + n(5) * 60 + n(6);
    let offset = match m.get(7).map(|g| g.as_str()) {
        Some("Z") => 0,
        Some(z) => {
            let digits: String = z[1..].chars().filter(char::is_ascii_digit).collect();
            let minutes =
                digits[..2].parse::<i64>().ok()? * 60 + digits[2..].parse::<i64>().ok()?;
            if z.starts_with('-') {
                -minutes
            } else {
                minutes
            }
        }
        // Date-only forms are UTC; date-times without a zone are local.
        None if m.get(4).is_none() => 0,
        None => i64::from(local_offset_minutes),
    };
    Some(wall - offset * 60)
}

/// Paths of the crawled pages on one line (`formatPageList`): unparseable URLs are kept
/// verbatim, and more than six collapse into `+N more`.
pub fn format_page_list(urls: &[J]) -> String {
    const MAX: usize = 6;
    let paths: Vec<String> = urls
        .iter()
        .filter(|u| truthy(**u))
        .map(|u| {
            let raw = jstr(*u);
            match Url::parse(&raw) {
                Ok(parsed) if !parsed.path().is_empty() => clean(parsed.path()),
                Ok(_) => "/".into(),
                Err(_) => clean(&raw),
            }
        })
        .collect();
    if paths.len() <= MAX {
        paths.join(", ")
    } else {
        format!("{}, +{} more", paths[..MAX].join(", "), paths.len() - MAX)
    }
}

/* -------------------------------- sections --------------------------------- */

fn display_coverage(out: &mut Vec<String>, coverage: J) {
    if !truthy(coverage) {
        return;
    }
    let score = at(coverage, "score");
    let n = super::tailwind::num(score);
    let tint = if n >= 80.0 {
        color::success(&format!("{}/100 consistent", s(score)))
    } else if n >= 55.0 {
        color::warning(&format!("{}/100 consistent", s(score)))
    } else {
        red(&format!("{}/100 consistent", s(score)))
    };
    out.push(format!(
        "{} {tint}{}",
        dim("├─"),
        dim(&format!(" across {} pages", s(at(coverage, "totalPages"))))
    ));
    let outliers = items(at(coverage, "outliers"));
    if outliers.is_empty() {
        return;
    }
    let shown: Vec<String> = outliers
        .iter()
        .take(4)
        .map(|o| format!("{} {}", s(at(Some(o), "family")), s(at(Some(o), "token"))))
        .collect();
    let rest = outliers.len().saturating_sub(4);
    let more = if rest > 0 {
        format!(", +{rest} more")
    } else {
        String::new()
    };
    out.push(format!(
        "{} {}",
        dim("├─"),
        dim(&format!("page-local: {}{more}", shown.join(", ")))
    ));
}

fn display_logo(out: &mut Vec<String>, logo: J) {
    if !truthy(logo) {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Logo")));
    let url = at(logo, "url");
    if truthy(at(logo, "inline")) {
        let info = if truthy(at(logo, "color")) {
            format!(" · {}", s(at(logo, "color")))
        } else {
            String::new()
        };
        out.push(format!(
            "{} {}",
            dim("│  ├─"),
            dim(&format!(
                "inline {}{info}",
                or_text(at(logo, "source"), "svg")
            ))
        ));
        if truthy(url) && not_str(url, "/") {
            out.push(format!(
                "{} {}",
                dim("│  ├─"),
                blue(&terminal_link(&jstr(url), &jstr(url)))
            ));
        }
    } else if truthy(url) {
        out.push(format!(
            "{} {}",
            dim("│  ├─"),
            blue(&terminal_link(&jstr(url), &jstr(url)))
        ));
    }
    if truthy(at(logo, "width")) && truthy(at(logo, "height")) {
        out.push(format!(
            "{} {}",
            dim("│  ├─"),
            dim(&format!(
                "{}×{}px",
                s(at(logo, "width")),
                s(at(logo, "height"))
            ))
        ));
    }
    let zone = at(logo, "safeZone");
    if truthy(zone) {
        let side = |k: &str| at(zone, k);
        if ["top", "right", "bottom", "left"]
            .iter()
            .any(|k| super::tailwind::num(side(k)) > 0.0)
        {
            out.push(format!(
                "{} {}",
                dim("│  └─"),
                dim(&format!(
                    "Safe zone: {}px {}px {}px {}px",
                    s(side("top")),
                    s(side("right")),
                    s(side("bottom")),
                    s(side("left"))
                ))
            ));
        }
    }
    out.push(dim("│"));
}

fn display_favicons(out: &mut Vec<String>, favicons: J) {
    let list = items(favicons);
    if list.is_empty() {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Favicons")));
    for (i, f) in list.iter().enumerate() {
        let f = Some(f);
        let size = if truthy(at(f, "sizes")) {
            dim(&format!(" · {}", s(at(f, "sizes"))))
        } else {
            String::new()
        };
        let url = jstr(at(f, "url"));
        out.push(format!(
            "{} {} {}{size}",
            dim(&format!("│  {}", branch(i == list.len() - 1))),
            color::info(&pad_end(&s(at(f, "type")), 18)),
            terminal_link(&url, &url),
        ));
    }
    out.push(dim("│"));
}

/* ---------------------------------- colours --------------------------------- */

struct Formats {
    hex: String,
    rgb: String,
    lch: String,
    oklch: String,
}

/// The centralized conversion, or the input echoed in every notation when it cannot be parsed.
fn normalize_color_format(color: &str) -> Formats {
    match convert_color(color) {
        Some(c) => Formats {
            hex: c.hex,
            rgb: c.rgb,
            lch: c.lch,
            oklch: c.oklch,
        },
        None => Formats {
            hex: color.into(),
            rgb: color.into(),
            lch: color.into(),
            oklch: color.into(),
        },
    }
}

/// Swatch plus notation pair, as the component sections print a colour. The primary column
/// follows `--color-format`, the dim secondary never repeats it, and the swatch stays on hex
/// because the identity column must not move.
fn color_cell(color: &str, fmt: &str) -> String {
    let formats = normalize_color_format(color);
    let primary = match fmt {
        "source" => color.to_string(),
        "rgb" if !formats.rgb.is_empty() => formats.rgb.clone(),
        "lch" if !formats.lch.is_empty() => formats.lch.clone(),
        "oklch" if !formats.oklch.is_empty() => formats.oklch.clone(),
        _ => formats.hex.clone(),
    };
    let secondary = if fmt == "rgb" {
        &formats.hex
    } else {
        &formats.rgb
    };
    format!(
        "{} {} {}",
        bg_hex(&formats.hex, "  "),
        clean(&pad_end(&primary, 9)),
        clean(secondary)
    )
}

fn cell_of(v: J, fmt: &str) -> String {
    color_cell(&jstr(v), fmt)
}

struct Swatch {
    hex: String,
    rgb: String,
    lch: String,
    oklch: String,
    source: String,
    source_rank: u8,
    label: String,
    confidence: Option<String>,
    role: Option<String>,
    on_color: Option<String>,
    hover: Option<String>,
}

fn confidence_order(c: &Option<String>) -> f64 {
    match c.as_deref() {
        Some("high") => 3.0,
        Some("medium") => 2.0,
        Some("low") => 1.0,
        _ => f64::NAN,
    }
}

fn opt_text(v: J) -> Option<String> {
    truthy(v).then(|| jstr(v))
}

fn display_colors(out: &mut Vec<String>, colors: J, fmt: &str) {
    if !truthy(colors) {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Colors")));

    let mut all: Vec<Swatch> = vec![];

    for (role, value) in entries(at(colors, "semantic")) {
        let v = Some(value);
        if !truthy(v) || is_str(v, "rgba(0, 0, 0, 0)") || is_str(v, "transparent") {
            continue;
        }
        let source = jstr(v);
        let f = normalize_color_format(&source);
        all.push(Swatch {
            hex: f.hex,
            rgb: f.rgb,
            lch: f.lch,
            oklch: f.oklch,
            source,
            source_rank: 1,
            label: role.clone(),
            confidence: Some("high".into()),
            role: None,
            on_color: None,
            hover: None,
        });
    }

    const CSS_VARIABLE_LIMIT: usize = 15;
    const PALETTE_LIMIT: usize = 20;
    for (name, data) in entries(at(colors, "cssVariables"))
        .iter()
        .take(CSS_VARIABLE_LIMIT)
    {
        // Old shape: a bare string. New shape: an object with value and precomputed lch/oklch.
        let value = match data {
            Json::Leaf(Value::String(_)) => Some(data),
            other => at(Some(other), "value"),
        };
        if nullish(value) {
            continue;
        }
        let source = jstr(value);
        let f = normalize_color_format(&source);
        let precomputed = |key: &str, fallback: String| match data {
            Json::Obj(_) if truthy(at(Some(data), key)) => jstr(at(Some(data), key)),
            _ => fallback,
        };
        all.push(Swatch {
            lch: precomputed("lch", f.lch),
            oklch: precomputed("oklch", f.oklch),
            hex: f.hex,
            rgb: f.rgb,
            source,
            source_rank: 2,
            label: name.clone(),
            confidence: Some("high".into()),
            role: None,
            on_color: None,
            hover: None,
        });
    }

    let palette = items(at(colors, "palette"));
    for c in palette
        .iter()
        .filter(|c| conf_in(at(Some(c), "confidence"), &["high", "medium"]))
        .take(PALETTE_LIMIT)
    {
        let c = Some(c);
        let source = jstr(at(c, "color"));
        let f = normalize_color_format(&source);
        let pre = |key: &str, fallback: String| {
            if truthy(at(c, key)) {
                jstr(at(c, key))
            } else {
                fallback
            }
        };
        all.push(Swatch {
            lch: pre("lch", f.lch),
            oklch: pre("oklch", f.oklch),
            hex: f.hex,
            rgb: f.rgb,
            source,
            source_rank: 1,
            label: String::new(),
            confidence: at(c, "confidence").map(|v| jstr(Some(v))),
            role: at(c, "role").map(|v| jstr(Some(v))),
            on_color: opt_text(at(c, "onColor")),
            hover: opt_text(at(c, "hover")),
        });
    }

    // Deduplicate by hex, merging labels, preferring the authored notation and the highest
    // confidence.
    let mut unique: Vec<Swatch> = vec![];
    for color in all {
        let key = color.hex.to_lowercase();
        let Some(existing) = unique.iter_mut().find(|u| u.hex.to_lowercase() == key) else {
            unique.push(color);
            continue;
        };
        if !color.label.is_empty() {
            if existing.label.is_empty() {
                existing.label = color.label.clone();
            } else if !existing.label.split(", ").any(|l| l == color.label) {
                existing.label = format!("{}, {}", existing.label, color.label);
            }
        }
        // A declared custom property is the only true authored notation, so it outranks a
        // computed value when both collapse to the same hex.
        if !color.source.is_empty() && color.source_rank > existing.source_rank {
            existing.source = color.source;
            existing.source_rank = color.source_rank;
        }
        if confidence_order(&color.confidence) > confidence_order(&existing.confidence) {
            existing.confidence = color.confidence;
        }
    }

    // One line per colour: swatch, primary notation, role, secondary notation. lch is omitted
    // for compactness but stays in JSON output.
    let primary_of = |c: &Swatch| -> String {
        match fmt {
            "rgb" if !c.rgb.is_empty() => c.rgb.clone(),
            "lch" if !c.lch.is_empty() => c.lch.clone(),
            "oklch" if !c.oklch.is_empty() => c.oklch.clone(),
            "source" if !c.source.is_empty() => c.source.clone(),
            _ => c.hex.clone(),
        }
    };
    let width = unique
        .iter()
        .map(|c| utf16_len(&clean(&primary_of(c))))
        .fold(7, usize::max);
    let count = unique.len();
    for (index, entry) in unique.iter().enumerate() {
        let primary = pad_end(&clean(&primary_of(entry)), width);
        let secondary = clean(if fmt == "rgb" { &entry.hex } else { &entry.rgb });
        let conf = match entry.confidence.as_deref() {
            Some("high") => color::success("●"),
            Some("medium") => color::warning("●"),
            _ => gray("●"),
        };
        let on_swatch = match (&entry.on_color, entry.role.as_deref()) {
            (Some(on), Some("accent")) => {
                format!(" on:{}", bg_hex(&entry.hex, &fg_hex(on, " Aa ")))
            }
            _ => String::new(),
        };
        // Token identifiers are shown in full: short labels pad for alignment, long ones push
        // the rgb column right rather than being clipped.
        let role_label = match entry.role.as_deref() {
            Some(r) if !r.is_empty() && r != "palette" => r.to_string(),
            _ => String::new(),
        };
        let raw_label = clean(&if entry.label.is_empty() {
            role_label
        } else {
            entry.label.clone()
        });
        let label_text = dim(&if utf16_len(&raw_label) > 15 {
            format!("{raw_label} ")
        } else {
            pad_end(&raw_label, 15)
        });
        let rgb_text = dim(&pad_end(&secondary, 20));
        let hover = match (&entry.hover, entry.role.as_deref()) {
            (Some(h), Some("accent")) => dim(&format!(
                " hover:{}",
                clean(&format_color(h, if fmt == "source" { "hex" } else { fmt }))
            )),
            _ => String::new(),
        };
        out.push(format!(
            "{} {conf} {} {primary}  {label_text} {rgb_text}{on_swatch}{hover}",
            dim(&format!("│  {}", branch(index == count - 1))),
            bg_hex(&entry.hex, "  "),
        ));
    }

    let evidence = at(at(colors, "semanticEvidence"), "primary");
    if truthy(evidence) {
        let tokens = items(at(evidence, "tokens"));
        let token_text = if tokens.is_empty() {
            String::new()
        } else {
            let shown: Vec<String> = tokens.iter().take(2).map(|t| s(Some(t))).collect();
            format!(" ({})", shown.join(", "))
        };
        let alternates = items(at(evidence, "alternates"));
        let alternate_text = if is_str(at(evidence, "decision"), "refused")
            && !alternates.is_empty()
        {
            let colors: Vec<String> = alternates.iter().map(|a| s(at(Some(a), "color"))).collect();
            format!(": {}", colors.join(" "))
        } else {
            String::new()
        };
        out.push(dim(&format!(
            "│  primary {}, {}{token_text}{alternate_text}",
            s(at(evidence, "decision")),
            s(at(evidence, "reason"))
        )));
    }

    let css_extra = entries(at(colors, "cssVariables"))
        .len()
        .saturating_sub(CSS_VARIABLE_LIMIT);
    let remaining = css_extra + palette.len().saturating_sub(PALETTE_LIMIT);
    if remaining > 0 {
        out.push(format!(
            "{} {}",
            dim("│  └─"),
            dim(&format!("+{remaining} more in JSON"))
        ));
    }
    out.push(dim("│"));
}

/* -------------------------------- typography -------------------------------- */

fn display_typography(out: &mut Vec<String>, typography: J) {
    if !truthy(typography) {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Typography")));
    let sources = at(typography, "sources");

    let google = items(at(sources, "googleFonts"));
    if !google.is_empty() {
        let font_display = if truthy(at(sources, "fontDisplay")) {
            format!(" · font-display: {}", s(at(sources, "fontDisplay")))
        } else {
            String::new()
        };
        let shown: Vec<String> = google.iter().take(3).map(|g| s(Some(g))).collect();
        out.push(format!(
            "{} {}",
            dim("│  ├─"),
            dim(&format!("Fonts: {}{font_display}", shown.join(", ")))
        ));
        if google.len() > 3 {
            out.push(format!(
                "{} {}",
                dim("│  ├─"),
                dim(&format!("+{} more", google.len() - 3))
            ));
        }
    }

    let urls = items(at(sources, "urls"));
    for url in urls.iter().take(3) {
        let url = jstr(Some(url));
        out.push(format!(
            "{} {}",
            dim("│  ├─"),
            blue(&terminal_link(&url, &url))
        ));
    }
    if urls.len() > 3 {
        out.push(format!(
            "{} {}",
            dim("│  ├─"),
            dim(&format!("+{} more", urls.len() - 3))
        ));
    }

    // Group styles by family: unique sizes (largest first, with the first context that used
    // them) and non-regular weights.
    struct Family {
        name: String,
        sizes: Vec<(i64, Option<String>)>,
        weights: Vec<(bool, String)>,
    }
    let mut families: Vec<Family> = vec![];
    for style in items(at(typography, "styles")) {
        let st = Some(style);
        let family = at(st, "family");
        if !truthy(family) {
            continue;
        }
        let name = jstr(family);
        let idx = match families.iter().position(|f| f.name == name) {
            Some(i) => i,
            None => {
                families.push(Family {
                    name,
                    sizes: vec![],
                    weights: vec![],
                });
                families.len() - 1
            }
        };
        let fam = &mut families[idx];
        if truthy(at(st, "size")) {
            let parsed = pf(at(st, "size"));
            let px = if parsed.is_nan() {
                0
            } else {
                js_round(parsed) as i64
            };
            if px != 0 && !fam.sizes.iter().any(|(p, _)| *p == px) {
                fam.sizes.push((px, opt_text(at(st, "context"))));
            }
        }
        let weight = at(st, "weight");
        let is_regular =
            matches!(weight, Some(Json::Leaf(Value::Number(n))) if n.as_f64() == Some(400.0));
        if truthy(weight) && !is_regular {
            let key = (is_str(weight, &jstr(weight)), jstr(weight));
            if !fam.weights.contains(&key) {
                fam.weights.push(key);
            }
        }
    }
    let total = families.len();
    for (i, fam) in families.iter_mut().enumerate() {
        let last = i == total - 1;
        fam.sizes.sort_by_key(|(px, _)| std::cmp::Reverse(*px));
        let tokens: Vec<String> = fam
            .sizes
            .iter()
            .map(|(px, ctx)| match ctx {
                Some(c) => format!("{px}px {}", dim(&format!("({})", clean(c)))),
                None => format!("{px}px"),
            })
            .collect();
        let size_list = if tokens.is_empty() {
            String::new()
        } else {
            format!(" {}{}{}", dim("[ "), tokens.join(", "), dim(" ]"))
        };
        out.push(format!(
            "{} {}{size_list}",
            dim(&format!("│  {}", branch(last))),
            bold(&clean(&fam.name))
        ));
        fam.weights.sort_by(|a, b| {
            let (x, y) = (
                parse_float(&a.1).unwrap_or(f64::NAN),
                parse_float(&b.1).unwrap_or(f64::NAN),
            );
            x.partial_cmp(&y).unwrap_or(Ordering::Equal)
        });
        if !fam.weights.is_empty() {
            let list: Vec<String> = fam.weights.iter().map(|w| clean(&w.1)).collect();
            out.push(format!(
                "{} {}{}",
                dim(&format!("│  {}└─", indent(last))),
                dim("Weights: "),
                list.join(", ")
            ));
        }
    }

    let axes = items(at(sources, "variableAxes"));
    if !axes.is_empty() {
        let list: Vec<String> = axes
            .iter()
            .map(|a| {
                let a = Some(a);
                let range = if strict_eq(at(a, "min"), at(a, "max")) {
                    format!(" {}", s(at(a, "min")))
                } else {
                    format!(" {}–{}", s(at(a, "min")), s(at(a, "max")))
                };
                format!("{}{}", bold(&s(at(a, "axis"))), dim(&range))
            })
            .collect();
        out.push(format!(
            "{} {}{}",
            dim("│  ├─"),
            dim("Variable axes: "),
            list.join("  ")
        ));
    }

    let features = items(at(sources, "openTypeFeatures"));
    if !features.is_empty() {
        let list: Vec<String> = features.iter().take(10).map(|f| s(Some(f))).collect();
        out.push(format!(
            "{} {}{}",
            dim("│  ├─"),
            dim("OpenType: "),
            list.join(", ")
        ));
    }
    out.push(dim("│"));
}

fn display_spacing(out: &mut Vec<String>, spacing: J) {
    if !truthy(spacing) {
        return;
    }
    let values = items(at(spacing, "commonValues"));
    out.push(format!("{} {}", dim("├─"), bold("Spacing")));
    let scale = at(spacing, "scaleType");
    let scale = if nullish(scale) {
        "unknown".to_string()
    } else {
        s(scale)
    };
    out.push(format!(
        "{} {}",
        dim("│  ├─"),
        dim(&format!("System: {scale}"))
    ));
    let shown = values.len().min(15);
    for (i, v) in values.iter().take(15).enumerate() {
        let v = Some(v);
        // px is string | number: a merged payload carries the number.
        let px = if nullish(at(v, "px")) {
            String::new()
        } else {
            s(at(v, "px"))
        };
        let rem = if nullish(at(v, "rem")) {
            String::new()
        } else {
            s(at(v, "rem"))
        };
        out.push(format!(
            "{} {} {}",
            dim(&format!("│  {}", branch(i == shown - 1))),
            pad_end(&px, 8),
            dim(&rem)
        ));
    }
    out.push(dim("│"));
}

fn element_list(v: J) -> String {
    let list = items(v);
    if list.is_empty() {
        String::new()
    } else {
        let names: Vec<String> = list.iter().map(|e| s(Some(e))).collect();
        dim(&format!(" ({})", names.join(", ")))
    }
}

fn display_border_radius(out: &mut Vec<String>, radius: J) {
    let confident: Vec<&Json> = items(at(radius, "values"))
        .iter()
        .filter(|r| conf_in(at(Some(r), "confidence"), &["high", "medium"]))
        .collect();
    if confident.is_empty() {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Border Radius")));
    let shown = confident.len().min(12);
    for (i, r) in confident.iter().take(12).enumerate() {
        let r = Some(*r);
        out.push(format!(
            "{} {}{}",
            dim(&format!("│  {}", branch(i == shown - 1))),
            s(at(r, "value")),
            element_list(at(r, "elements"))
        ));
    }
    out.push(dim("│"));
}

fn display_borders(out: &mut Vec<String>, borders: J, fmt: &str) {
    let confident: Vec<&Json> = items(at(borders, "combinations"))
        .iter()
        .filter(|c| conf_in(at(Some(c), "confidence"), &["high", "medium"]))
        .collect();
    if confident.is_empty() {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Borders")));
    let shown = confident.len().min(10);
    for (i, combo) in confident.iter().take(10).enumerate() {
        let c = Some(*combo);
        let conf = if is_str(at(c, "confidence"), "high") {
            color::success("●")
        } else {
            color::warning("●")
        };
        out.push(format!(
            "{} {conf} {} {} {}{}",
            dim(&format!("│  {}", branch(i == shown - 1))),
            s(at(c, "width")),
            s(at(c, "style")),
            cell_of(at(c, "color"), fmt),
            element_list(at(c, "elements")),
        ));
    }
    if confident.len() > 10 {
        out.push(format!(
            "{} {}",
            dim("│  └─"),
            dim(&format!("+{} more", confident.len() - 10))
        ));
    }
    out.push(dim("│"));
}

fn display_shadows(out: &mut Vec<String>, shadows: J) {
    let mut confident: Vec<&Json> = items(shadows)
        .iter()
        .filter(|s| conf_in(at(Some(s), "confidence"), &["high", "medium"]))
        .collect();
    if confident.is_empty() {
        return;
    }
    // High before medium, then the most used.
    let rank = |s: &Json| {
        if is_str(at(Some(s), "confidence"), "high") {
            2
        } else {
            1
        }
    };
    let count = |s: &Json| {
        let n = super::tailwind::num(at(Some(s), "count"));
        if n.is_nan() { 0.0 } else { n }
    };
    confident.sort_by(|a, b| {
        rank(b)
            .cmp(&rank(a))
            .then(count(b).partial_cmp(&count(a)).unwrap_or(Ordering::Equal))
    });
    out.push(format!("{} {}", dim("├─"), bold("Shadows")));
    let total = confident.len();
    for (i, shadow) in confident.iter().take(8).enumerate() {
        let sh = Some(*shadow);
        let last = i == total.min(8) - 1 && total <= 8;
        let conf = if is_str(at(sh, "confidence"), "high") {
            color::success("●")
        } else {
            color::warning("●")
        };
        out.push(format!(
            "{} {conf} {}",
            dim(&format!("│  {}", branch(last))),
            s(at(sh, "shadow"))
        ));
    }
    if total > 8 {
        out.push(format!(
            "{} {}",
            dim("│  └─"),
            dim(&format!("+{} more", total - 8))
        ));
    }
    out.push(dim("│"));
}

fn display_gradients(out: &mut Vec<String>, gradients: J) {
    let list = items(gradients);
    if list.is_empty() {
        return;
    }
    static RGB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"rgba?\(([0-9]+),[{JS_WS}]*([0-9]+),[{JS_WS}]*([0-9]+)"
        ))
        .expect("constant")
    });
    out.push(format!("{} {}", dim("├─"), bold("Gradients")));
    let shown = list.len().min(5);
    for (i, g) in list.iter().take(5).enumerate() {
        let g = Some(g);
        let type_label = if truthy(at(g, "type")) {
            dim(&format!("{} · ", s(at(g, "type"))))
        } else {
            String::new()
        };
        let mut stops: Vec<String> = vec![];
        for stop in items(at(g, "stopColors")) {
            let Json::Leaf(Value::String(text)) = stop else {
                continue;
            };
            let Some(m) = RGB.captures(text) else {
                continue;
            };
            let ch = |k: usize| {
                m[k].parse::<u64>()
                    .map(|n| format!("{n:02x}"))
                    .unwrap_or_default()
            };
            let hex = format!("#{}{}{}", ch(1), ch(2), ch(3));
            if !stops.contains(&hex) {
                stops.push(hex);
            }
        }
        let swatches: Vec<String> = stops.iter().take(5).map(|h| bg_hex(h, "  ")).collect();
        let shown_stops = if swatches.is_empty() {
            let gradient = if nullish(at(g, "gradient")) {
                String::new()
            } else {
                s(at(g, "gradient"))
            };
            dim(&format!("{}…", head(&gradient, 50)))
        } else {
            swatches.join(" ")
        };
        let n = super::tailwind::num(at(g, "count"));
        let count_label = if n > 1.0 {
            dim(&format!(" ×{}", s(at(g, "count"))))
        } else {
            String::new()
        };
        out.push(format!(
            "{} {type_label}{shown_stops}{count_label}",
            dim(&format!("│  {}", branch(i == shown - 1)))
        ));
    }
    out.push(dim("│"));
}

/* ---------------------------------- components ------------------------------ */

type Props = Vec<(&'static str, String)>;

fn push_prop(props: &mut Props, key: &'static str, value: String) {
    props.push((key, value));
}

/// A colour that is neither transparent nor absent.
fn visible_color(v: J) -> bool {
    truthy(v) && not_str(v, "rgba(0, 0, 0, 0)") && not_str(v, "transparent")
}

/// A border that is not `none` and has a width.
fn visible_border(v: J) -> bool {
    truthy(v) && not_str(v, "none") && !jstr(v).contains("0px")
}

fn short_shadow(v: J) -> String {
    let shadow = s(v);
    if utf16_len(&shadow) > 40 {
        format!("{}...", head(&shadow, 37))
    } else {
        shadow
    }
}

fn print_props(out: &mut Vec<String>, prefix: &str, props: &Props) {
    for (i, (key, value)) in props.iter().enumerate() {
        out.push(format!(
            "{} {}{value}",
            dim(&format!("{prefix}{}", branch(i == props.len() - 1))),
            dim(&format!("{key}: "))
        ));
    }
}

fn display_buttons(out: &mut Vec<String>, buttons: J, fmt: &str) {
    // A button without a default state has nothing to print; it is skipped, not fatal.
    let confident: Vec<&Json> = items(buttons)
        .iter()
        .filter(|b| {
            is_str(at(Some(b), "confidence"), "high")
                && truthy(at(at(Some(b), "states"), "default"))
        })
        .collect();
    if confident.is_empty() {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Buttons")));
    let total = confident.len();
    for (index, btn) in confident.iter().take(6).enumerate() {
        let states = at(Some(*btn), "states");
        let last = index == total.min(6) - 1 && total <= 6;
        let (btn_branch, btn_indent) = (branch(last), indent(last));

        let default_bg = at(at(states, "default"), "backgroundColor");
        let header = match default_bg {
            Some(Json::Leaf(Value::String(bg)))
                if bg.contains("rgba(0, 0, 0, 0)") || bg == "transparent" =>
            {
                bold("Variant: transparent")
            }
            Some(Json::Leaf(Value::String(_))) => {
                bold(&format!("Variant: {}", cell_of(default_bg, fmt)))
            }
            _ => bold(&format!("Variant: {}", s(default_bg))),
        };
        out.push(format!("{} {header}", dim(&format!("│  {btn_branch}"))));

        let order = [
            ("default", "Default"),
            ("hover", "Hover"),
            ("active", "Active"),
            ("focus", "Focus"),
        ];
        let available: Vec<_> = order
            .iter()
            .filter(|(k, _)| truthy(at(states, k)))
            .collect();
        for (state_index, (key, label)) in available.iter().enumerate() {
            let state = at(states, key);
            let state_last = state_index == available.len() - 1;
            out.push(format!(
                "{} {}",
                dim(&format!("│  {btn_indent}{}", branch(state_last))),
                color::info(label)
            ));

            let mut props: Props = vec![];
            if visible_color(at(state, "backgroundColor")) {
                push_prop(&mut props, "bg", cell_of(at(state, "backgroundColor"), fmt));
            }
            if truthy(at(state, "color")) {
                push_prop(&mut props, "text", cell_of(at(state, "color"), fmt));
            }
            if *key == "default" {
                if truthy(at(state, "padding")) && not_str(at(state, "padding"), "0px") {
                    push_prop(&mut props, "padding", s(at(state, "padding")));
                }
                if truthy(at(state, "borderRadius")) && not_str(at(state, "borderRadius"), "0px") {
                    push_prop(&mut props, "radius", s(at(state, "borderRadius")));
                }
            }
            if visible_border(at(state, "border")) {
                push_prop(&mut props, "border", s(at(state, "border")));
            }
            if truthy(at(state, "boxShadow")) && not_str(at(state, "boxShadow"), "none") {
                push_prop(&mut props, "shadow", short_shadow(at(state, "boxShadow")));
            }
            if truthy(at(state, "outline")) && not_str(at(state, "outline"), "none") {
                push_prop(&mut props, "outline", s(at(state, "outline")));
            }
            if truthy(at(state, "transform")) && not_str(at(state, "transform"), "none") {
                push_prop(&mut props, "transform", s(at(state, "transform")));
            }
            if truthy(at(state, "opacity")) && not_str(at(state, "opacity"), "1") {
                push_prop(&mut props, "opacity", s(at(state, "opacity")));
            }
            let state_indent = indent(state_last);
            print_props(out, &format!("│  {btn_indent}{state_indent}"), &props);
        }
    }
    if total > 6 {
        out.push(format!(
            "{} {}",
            dim("│  └─"),
            dim(&format!("+{} more", total - 6))
        ));
    }
    out.push(dim("│"));
}

fn display_badges(out: &mut Vec<String>, badges: J, fmt: &str) {
    let confident: Vec<&Json> = items(at(badges, "all"))
        .iter()
        .filter(|b| is_str(at(Some(b), "confidence"), "high"))
        .collect();
    if confident.is_empty() {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Badges / Tags / Pills")));

    let variants = [
        ("error", "Error"),
        ("warning", "Warning"),
        ("success", "Success"),
        ("info", "Info"),
        ("neutral", "Neutral"),
    ];
    const MAX_DISPLAY: usize = 8;
    let mut displayed = 0usize;
    for (variant_index, (key, label)) in variants.iter().enumerate() {
        if displayed >= MAX_DISPLAY {
            continue;
        }
        let of_variant: Vec<&&Json> = confident
            .iter()
            .filter(|b| is_str(at(Some(b), "variant"), key))
            .collect();
        if of_variant.is_empty() {
            continue;
        }
        let full = displayed + of_variant.len() >= MAX_DISPLAY;
        let is_last_variant = variant_index == variants.len() - 1 || full;
        let (variant_branch, variant_indent) = if is_last_variant && full {
            ("└─", "   ")
        } else {
            ("├─", "│  ")
        };
        out.push(format!(
            "{} {}",
            dim(&format!("│  {variant_branch}")),
            bold(label)
        ));

        let to_show: Vec<_> = of_variant
            .iter()
            .take(2.min(MAX_DISPLAY - displayed))
            .collect();
        for (badge_index, badge) in to_show.iter().enumerate() {
            if displayed >= MAX_DISPLAY {
                continue;
            }
            let b = Some(***badge);
            let badge_last = badge_index == to_show.len() - 1;
            let type_label = if truthy(at(b, "isRounded")) {
                "Pill"
            } else if is_str(at(b, "styleType"), "outline") {
                "Outline"
            } else if is_str(at(b, "styleType"), "subtle") {
                "Subtle"
            } else {
                "Filled"
            };
            out.push(format!(
                "{} {}",
                dim(&format!("│  {variant_indent}{}", branch(badge_last))),
                color::info(type_label)
            ));
            let mut props: Props = vec![];
            if visible_color(at(b, "backgroundColor")) {
                push_prop(&mut props, "bg", cell_of(at(b, "backgroundColor"), fmt));
            }
            if truthy(at(b, "color")) {
                push_prop(&mut props, "text", cell_of(at(b, "color"), fmt));
            }
            if truthy(at(b, "padding")) && not_str(at(b, "padding"), "0px") {
                push_prop(&mut props, "padding", s(at(b, "padding")));
            }
            if truthy(at(b, "borderRadius")) && not_str(at(b, "borderRadius"), "0px") {
                push_prop(&mut props, "radius", s(at(b, "borderRadius")));
            }
            if truthy(at(b, "fontSize")) {
                push_prop(&mut props, "font-size", s(at(b, "fontSize")));
            }
            let weight = at(b, "fontWeight");
            if truthy(weight) && not_str(weight, "400") && not_str(weight, "normal") {
                push_prop(&mut props, "font-weight", s(weight));
            }
            if visible_border(at(b, "border")) {
                push_prop(&mut props, "border", s(at(b, "border")));
            }
            print_props(
                out,
                &format!("│  {variant_indent}{}", indent(badge_last)),
                &props,
            );
            displayed += 1;
        }
    }
    if confident.len() > MAX_DISPLAY {
        out.push(format!(
            "{} {}",
            dim("│  └─"),
            dim(&format!("+{} more", confident.len() - MAX_DISPLAY))
        ));
    }
    out.push(dim("│"));
}

fn display_inputs(out: &mut Vec<String>, inputs: J, fmt: &str) {
    let groups = [
        ("Text Inputs", at(inputs, "text")),
        ("Checkboxes", at(inputs, "checkbox")),
        ("Radio Buttons", at(inputs, "radio")),
        ("Select Dropdowns", at(inputs, "select")),
    ];
    let present: Vec<&(&str, J)> = groups
        .iter()
        .filter(|(_, g)| is_array_nonempty(*g))
        .collect();
    if present.is_empty() {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Inputs")));

    for (gi, (name, group)) in present.iter().enumerate() {
        let group_last = gi == present.len() - 1;
        let group_indent = indent(group_last);
        out.push(format!(
            "{} {}",
            dim(&format!("│  {}", branch(group_last))),
            bold(name)
        ));
        let list = items(*group);
        for (index, input) in list.iter().enumerate() {
            let input = Some(input);
            let last = index == list.len() - 1;
            let ind = indent(last);
            out.push(format!(
                "{} {}",
                dim(&format!("│  {group_indent}{}", branch(last))),
                color::info(&s(at(input, "specificType")))
            ));

            let states = at(input, "states");
            let default = at(states, "default");
            let has_focus = truthy(at(states, "focus"));
            out.push(format!(
                "{} {}",
                dim(&format!("│  {group_indent}{ind}├─")),
                color::info("Default")
            ));

            let mut props: Props = vec![];
            if visible_color(at(default, "backgroundColor")) {
                push_prop(
                    &mut props,
                    "bg",
                    cell_of(at(default, "backgroundColor"), fmt),
                );
            }
            if truthy(at(default, "color")) {
                push_prop(&mut props, "text", cell_of(at(default, "color"), fmt));
            }
            if visible_border(at(default, "border")) {
                push_prop(&mut props, "border", s(at(default, "border")));
            }
            if truthy(at(default, "padding")) && not_str(at(default, "padding"), "0px") {
                push_prop(&mut props, "padding", s(at(default, "padding")));
            }
            if truthy(at(default, "borderRadius")) && not_str(at(default, "borderRadius"), "0px") {
                push_prop(&mut props, "radius", s(at(default, "borderRadius")));
            }
            for (i, (key, value)) in props.iter().enumerate() {
                let prop_last = i == props.len() - 1 && !has_focus;
                out.push(format!(
                    "{} {}{value}",
                    dim(&format!("│  {group_indent}{ind}│  {}", branch(prop_last))),
                    dim(&format!("{key}: "))
                ));
            }

            if has_focus {
                let focus = at(states, "focus");
                out.push(format!(
                    "{} {}",
                    dim(&format!("│  {group_indent}{ind}└─")),
                    color::info("Focus")
                ));
                let mut focus_props: Props = vec![];
                if truthy(at(focus, "backgroundColor")) {
                    push_prop(
                        &mut focus_props,
                        "bg",
                        cell_of(at(focus, "backgroundColor"), fmt),
                    );
                }
                if truthy(at(focus, "border")) {
                    push_prop(&mut focus_props, "border", s(at(focus, "border")));
                }
                if truthy(at(focus, "borderColor")) {
                    push_prop(
                        &mut focus_props,
                        "border-color",
                        cell_of(at(focus, "borderColor"), fmt),
                    );
                }
                if truthy(at(focus, "boxShadow")) && not_str(at(focus, "boxShadow"), "none") {
                    push_prop(
                        &mut focus_props,
                        "shadow",
                        short_shadow(at(focus, "boxShadow")),
                    );
                }
                if truthy(at(focus, "outline")) && not_str(at(focus, "outline"), "none") {
                    push_prop(&mut focus_props, "outline", s(at(focus, "outline")));
                }
                print_props(out, &format!("│  {group_indent}{ind}   "), &focus_props);
            }
        }
    }
    out.push(dim("│"));
}

fn display_links(out: &mut Vec<String>, links: J, fmt: &str) {
    let list = items(links);
    if list.is_empty() {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Links")));
    let shown = list.len().min(6);
    for (index, link) in list.iter().take(6).enumerate() {
        let l = Some(link);
        let last = index == shown - 1;
        let link_indent = indent(last);
        out.push(format!(
            "{} {}",
            dim(&format!("│  {}", branch(last))),
            cell_of(at(l, "color"), fmt)
        ));

        let states = at(l, "states");
        let default = at(states, "default");
        if truthy(default) {
            let hover = at(states, "hover");
            let has_hover = truthy(hover);
            let decoration = at(default, "textDecoration");
            let has_decoration = truthy(decoration) && not_str(decoration, "none");
            if has_decoration || has_hover {
                out.push(format!(
                    "{} {}",
                    dim(&format!("│  {link_indent}├─")),
                    color::info("Default")
                ));
                if has_decoration {
                    out.push(format!(
                        "{} {}",
                        dim(&format!("│  {link_indent}│  {}", branch(!has_hover))),
                        dim(&format!("decoration: {}", s(decoration)))
                    ));
                }
            }
            if has_hover {
                out.push(format!(
                    "{} {}",
                    dim(&format!("│  {link_indent}└─")),
                    color::info("Hover")
                ));
                let mut props: Props = vec![];
                if truthy(at(hover, "color")) {
                    push_prop(&mut props, "color", cell_of(at(hover, "color"), fmt));
                }
                if truthy(at(hover, "textDecoration")) {
                    push_prop(&mut props, "decoration", s(at(hover, "textDecoration")));
                }
                print_props(out, &format!("│  {link_indent}   "), &props);
            }
        } else {
            // Old shape: the decoration sits on the link itself.
            let decoration = at(l, "textDecoration");
            if truthy(decoration) && not_str(decoration, "none") {
                out.push(format!(
                    "{} {}",
                    dim(&format!("│  {link_indent}└─")),
                    dim(&format!("decoration: {}", s(decoration)))
                ));
            }
        }
    }
    if list.len() > 6 {
        out.push(format!(
            "{} {}",
            dim("│  └─"),
            dim(&format!("+{} more", list.len() - 6))
        ));
    }
    out.push(dim("│"));
}

/* ----------------------------------- misc ----------------------------------- */

fn display_breakpoints(out: &mut Vec<String>, breakpoints: J) {
    // Largest first; entries without a numeric px are dropped.
    let mut sorted: Vec<&Json> = items(breakpoints)
        .iter()
        .filter(|bp| truthy(at(Some(bp), "px")) && !pf(at(Some(bp), "px")).is_nan())
        .collect();
    if sorted.is_empty() {
        return;
    }
    sorted.sort_by(|a, b| {
        pf(at(Some(b), "px"))
            .partial_cmp(&pf(at(Some(a), "px")))
            .unwrap_or(Ordering::Equal)
    });
    out.push(format!("{} {}", dim("├─"), bold("Breakpoints")));
    let list: Vec<String> = sorted.iter().map(|bp| s(at(Some(*bp), "px"))).collect();
    out.push(format!("{} {}", dim("│  └─"), list.join(" → ")));
    out.push(dim("│"));
}

fn display_icon_system(out: &mut Vec<String>, systems: J) {
    let list = items(systems);
    if list.is_empty() {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Icon System")));
    for (i, system) in list.iter().enumerate() {
        let sys = Some(system);
        let sizes = match at(sys, "sizes") {
            Some(Json::Arr(a)) => {
                let list: Vec<String> = a.iter().map(|x| s(Some(x))).collect();
                format!(" · {}", list.join(", "))
            }
            _ => String::new(),
        };
        let version = if truthy(at(sys, "version")) {
            format!(" {}", s(at(sys, "version")))
        } else {
            String::new()
        };
        out.push(format!(
            "{} {}{version} {}{sizes}",
            dim(&format!("│  {}", branch(i == list.len() - 1))),
            s(at(sys, "name")),
            dim(&s(at(sys, "type"))),
        ));
    }
    out.push(dim("│"));
}

fn display_frameworks(out: &mut Vec<String>, frameworks: J) {
    let list = items(frameworks);
    if list.is_empty() {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Frameworks")));
    for (i, fw) in list.iter().enumerate() {
        let fw = Some(fw);
        let conf = if is_str(at(fw, "confidence"), "high") {
            color::success("●")
        } else {
            color::warning("●")
        };
        let share = match at(fw, "coverage") {
            Some(Json::Leaf(Value::Number(n))) => dim(&format!(
                " · {}% of page",
                js_num(js_round(n.as_f64().unwrap_or(0.0) * 100.0))
            )),
            _ => String::new(),
        };
        let version = if truthy(at(fw, "version")) {
            format!(" {}", s(at(fw, "version")))
        } else {
            String::new()
        };
        out.push(format!(
            "{} {conf} {}{version}{share} {}",
            dim(&format!("│  {}", branch(i == list.len() - 1))),
            s(at(fw, "name")),
            dim(&s(at(fw, "evidence"))),
        ));
    }
    out.push(dim("│"));
}

fn join_values(v: J, sep: &str) -> String {
    items(v)
        .iter()
        .map(|x| s(Some(x)))
        .collect::<Vec<_>>()
        .join(sep)
}

fn display_motion(out: &mut Vec<String>, motion: J) {
    if !truthy(motion) {
        return;
    }
    // A payload can arrive from a merge, the MCP tools or an older extraction where one of
    // these lists is absent.
    let durations = items(at(motion, "durations"));
    let easings = items(at(motion, "easings"));
    let animations = items(at(motion, "animations"));
    if durations.is_empty() && animations.is_empty() {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("Motion")));

    if !durations.is_empty() {
        let values: Vec<String> = durations
            .iter()
            .map(|d| bold(&s(or(at(Some(d), "value"), Some(d)))))
            .collect();
        out.push(format!(
            "{} {}{}",
            dim("│  ├─"),
            dim("Scale  "),
            values.join("  ")
        ));
    }

    if let Some(top) = easings.first() {
        let top = Some(top);
        let kind = at(top, "type");
        let type_label = if truthy(kind) && not_str(kind, "custom") {
            dim(&format!(" ({})", s(kind)))
        } else {
            String::new()
        };
        out.push(format!(
            "{} {}{}{type_label}",
            dim("│  ├─"),
            dim("Easing "),
            s(at(top, "value"))
        ));
    }

    let deltas = items(at(motion, "interactiveDeltas"));
    let contexts: Vec<&(String, Json)> = entries(at(motion, "contexts"))
        .iter()
        .filter(|(_, v)| super::tailwind::num(at(Some(v), "count")) > 0.0)
        .collect();
    if !contexts.is_empty() {
        out.push(format!("{} {}", dim("│  ├─"), dim("By context")));
        for (i, (name, v)) in contexts.iter().enumerate() {
            let v = Some(v);
            let last = i == contexts.len() - 1 && deltas.is_empty() && animations.is_empty();
            let easing = at(v, "easingType");
            let easing_label = if truthy(easing) && not_str(easing, "custom") {
                format!(" · {}", s(easing))
            } else {
                String::new()
            };
            let props = if items(at(v, "props")).is_empty() {
                String::new()
            } else {
                let shown: Vec<String> = items(at(v, "props"))
                    .iter()
                    .take(3)
                    .map(|p| s(Some(p)))
                    .collect();
                dim(&format!(" [{}]", shown.join(", ")))
            };
            out.push(format!(
                "{} {}{}{props}",
                dim(&format!("│  │  {}", branch(last))),
                bold(&clean(name)),
                dim(&format!(
                    "  {}{easing_label}",
                    join_values(at(v, "durations"), " / ")
                ))
            ));
        }
    }

    // Hover patterns, one per tag and pattern.
    if !deltas.is_empty() {
        let mut seen: Vec<(String, &Json)> = vec![];
        for d in deltas {
            let key = format!(
                "{}:{}",
                jstr(at(Some(d), "tag")),
                jstr(at(Some(d), "pattern"))
            );
            if !seen.iter().any(|(k, _)| *k == key) {
                seen.push((key, d));
            }
        }
        out.push(format!("{} {}", dim("│  ├─"), dim("Hover patterns")));
        let shown = seen.len().min(6);
        for (i, (_, d)) in seen.iter().take(6).enumerate() {
            let d = Some(*d);
            let last = i == shown - 1 && animations.is_empty();
            let label = if truthy(at(d, "text")) {
                dim(&format!(" \"{}\"", s(at(d, "text"))))
            } else {
                String::new()
            };
            out.push(format!(
                "{} {}{}{label}",
                dim(&format!("│  │  {}", branch(last))),
                bold(&s(at(d, "pattern"))),
                dim(&format!(" {}", s(at(d, "tag"))))
            ));
        }
    }

    if !animations.is_empty() {
        out.push(format!("{} {}", dim("│  └─"), dim("Keyframes")));
        let shown = animations.len().min(6);
        for (i, a) in animations.iter().take(6).enumerate() {
            let a = Some(a);
            let duration = if truthy(at(a, "duration")) {
                dim(&format!(" {}", s(at(a, "duration"))))
            } else {
                String::new()
            };
            let ctx = if is_array_nonempty(at(a, "contexts")) {
                dim(&format!(" [{}]", join_values(at(a, "contexts"), ", ")))
            } else {
                String::new()
            };
            out.push(format!(
                "{} {}{duration}{ctx}",
                dim(&format!("│     {}", branch(i == shown - 1))),
                s(at(a, "name"))
            ));
        }
    }
    out.push(dim("│"));
}

fn grade_of(pair: &Json) -> String {
    let value = pair.to_value();
    let grade = grade_wcag_pair(&value);
    let has_pass_aa = value.get("passAA").is_some();
    match grade {
        "fail" => color::error("fail"),
        "AA-large" if !has_pass_aa => color::warning("AA-Large"),
        "AA-large" => color::success("AA large"),
        "AA" => color::success("AA "),
        other => color::success(other),
    }
}

fn display_wcag(out: &mut Vec<String>, wcag: J) {
    let pairs = items(wcag);
    if pairs.is_empty() {
        return;
    }
    out.push(format!("{} {}", dim("├─"), bold("WCAG Contrast")));

    let aa = |p: &&Json| passes_aa(&p.to_value());
    let static_pairs: Vec<&Json> = pairs
        .iter()
        .filter(|p| !truthy(at(Some(p), "source")))
        .collect();
    let state_pairs: Vec<&Json> = pairs
        .iter()
        .filter(|p| is_str(at(Some(p), "source"), "state"))
        .collect();
    let passing = static_pairs.iter().filter(|p| aa(p));
    let failing = static_pairs.iter().filter(|p| !aa(p));
    let shown: Vec<&Json> = passing.take(5).chain(failing.take(3)).copied().collect();

    let render = |out: &mut Vec<String>, pair: &Json, branch: &str| {
        let p = Some(pair);
        // A pair from an older extraction or a hand-built payload may lack a colour.
        let state_tag = if truthy(at(p, "state")) {
            dim(&format!(" [{}]", s(at(p, "state"))))
        } else {
            String::new()
        };
        out.push(format!(
            "{} {} {}  {}  {}{state_tag}  {}",
            dim(&format!("│  {branch}")),
            swatch(at(p, "fg")),
            swatch(at(p, "bg")),
            bold(&format!("{}:1", s(at(p, "ratio")))),
            grade_of(pair),
            dim(&format!("{} / {}", s(at(p, "fg")), s(at(p, "bg")))),
        ));
    };

    for (i, pair) in shown.iter().enumerate() {
        render(
            out,
            pair,
            branch(i == shown.len() - 1 && state_pairs.is_empty()),
        );
    }
    if !state_pairs.is_empty() {
        out.push(format!("{} {}", dim("│  ├─"), bold("Interactive states")));
        let failing_first: Vec<&Json> = state_pairs
            .iter()
            .filter(|p| !aa(p))
            .chain(state_pairs.iter().filter(|p| aa(p)))
            .take(8)
            .copied()
            .collect();
        for (i, pair) in failing_first.iter().enumerate() {
            render(out, pair, branch(i == failing_first.len() - 1));
        }
    }
    out.push(dim("│"));
}
