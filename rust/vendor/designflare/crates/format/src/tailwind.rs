//! Tailwind CSS v4 theme generator (port of `lib/formatters/tailwind.ts`).
//!
//! Emits an `@theme` block containing ONLY values observed on the page: no generated
//! 50..950 ramps, no invented shades, no derived hover or on-color variants. v4 only; the
//! output is plain CSS custom properties, so nothing here depends on Tailwind.
//!
//! The reference takes loosely typed input, so the logic runs over [`Json`], an
//! insertion-ordered JSON tree. Objects keep JavaScript enumeration order (integer-like keys
//! first, then insertion order), which decides which colour wins a dedupe tie. Going through a
//! `BrandingResult` or a `serde_json::Value` yields sorted keys instead.
use designflare_color::colors::{convert_color, delta_e};
use designflare_color::shadow_parse::{shadow_depth, split_shadow_layers};
use designflare_model::model::BrandingResult;
use designflare_model::normalize::{parse_float, spacing_base};
use designflare_tokens::drift::{JS_WS, js_num, js_string, js_to_number, js_trim, js_truthy};
use regex::Regex;
use serde::Deserialize;
use serde::de::{Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Number, Value};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::LazyLock;

/// The Tailwind major this emitter targets.
pub const TAILWIND_TARGET_MAJOR: u32 = 4;

/// Every Tailwind theme namespace this emitter writes into.
pub const TAILWIND_NAMESPACES: [&str; 10] = [
    "--color-*",
    "--font-*",
    "--text-*",
    "--font-weight-*",
    "--tracking-*",
    "--spacing",
    "--spacing-*",
    "--radius-*",
    "--shadow-*",
    "--breakpoint-*",
];

/// Perceptual distance under which two colours are treated as the same token.
const DEDUPE_DELTA_E: f64 = 15.0;
/// Upper bound on colour tokens.
const MAX_COLORS: usize = 24;
/// Share of the leading value's usage a value must reach to earn a token.
const MIN_USAGE_SHARE: f64 = 0.2;

/// Renderer options (the reference's `{ version }`).
#[derive(Debug, Clone, Default)]
pub struct TailwindOptions {
    pub version: Option<String>,
}

/* ------------------------------ ordered JSON ------------------------------- */

/// A JSON tree whose objects keep JavaScript key-enumeration order.
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Obj(Vec<(String, Json)>),
    Arr(Vec<Json>),
    Leaf(Value),
}

fn array_index(key: &str) -> Option<u32> {
    let canonical = key == "0" || key.starts_with(|c: char| ('1'..='9').contains(&c));
    if !canonical || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|&n| n != u32::MAX)
}

fn js_key_order(mut entries: Vec<(String, Json)>) -> Vec<(String, Json)> {
    entries.sort_by_key(|(k, _)| array_index(k).map_or((1, 0), |n| (0, n)));
    entries
}

impl Json {
    /// Sorted-key `Value` in, JS-ordered tree out.
    pub fn from_value(v: &Value) -> Json {
        match v {
            Value::Object(o) => Json::Obj(js_key_order(
                o.iter()
                    .map(|(k, v)| (k.clone(), Json::from_value(v)))
                    .collect(),
            )),
            Value::Array(a) => Json::Arr(a.iter().map(Json::from_value).collect()),
            other => Json::Leaf(other.clone()),
        }
    }

    /// Parses JSON text, keeping the document's key order.
    pub fn parse(text: &str) -> Result<Json, serde_json::Error> {
        serde_json::from_str(text)
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(e) => e.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub(crate) fn to_value(&self) -> Value {
        match self {
            Json::Obj(e) => {
                Value::Object(e.iter().map(|(k, v)| (k.clone(), v.to_value())).collect())
            }
            Json::Arr(a) => Value::Array(a.iter().map(Json::to_value).collect()),
            Json::Leaf(v) => v.clone(),
        }
    }
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Json;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Json, E> {
                Ok(Json::Leaf(Value::Bool(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Json, E> {
                Ok(Json::Leaf(Value::from(v)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Json, E> {
                Ok(Json::Leaf(Value::from(v)))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Json, E> {
                Ok(Json::Leaf(
                    Number::from_f64(v).map_or(Value::Null, Value::Number),
                ))
            }
            fn visit_str<E>(self, v: &str) -> Result<Json, E> {
                Ok(Json::Leaf(Value::String(v.to_string())))
            }
            fn visit_unit<E>(self) -> Result<Json, E> {
                Ok(Json::Leaf(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
                let mut out = vec![];
                while let Some(v) = seq.next_element::<Json>()? {
                    out.push(v);
                }
                Ok(Json::Arr(out))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
                let mut entries: Vec<(String, Json)> = vec![];
                let mut seen: HashMap<String, usize> = HashMap::new();
                while let Some((k, v)) = map.next_entry::<String, Json>()? {
                    // JSON.parse: a repeated key keeps its first position and takes the last value.
                    match seen.get(&k) {
                        Some(&i) => entries[i].1 = v,
                        None => {
                            seen.insert(k.clone(), entries.len());
                            entries.push((k, v));
                        }
                    }
                }
                Ok(Json::Obj(js_key_order(entries)))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// An optional borrowed node: `None` is JavaScript `undefined`.
pub(crate) type J<'a> = Option<&'a Json>;

/// `v?.key`.
pub(crate) fn at<'a>(v: J<'a>, key: &str) -> J<'a> {
    v.and_then(|j| j.get(key))
}

/// `v == null`.
pub(crate) fn nullish(v: J) -> bool {
    matches!(v, None | Some(Json::Leaf(Value::Null)))
}

/// `a ?? b`.
pub(crate) fn or<'a>(a: J<'a>, b: J<'a>) -> J<'a> {
    if nullish(a) { b } else { a }
}

/// JavaScript truthiness.
pub(crate) fn truthy(v: J) -> bool {
    match v {
        None => false,
        Some(Json::Leaf(x)) => js_truthy(Some(x)),
        Some(_) => true,
    }
}

/// `String(v)`.
pub(crate) fn jstr(v: J) -> String {
    match v {
        None => "undefined".into(),
        Some(j) => js_string(Some(&j.to_value())),
    }
}

/// `Number(v)`.
pub(crate) fn num(v: J) -> f64 {
    match v {
        None => f64::NAN,
        Some(j) => js_to_number(Some(&j.to_value())),
    }
}

/// `v ?? []` for something iterated with `for..of` / `.map`; non-arrays yield nothing.
pub(crate) fn items<'a>(v: J<'a>) -> &'a [Json] {
    match v {
        Some(Json::Arr(a)) => a,
        _ => &[],
    }
}

/// `Object.entries(v ?? {})`.
pub(crate) fn entries<'a>(v: J<'a>) -> &'a [(String, Json)] {
    match v {
        Some(Json::Obj(e)) => e,
        _ => &[],
    }
}

fn is_str(v: J, s: &str) -> bool {
    matches!(v, Some(Json::Leaf(Value::String(x))) if x == s)
}

fn pf(s: &str) -> f64 {
    parse_float(s).unwrap_or(f64::NAN)
}

fn cmp_f(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
}

/* --------------------------------- entry ----------------------------------- */

/// One `--name: value;` declaration inside the `@theme` block.
struct Entry {
    name: String,
    value: String,
    /// Rendered as a trailing comment: where the value came from.
    note: Option<String>,
}

fn entry(name: String, value: String, note: Option<String>) -> Entry {
    Entry { name, value, note }
}

/// A truthy `note` from a loosely typed field.
fn note_of(v: J) -> Option<String> {
    truthy(v).then(|| jstr(v))
}

/// Serialize an extraction as a Tailwind v4 theme. Goes through text so field order (which
/// decides dedupe winners and variable names) is the struct's, not a sorted `Value`'s.
pub fn generate_tailwind_theme(result: &BrandingResult, options: &TailwindOptions) -> String {
    let json = serde_json::to_string(result)
        .ok()
        .and_then(|text| Json::parse(&text).ok())
        .unwrap_or(Json::Leaf(Value::Null));
    generate_tailwind_theme_json(&json, options)
}

/// As [`generate_tailwind_theme`], over any loose JSON (keys in sorted order).
pub fn generate_tailwind_theme_value(result: &Value, options: &TailwindOptions) -> String {
    generate_tailwind_theme_json(&Json::from_value(result), options)
}

/// As [`generate_tailwind_theme`], over JSON text, keeping the document's key order.
pub fn generate_tailwind_theme_str(
    text: &str,
    options: &TailwindOptions,
) -> Result<String, serde_json::Error> {
    Ok(generate_tailwind_theme_json(&Json::parse(text)?, options))
}

pub fn generate_tailwind_theme_json(result: &Json, options: &TailwindOptions) -> String {
    let r = Some(result);
    let sections = [
        ("Colors", build_colors(r)),
        ("Typography", build_typography(r)),
        ("Spacing", build_spacing(r)),
        ("Radius", build_radius(r)),
        ("Shadows", build_shadows(r)),
        ("Breakpoints", build_breakpoints(r)),
    ];
    let body = sections
        .iter()
        .filter(|(_, e)| !e.is_empty())
        .map(|(title, e)| render_section(title, e))
        .collect::<Vec<_>>()
        .join("\n\n");
    let own = at(at(r, "meta"), "designflareVersion");
    let version = if nullish(own) {
        options
            .version
            .clone()
            .map(|v| Json::Leaf(Value::String(v)))
    } else {
        own.cloned()
    };
    format!(
        "{}\n@import \"tailwindcss\";\n\n@theme {{\n{body}\n}}\n",
        build_header(r, version.as_ref())
    )
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Render one section, aligning trailing provenance comments within it.
fn render_section(title: &str, entries: &[Entry]) -> String {
    let declarations: Vec<String> = entries
        .iter()
        .map(|e| format!("  {}: {};", e.name, e.value))
        .collect();
    let column = declarations.iter().map(|l| utf16_len(l)).max().unwrap_or(0) + 2;
    let lines: Vec<String> = entries
        .iter()
        .zip(&declarations)
        .map(|(e, d)| match &e.note {
            None => d.clone(),
            Some(note) => format!(
                "{d}{}/* {note} */",
                " ".repeat(column.saturating_sub(utf16_len(d)).max(1))
            ),
        })
        .collect();
    format!("  /* {title} */\n{}", lines.join("\n"))
}

fn build_header(result: J, version: J) -> String {
    let source = if nullish(at(result, "url")) {
        "an unknown page".to_string()
    } else {
        jstr(at(result, "url"))
    };
    let extracted = at(result, "extractedAt");
    let stamp = if truthy(extracted) {
        format!(" on {}", jstr(extracted))
    } else {
        String::new()
    };
    let mut lines = vec![
        "/*".to_string(),
        format!(" * Tailwind v{TAILWIND_TARGET_MAJOR} theme extracted from {source}{stamp}"),
    ];
    if truthy(version) {
        lines.push(format!(" * designflare v{}", jstr(version)));
    }
    lines.extend(
        [
            " *",
            " * Observed values only. Every token below was measured on the page; no",
            " * shades, states or scale steps were generated. Tailwind defaults still",
            " * apply for anything not listed here, so extend rather than replace.",
            " *",
            " * This is a draft to check, not a source of truth. Each token carries the",
            " * evidence behind it; read down the counts and drop what the page only did",
            " * once before you build on this file.",
            " */",
        ]
        .map(String::from),
    );
    lines.join("\n")
}

/* --------------------------------- colors ---------------------------------- */

struct ColorBuilder {
    entries: Vec<Entry>,
    emitted: Vec<String>,
    used: HashSet<String>,
}

impl ColorBuilder {
    fn add(&mut self, raw_name: &str, raw: J, note: String) {
        if self.entries.len() >= MAX_COLORS {
            return;
        }
        let Some(hex) = to_hex(raw) else { return };
        if self
            .emitted
            .iter()
            .any(|seen| delta_e(&hex, seen) < DEDUPE_DELTA_E)
        {
            return;
        }
        let name = unique_name(format!("--color-{}", slug(raw_name)), &mut self.used);
        self.emitted.push(hex.clone());
        self.entries.push(entry(name, hex, Some(note)));
    }
}

fn build_colors(result: J) -> Vec<Entry> {
    let colors = at(result, "colors");
    let mut b = ColorBuilder {
        entries: vec![],
        emitted: vec![],
        used: HashSet::new(),
    };

    // 1. Semantic roles keep their role name.
    for (role, value) in entries(at(colors, "semantic")) {
        let raw = if matches!(value, Json::Leaf(Value::String(_))) {
            Some(value)
        } else {
            value.get("color")
        };
        if truthy(raw) {
            b.add(role, raw, "semantic".into());
        }
    }

    // 2. Remaining palette colours, preferring an authored custom property name over brand-N.
    let authored = authored_names(at(colors, "cssVariables"));
    let mut counter = 0;
    for p in items(at(colors, "palette")) {
        let confidence = at(Some(p), "confidence");
        if !is_str(confidence, "high") && !is_str(confidence, "medium") {
            continue;
        }
        if truthy(at(Some(p), "variantOf")) {
            continue;
        }
        let normalized = at(Some(p), "normalized");
        let Some(hex) = to_hex(if truthy(normalized) {
            normalized
        } else {
            at(Some(p), "color")
        }) else {
            continue;
        };
        let authored_name = authored.get(&hex);
        let before = b.entries.len();
        let source = if authored_name.is_some() {
            "css variable"
        } else {
            "palette"
        };
        let name = authored_name
            .cloned()
            .unwrap_or_else(|| format!("brand-{}", counter + 1));
        let hex_json = Json::Leaf(Value::String(hex));
        b.add(
            &name,
            Some(&hex_json),
            format!(
                "{source}, {}",
                evidence_of(at(Some(p), "count"), confidence)
            ),
        );
        if b.entries.len() > before && authored_name.is_none() {
            counter += 1;
        }
    }
    b.entries
}

/// hex -> the author's custom property name, for colours declared as :root tokens.
fn authored_names(css_variables: J) -> HashMap<String, String> {
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^--").expect("constant"));
    static COLOR_WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:colors?|c)-").expect("constant"));
    let mut names = HashMap::new();
    for (name, entry) in entries(css_variables) {
        let raw = if matches!(entry, Json::Leaf(Value::String(_))) {
            Some(entry)
        } else {
            or(entry.get("hex"), entry.get("value"))
        };
        let Some(hex) = to_hex(raw) else { continue };
        if names.contains_key(&hex) {
            continue;
        }
        let cleaned = PREFIX.replace(name, "");
        let cleaned = COLOR_WORD.replace(&cleaned, "");
        if !cleaned.is_empty() {
            names.insert(hex, cleaned.into_owned());
        }
    }
    names
}

/* ------------------------------- typography -------------------------------- */

fn weight_name(weight: &str) -> Option<&'static str> {
    Some(match weight {
        "100" => "thin",
        "200" => "extralight",
        "300" => "light",
        "400" => "normal",
        "500" => "medium",
        "600" => "semibold",
        "700" => "bold",
        "800" => "extrabold",
        "900" => "black",
        _ => return None,
    })
}

fn build_typography(result: J) -> Vec<Entry> {
    let styles = items(at(at(result, "typography"), "styles"));
    let mut out = build_font_families(styles);
    out.extend(build_font_sizes(styles));
    out.extend(build_font_weights(styles));
    out.extend(build_tracking(styles));
    out
}

/// Families in first-seen order; the first is almost always the body font.
fn build_font_families(styles: &[Json]) -> Vec<Entry> {
    let (mut out, mut seen, mut used) = (vec![], HashSet::new(), HashSet::new());
    for style in styles {
        let s = Some(style);
        let family = match or(at(s, "family"), at(s, "fontFamily")) {
            None => String::new(),
            v => js_trim(&jstr(v)).to_string(),
        };
        if family.is_empty() || !seen.insert(family.clone()) {
            continue;
        }
        let stack = std::iter::once(family.clone())
            .chain(fallback_list(at(s, "fallbacks")))
            .map(|f| quote_family(&f))
            .collect::<Vec<_>>()
            .join(", ");
        out.push(entry(
            unique_name(format!("--font-{}", slug(&family)), &mut used),
            stack,
            note_of(at(s, "context")),
        ));
    }
    out
}

/// One size token per semantic context, taken from that context's first style.
fn build_font_sizes(styles: &[Json]) -> Vec<Entry> {
    let (mut out, mut seen_contexts, mut seen_sizes) = (vec![], HashSet::new(), HashSet::new());
    for style in styles {
        let s = Some(style);
        let Some(size) = normalize_length(or(at(s, "size"), at(s, "fontSize"))) else {
            continue;
        };
        if seen_sizes.contains(&size) {
            continue;
        }
        let ctx = at(s, "context");
        let context = if nullish(ctx) {
            slug(&size)
        } else {
            slug(&jstr(ctx))
        };
        if !seen_contexts.insert(context.clone()) {
            continue;
        }
        seen_sizes.insert(size.clone());
        let name = format!("--text-{context}");
        out.push(entry(name.clone(), size, note_of(at(s, "context"))));
        // `--text-<name>--line-height` is that size's paired leading in v4.
        if let Some(lh) = normalize_line_height(at(s, "lineHeight")) {
            out.push(entry(format!("{name}--line-height"), lh, None));
        }
    }
    out
}

fn build_font_weights(styles: &[Json]) -> Vec<Entry> {
    let (mut out, mut seen) = (vec![], HashSet::new());
    for style in styles {
        let s = Some(style);
        let Some(weight) = normalize_weight(or(at(s, "weight"), at(s, "fontWeight"))) else {
            continue;
        };
        if !seen.insert(weight.clone()) {
            continue;
        }
        if let Some(name) = weight_name(&weight) {
            out.push(entry(format!("--font-weight-{name}"), weight, None));
        }
    }
    out
}

/// Letter spacing, only where the page deviates from normal, first style per context.
fn build_tracking(styles: &[Json]) -> Vec<Entry> {
    let (mut out, mut seen_contexts, mut seen_values) = (vec![], HashSet::new(), HashSet::new());
    for style in styles {
        let s = Some(style);
        let Some(tracking) = normalize_tracking(or(at(s, "letterSpacing"), at(s, "spacing")))
        else {
            continue;
        };
        if seen_values.contains(&tracking) {
            continue;
        }
        let ctx = at(s, "context");
        let context = if nullish(ctx) {
            slug("custom")
        } else {
            slug(&jstr(ctx))
        };
        if !seen_contexts.insert(context.clone()) {
            continue;
        }
        seen_values.insert(tracking.clone());
        out.push(entry(
            format!("--tracking-{context}"),
            tracking,
            note_of(ctx),
        ));
    }
    out
}

/* ------------------- spacing, radius, shadows, breakpoints ------------------ */

fn build_spacing(result: J) -> Vec<Entry> {
    let spacing = at(result, "spacing");
    let raw = at(spacing, "scaleType");
    let scale_type = if nullish(raw) {
        String::new()
    } else {
        jstr(raw)
    };
    // A recognised base-N rhythm is v4's dynamic spacing multiplier.
    let base = spacing_base(&Value::String(scale_type.clone()));
    if base != 0 {
        return vec![entry(
            "--spacing".into(),
            format!("{base}px"),
            Some(format!("{scale_type} scale")),
        )];
    }
    const NAMES: [&str; 8] = ["xs", "sm", "md", "lg", "xl", "2xl", "3xl", "4xl"];
    most_used(
        items(at(spacing, "commonValues")),
        spacing_read,
        NAMES.len(),
        |_| false,
    )
    .into_iter()
    .zip(NAMES)
    .map(|((value, count), name)| {
        entry(
            format!("--spacing-{name}"),
            value,
            Some(evidence_count(count)),
        )
    })
    .collect()
}

fn spacing_read(e: &Json) -> J<'_> {
    or(e.get("display"), e.get("px"))
}

fn value_read(e: &Json) -> J<'_> {
    e.get("value")
}

fn is_shape(value: &str) -> bool {
    value == "0px" || pf(value) >= 999.0
}

fn build_radius(result: J) -> Vec<Entry> {
    let observed = items(at(at(result, "borderRadius"), "values"));
    const NAMES: [&str; 4] = ["sm", "md", "lg", "xl"];
    // 0 and the pill radius are shapes, not scale steps.
    let shapes: Vec<_> = most_used(observed, value_read, usize::MAX, |_| false)
        .into_iter()
        .filter(|(v, _)| is_shape(v))
        .collect();
    let square = shapes.iter().find(|(v, _)| v == "0px");
    let pill = shapes.iter().find(|(v, _)| v != "0px");

    let mut out = vec![];
    if let Some((_, count)) = square {
        out.push(entry(
            "--radius-none".into(),
            "0px".into(),
            Some(evidence_count(*count)),
        ));
    }
    for ((value, count), name) in most_used(observed, value_read, NAMES.len(), is_shape)
        .into_iter()
        .zip(NAMES)
    {
        out.push(entry(
            format!("--radius-{name}"),
            value,
            Some(evidence_count(count)),
        ));
    }
    if let Some((value, count)) = pill {
        out.push(entry(
            "--radius-full".into(),
            value.clone(),
            Some(evidence_count(*count)),
        ));
    }
    out
}

fn build_shadows(result: J) -> Vec<Entry> {
    let mut values: Vec<String> = vec![];
    for e in items(at(result, "shadows")) {
        if let Some(shadow) = normalize_shadow(at(Some(e), "shadow"))
            && !values.contains(&shadow)
        {
            values.push(shadow);
        }
    }
    values.sort_by(|a, b| cmp_f(shadow_depth(a), shadow_depth(b)));
    values
        .into_iter()
        .zip(["sm", "md", "lg", "xl"])
        .map(|(value, name)| entry(format!("--shadow-{name}"), value, None))
        .collect()
}

fn build_breakpoints(result: J) -> Vec<Entry> {
    let mut values: Vec<f64> = vec![];
    for e in items(at(result, "breakpoints")) {
        // px is a number after normalization and a "576px" string before it.
        let src = match e {
            Json::Obj(_) | Json::Arr(_) | Json::Leaf(Value::Null) => e.get("px"),
            leaf => Some(leaf),
        };
        let px = pf(&jstr(src));
        if px.is_finite() && px > 0.0 && !values.contains(&px) {
            values.push(px);
        }
    }
    values.sort_by(|a, b| cmp_f(*a, *b));
    values
        .into_iter()
        .zip(["sm", "md", "lg", "xl", "2xl"])
        .map(|(px, name)| {
            entry(
                format!("--breakpoint-{name}"),
                format!("{}px", js_num(px)),
                None,
            )
        })
        .collect()
}

/* --------------------------------- helpers --------------------------------- */

/// The evidence behind a value, rendered as its trailing comment.
fn evidence_of(count: J, confidence: J) -> String {
    let mut parts = vec![];
    if num(count) > 0.0 {
        parts.push(format!("{}x", jstr(count)));
    }
    if truthy(confidence) {
        parts.push(format!("{} confidence", jstr(confidence)));
    }
    if parts.is_empty() {
        "observed".into()
    } else {
        parts.join(", ")
    }
}

fn evidence_count(count: f64) -> String {
    if count > 0.0 {
        format!("{}x", js_num(count))
    } else {
        "observed".into()
    }
}

/// Pick the most-used values, then order them by size. Counts default to 1.
fn most_used(
    observed: &[Json],
    read: for<'a> fn(&'a Json) -> J<'a>,
    limit: usize,
    exclude: impl Fn(&str) -> bool,
) -> Vec<(String, f64)> {
    let mut counts: Vec<(String, f64)> = vec![];
    for e in observed {
        let Some(value) = normalize_length(read(e)) else {
            continue;
        };
        if pf(&value) <= 0.0 || exclude(&value) {
            continue;
        }
        let n = num(e.get("count"));
        let n = if n.is_nan() || n == 0.0 { 1.0 } else { n };
        match counts.iter_mut().find(|(v, _)| *v == value) {
            Some(c) => c.1 += n,
            None => counts.push((value, n)),
        }
    }
    let leader = counts.iter().fold(0.0, |m, (_, c)| f64::max(m, *c));
    let mut kept: Vec<_> = counts
        .into_iter()
        .filter(|(_, c)| *c >= leader * MIN_USAGE_SHARE)
        .collect();
    kept.sort_by(|a, b| cmp_f(b.1, a.1));
    kept.truncate(limit);
    kept.sort_by(|a, b| cmp_f(pf(&a.0), pf(&b.0)));
    kept
}

/// Fallback families as a list, from either the joined string or an array.
fn fallback_list(fallbacks: J) -> Vec<String> {
    if !truthy(fallbacks) {
        return vec![];
    }
    let list: Vec<String> = match fallbacks {
        Some(Json::Arr(a)) => a.iter().map(|f| jstr(Some(f))).collect(),
        other => jstr(other).split(',').map(String::from).collect(),
    };
    list.iter()
        .map(|f| js_trim(f).to_string())
        .filter(|f| !f.is_empty())
        .collect()
}

/// A box-shadow reduced to the layers that actually paint, or `None` when none do.
fn normalize_shadow(raw: J) -> Option<String> {
    let shadow = if nullish(raw) {
        String::new()
    } else {
        js_trim(&jstr(raw)).to_string()
    };
    if shadow.is_empty() || shadow == "none" {
        return None;
    }
    let painted: Vec<_> = split_shadow_layers(&shadow)
        .into_iter()
        .filter(|l| !is_transparent_layer(l))
        .collect();
    (!painted.is_empty()).then(|| painted.join(", "))
}

/// True when a shadow layer's colour has zero alpha, in any colour notation.
fn is_transparent_layer(layer: &str) -> bool {
    static WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?-u:\b)transparent(?-u:\b)").expect("constant"));
    static FUNC: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)[a-z]+\([^)]*\)").expect("constant"));
    static ZERO_ALPHA: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(r"[,/][{JS_WS}]*0(?:\.0+)?[{JS_WS}]*\)$")).expect("constant")
    });
    if WORD.is_match(layer) {
        return true;
    }
    FUNC.find(layer)
        .is_some_and(|m| ZERO_ALPHA.is_match(m.as_str()))
}

/// Any CSS colour to lowercase hex, or `None` when it carries no visible colour.
fn to_hex(raw: J) -> Option<String> {
    static TRANSPARENT_RGB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"(?i)^rgba?\([^)]*,[{JS_WS}]*0(?:\.0+)?[{JS_WS}]*\)$"
        ))
        .expect("constant")
    });
    if nullish(raw) {
        return None;
    }
    let s = jstr(raw);
    let value = js_trim(&s);
    if value.is_empty()
        || matches!(value, "transparent" | "none" | "currentColor")
        || TRANSPARENT_RGB.is_match(value)
    {
        return None;
    }
    convert_color(value).map(|c| c.hex.to_lowercase())
}

/// CSS identifier fragment: lowercase, alphanumerics and dashes, never leading-digit.
fn slug(value: &str) -> String {
    static NON_ALNUM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^a-z0-9]+").expect("constant"));
    let lower = js_trim(value).to_lowercase();
    let dashed = NON_ALNUM.replace_all(&lower, "-");
    let cleaned = dashed.trim_matches('-');
    if cleaned.is_empty() {
        "token".into()
    } else if cleaned.starts_with(|c: char| c.is_ascii_digit()) {
        format!("n{cleaned}")
    } else {
        cleaned.into()
    }
}

/// Suffix a name until it is unused, so no declaration is silently shadowed.
fn unique_name(name: String, used: &mut HashSet<String>) -> String {
    let mut candidate = name.clone();
    let mut i = 2;
    while used.contains(&candidate) {
        candidate = format!("{name}-{i}");
        i += 1;
    }
    used.insert(candidate.clone());
    candidate
}

/// Quote a family name unless it is a bare CSS identifier or generic keyword.
fn quote_family(family: &str) -> String {
    static BARE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z-]+$").expect("constant"));
    let quote = |c: char| c == '"' || c == '\'';
    let v = js_trim(family);
    let v = v.strip_prefix(quote).unwrap_or(v);
    let v = v.strip_suffix(quote).unwrap_or(v);
    if BARE.is_match(v) {
        v.into()
    } else {
        format!("\"{v}\"")
    }
}

fn text_of(value: J) -> Option<String> {
    (!nullish(value)).then(|| js_trim(&jstr(value)).to_string())
}

/// A length usable as a token value. Percentages are rejected.
fn normalize_length(value: J) -> Option<String> {
    static BARE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^-?[0-9]*\.?[0-9]+$").expect("constant"));
    static UNIT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(-?[0-9]*\.?[0-9]+)(px|rem|em)(?-u:\b)").expect("constant"));
    let raw = text_of(value).filter(|r| !r.is_empty())?;
    if BARE.is_match(&raw) {
        return Some(format!("{}px", trim_number(pf(&raw))));
    }
    let m = UNIT.captures(&raw)?;
    Some(format!("{}{}", trim_number(pf(&m[1])), &m[2]))
}

fn normalize_line_height(value: J) -> Option<String> {
    static BARE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[0-9]*\.?[0-9]+$").expect("constant"));
    let raw = text_of(value).filter(|r| !r.is_empty() && r != "normal")?;
    if BARE.is_match(&raw) {
        return Some(trim_number(pf(&raw)));
    }
    normalize_length(Some(&Json::Leaf(Value::String(raw))))
}

fn normalize_weight(value: J) -> Option<String> {
    static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]{3}$").expect("constant"));
    let raw = text_of(value)?.to_lowercase();
    match raw.as_str() {
        "normal" => Some("400".into()),
        "bold" => Some("700".into()),
        _ => DIGITS.is_match(&raw).then_some(raw),
    }
}

fn normalize_tracking(value: J) -> Option<String> {
    normalize_length(value).filter(|l| pf(l) != 0.0)
}

/// `String(parseFloat(n.toFixed(4)))`.
fn trim_number(n: f64) -> String {
    js_num(to_fixed4(n))
}

/// `parseFloat(n.toFixed(4))`: exact ties round away from zero, as `toFixed` does.
fn to_fixed4(n: f64) -> f64 {
    if !n.is_finite() {
        return n;
    }
    let exact = format!("{:.40}", n.abs());
    let (int, frac) = exact.split_once('.').unwrap_or((&exact, ""));
    let tie = frac.len() >= 5 && frac.as_bytes()[4] == b'5' && frac[5..].bytes().all(|b| b == b'0');
    let text = if tie {
        let scaled: u128 = format!("{int}{}", &frac[..4]).parse().unwrap_or(0) + 1;
        format!("{}.{:04}", scaled / 10_000, scaled % 10_000)
    } else {
        format!("{:.4}", n.abs())
    };
    let v: f64 = text.parse().unwrap_or(0.0);
    if n < 0.0 && v != 0.0 { -v } else { v }
}
