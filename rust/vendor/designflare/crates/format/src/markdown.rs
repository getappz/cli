//! DESIGN.md generator (port of `lib/formatters/markdown.ts`).
//!
//! Converts an extraction into Google's DESIGN.md draft format: YAML design tokens in front
//! matter plus ordered Markdown rationale sections. Nothing is invented: a section or token
//! group exists only when the page supplied evidence for it.
//!
//! The reference takes loosely typed input, so the logic runs over [`Json`], an
//! insertion-ordered JSON tree (see `tailwind`). Free text taken from the page is collapsed to
//! one line before it reaches the Markdown body, so a hostile value cannot open a heading or
//! close the attribution comment; ordinary input is untouched.
use super::tailwind::{J, Json, at, entries, items, jstr, nullish, or, truthy};
use designflare_color::colors::{convert_color, delta_e};
use designflare_model::model::BrandingResult;
use designflare_model::normalize::parse_float;
use designflare_tokens::drift::{JS_WS, js_num, js_trim};
use regex::Regex;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// The `@google/design.md` release this emitter is known to satisfy.
///
/// DESIGN.md is a format owned upstream, so conformance is verified rather than defined: the
/// pinned development-only lint test runs the real linter over emitter output. Bump this only
/// after that test passes against the new release.
pub const DESIGN_MD_TARGET_SPEC: &str = "0.4";

/// Renderer options (the reference's `{ version }`).
#[derive(Debug, Clone, Default)]
pub struct DesignMdOptions {
    pub version: Option<String>,
}

/// Perceptual distance under which two colours are treated as the same token.
const DEDUPE_DELTA_E: f64 = 15.0;

/* ---------------------------------- yaml ----------------------------------- */

/// A front-matter value: a quoted string, a bare number, or a nested map.
#[derive(Debug, Clone)]
enum Y {
    Str(String),
    Num(String),
    Obj(Vec<(String, Y)>),
}

type Fields = Vec<(String, Y)>;

/// `compactObject`: drops absent and empty-string members.
fn compact(fields: Vec<(&str, Option<Y>)>) -> Fields {
    fields
        .into_iter()
        .filter_map(|(k, v)| match v? {
            Y::Str(s) if s.is_empty() => None,
            y => Some((k.to_string(), y)),
        })
        .collect()
}

fn strs(pairs: &[(String, String)]) -> Fields {
    pairs
        .iter()
        .map(|(k, v)| (k.clone(), Y::Str(v.clone())))
        .collect()
}

fn to_yaml(fields: &Fields, indent: usize) -> String {
    let pad = "  ".repeat(indent);
    let mut yaml = String::new();
    for (key, child) in fields {
        match child {
            Y::Obj(inner) if inner.is_empty() => {}
            Y::Obj(inner) => yaml.push_str(&format!(
                "{pad}{}:\n{}",
                yaml_key(key),
                to_yaml(inner, indent + 1)
            )),
            Y::Num(n) => yaml.push_str(&format!("{pad}{}: {n}\n", yaml_key(key))),
            Y::Str(s) => yaml.push_str(&format!("{pad}{}: {}\n", yaml_key(key), json_string(s))),
        }
    }
    yaml
}

fn yaml_key(key: &str) -> String {
    static BARE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_-]*$").expect("constant"));
    if BARE.is_match(key) {
        key.into()
    } else {
        json_string(key)
    }
}

/// `JSON.stringify(string)`.
fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/* --------------------------------- entry ----------------------------------- */

/// Serialize an extraction as a DESIGN.md. Goes through text so field order (which decides
/// which colour wins a tie) is the extraction's own.
pub fn generate_design_md(result: &BrandingResult, options: &DesignMdOptions) -> String {
    let json = serde_json::to_string(result)
        .ok()
        .and_then(|text| Json::parse(&text).ok())
        .unwrap_or(Json::Leaf(Value::Null));
    generate_design_md_json(&json, options)
}

/// As [`generate_design_md`], over any loose JSON (keys in sorted order).
pub fn generate_design_md_value(result: &Value, options: &DesignMdOptions) -> String {
    generate_design_md_json(&Json::from_value(result), options)
}

/// As [`generate_design_md`], over JSON text, keeping the document's key order.
pub fn generate_design_md_str(
    text: &str,
    options: &DesignMdOptions,
) -> Result<String, serde_json::Error> {
    Ok(generate_design_md_json(&Json::parse(text)?, options))
}

pub fn generate_design_md_json(result: &Json, options: &DesignMdOptions) -> String {
    let r = Some(result);
    let domain = get_domain(r);
    let name = {
        let site = at(r, "siteName");
        let trimmed = if nullish(site) {
            String::new()
        } else {
            js_trim(&jstr(site)).to_string()
        };
        if trimmed.is_empty() {
            domain.clone()
        } else {
            trimmed
        }
    };
    let color_roles = build_color_roles(r);
    let typography = build_typography_tokens(r);
    let spacing = build_spacing_tokens(r);
    let rounded = build_rounded_tokens(r);
    let components = build_component_tokens(r, &color_roles, &rounded);

    let url = at(r, "url");
    let described = if nullish(url) {
        domain.clone()
    } else {
        jstr(url)
    };
    let group = |f: Fields| (!f.is_empty()).then_some(Y::Obj(f));
    let front_matter = compact(vec![
        ("name", Some(Y::Str(name))),
        (
            "description",
            Some(Y::Str(format!("Design tokens extracted from {described}"))),
        ),
        ("colors", group(strs(&color_roles))),
        (
            "typography",
            group(
                typography
                    .iter()
                    .map(|(k, f)| (k.clone(), Y::Obj(f.clone())))
                    .collect(),
            ),
        ),
        ("spacing", group(strs(&spacing))),
        ("rounded", group(strs(&rounded))),
        (
            "components",
            group(
                components
                    .iter()
                    .map(|(k, f)| (k.clone(), Y::Obj(f.clone())))
                    .collect(),
            ),
        ),
    ]);

    let colors = at(r, "colors");
    let semantic_evidence = at(colors, "semanticEvidence");
    let sections: Vec<String> = [
        Some("# Design System".to_string()),
        Some(build_overview_section(&domain)),
        (!color_roles.is_empty() || truthy(at(semantic_evidence, "primary")))
            .then(|| build_colors_section(&color_roles, semantic_evidence)),
        (!typography.is_empty()).then(|| build_typography_section(r, &typography)),
        has_layout_evidence(r, &spacing).then(|| build_layout_section(r, &spacing)),
        has_elevation_evidence(r).then(|| build_elevation_section(r)),
        (!rounded.is_empty()).then(|| build_shapes_section(&rounded)),
        has_component_evidence(r)
            .then(|| build_components_section(r))
            .flatten(),
    ]
    .into_iter()
    .flatten()
    .collect();

    let own = at(at(r, "meta"), "designflareVersion");
    let version = if nullish(own) {
        options.version.clone().unwrap_or_default()
    } else if truthy(own) {
        jstr(own)
    } else {
        String::new()
    };
    let attribution = if version.is_empty() {
        "<!-- designflare -->".to_string()
    } else {
        format!("<!-- designflare v{} -->", comment_safe(&version))
    };

    format!(
        "---\n{}---\n\n{}\n\n{attribution}\n",
        to_yaml(&front_matter, 0),
        sections.join("\n\n")
    )
}

/// One line: any run of line breaks becomes a single space.
fn inline(s: &str) -> String {
    static BREAKS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\r\n\u{2028}\u{2029}]+").expect("constant"));
    BREAKS.replace_all(s, " ").into_owned()
}

/// Text that cannot terminate an HTML comment.
fn comment_safe(s: &str) -> String {
    let mut safe = inline(s);
    // Repeat: `--->` becomes `- -->` after one pass, which still ends the comment.
    while safe.contains("--") {
        safe = safe.replace("--", "- -");
    }
    safe
}

/// `${v}` of a loosely typed field, kept on one line.
fn text(v: J) -> String {
    inline(&jstr(v))
}

/// `array.join(sep)` over loose values: absent members render empty.
fn join(values: &[&Json], sep: &str) -> String {
    values
        .iter()
        .map(|v| {
            if nullish(Some(v)) {
                String::new()
            } else {
                text(Some(v))
            }
        })
        .collect::<Vec<_>>()
        .join(sep)
}

fn get_domain(result: J) -> String {
    let url = at(result, "url");
    match url::Url::parse(&jstr(url)) {
        Ok(parsed) if !nullish(url) => parsed.host_str().unwrap_or("").replacen("www.", "", 1),
        _ if nullish(url) => "unknown".into(),
        _ => jstr(url),
    }
}

fn build_overview_section(domain: &str) -> String {
    format!(
        "## Overview\nDesign tokens extracted from {}. The YAML front matter contains machine-readable values observed by Designflare when available; the sections below summarize the extracted evidence without redesigning or correcting the source site.",
        inline(domain)
    )
}

/* --------------------------------- colours ---------------------------------- */

struct Candidate {
    hex: String,
    lum: f64,
    sat: f64,
    rank: f64,
}

fn build_color_roles(result: J) -> Vec<(String, String)> {
    let colors = at(result, "colors");
    let semantic = at(colors, "semantic");
    let palette = items(at(colors, "palette"));

    let mut seen: HashSet<String> = HashSet::new();
    let mut all: Vec<Candidate> = vec![];
    let mut add = |raw: J| {
        if nullish(raw) || is_transparent_color(raw) {
            return;
        }
        let Some(parsed) = convert_color(&jstr(raw)) else {
            return;
        };
        let hex = parsed.hex.to_uppercase();
        if !seen.insert(hex.clone()) {
            return;
        }
        let channel =
            |i: usize| f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0)) / 255.0;
        let (r, g, b) = (channel(1), channel(3), channel(5));
        all.push(Candidate {
            lum: 0.2126 * r + 0.7152 * g + 0.0722 * b,
            sat: r.max(g).max(b) - r.min(g).min(b),
            rank: 0.0,
            hex,
        });
    };

    let confident: Vec<&Json> = palette
        .iter()
        .filter(|c| matches!(jstr(at(Some(c), "confidence")).as_str(), "high" | "medium"))
        .collect();
    let chosen: Vec<&Json> = if confident.is_empty() {
        palette.iter().collect()
    } else {
        confident
    };
    for c in chosen {
        add(or_truthy(at(Some(c), "normalized"), at(Some(c), "color")));
    }
    for btn in items(at(at(result, "components"), "buttons")) {
        let state = default_state(btn);
        let bg = at(state, "backgroundColor");
        if truthy(bg) && jstr(bg) != "transparent" && !is_transparent_color(bg) {
            add(bg);
        }
    }
    for link in items(at(at(result, "components"), "links")) {
        add(at(Some(link), "color"));
    }

    let mut roles: HashMap<String, String> = HashMap::new();
    let has_semantic = entries(semantic).iter().any(|(_, v)| truthy(Some(v)));
    if semantic.is_some() && has_semantic {
        for (role, val) in entries(semantic) {
            let raw = match val {
                Json::Leaf(Value::String(_)) => Some(val),
                other => at(Some(other), "color"),
            };
            if let Some(hex) = to_hex(raw) {
                roles.insert(sanitize_token_name(role), hex);
            }
        }
    }

    if !all.is_empty() {
        let confidence = |c: &str| match c {
            "high" => 3.0,
            "medium" => 2.0,
            "low" => 1.0,
            _ => 0.0,
        };
        let mut palette_conf: HashMap<String, f64> = HashMap::new();
        for c in palette {
            if let Some(hex) = to_hex(or_truthy(at(Some(c), "normalized"), at(Some(c), "color"))) {
                palette_conf.insert(hex, confidence(&jstr(at(Some(c), "confidence"))));
            }
        }
        for c in &mut all {
            c.rank = c.sat * 100.0 + palette_conf.get(&c.hex).copied().unwrap_or(0.0);
        }
        all.sort_by(|a, b| b.rank.partial_cmp(&a.rank).unwrap_or(Ordering::Equal));

        let mut deduped: Vec<&Candidate> = vec![];
        for c in &all {
            if !deduped
                .iter()
                .any(|d| delta_e(&c.hex, &d.hex) < DEDUPE_DELTA_E)
            {
                deduped.push(c);
            }
        }

        let mut used: HashSet<String> = roles.values().map(|h| h.to_lowercase()).collect();
        let by_rank = deduped.clone();
        let mut by_lum = deduped;
        by_lum.sort_by(|a, b| a.lum.partial_cmp(&b.lum).unwrap_or(Ordering::Equal));

        let mut pick = |candidates: Vec<&Candidate>| {
            let found = candidates
                .into_iter()
                .find(|c| !used.contains(&c.hex.to_lowercase()))?;
            used.insert(found.hex.to_lowercase());
            Some(found.hex.clone())
        };
        if !roles.contains_key("primary")
            && let Some(h) = pick(by_rank.clone())
        {
            roles.insert("primary".into(), h);
        }
        if !roles.contains_key("secondary")
            && let Some(h) = pick(by_rank.clone())
        {
            roles.insert("secondary".into(), h);
        }
        if !roles.contains_key("surface")
            && let Some(h) = pick(by_lum.iter().rev().copied().collect())
        {
            roles.insert("surface".into(), h);
        }
        if !roles.contains_key("on-surface")
            && let Some(h) = pick(by_lum.clone())
        {
            roles.insert("on-surface".into(), h);
        }
    }

    let role = |a: &str, b: Option<&str>| {
        roles
            .get(a)
            .or_else(|| b.and_then(|b| roles.get(b)))
            .cloned()
    };
    [
        ("primary", role("primary", None)),
        ("secondary", role("secondary", None)),
        ("tertiary", role("tertiary", Some("accent"))),
        ("surface", role("surface", Some("background"))),
        ("on-surface", role("on-surface", Some("text"))),
        ("error", role("error", None)),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| (k.to_string(), v)))
    .collect()
}

/// `a || b`.
fn or_truthy<'a>(a: J<'a>, b: J<'a>) -> J<'a> {
    if truthy(a) { a } else { b }
}

/// `btn.states?.default ?? btn`.
fn default_state(btn: &Json) -> J<'_> {
    or(at(at(Some(btn), "states"), "default"), Some(btn))
}

fn is_transparent_color(value: J) -> bool {
    static HEX_ALPHA: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^#(?:[0-9a-f]{4}|[0-9a-f]{8})$").expect("constant"));
    static FUNCTIONAL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^rgba?\(([^\n\r\u{2028}\u{2029}]*)\)$").expect("constant"));
    if !truthy(value) {
        return true;
    }
    let raw = js_trim(&jstr(value)).to_lowercase();
    if raw == "transparent" {
        return true;
    }
    if HEX_ALPHA.is_match(&raw) {
        let alpha = if raw.len() == 5 {
            raw[4..5].repeat(2)
        } else {
            raw[7..9].to_string()
        };
        return alpha == "00";
    }
    let Some(m) = FUNCTIONAL.captures(&raw) else {
        return false;
    };
    let body = js_trim(&m[1]);
    let slash: Vec<&str> = body.split('/').collect();
    if slash.len() == 2 {
        return is_zero_alpha(slash[1]);
    }
    let comma: Vec<&str> = body.split(',').collect();
    comma.len() == 4 && is_zero_alpha(comma[3])
}

fn is_zero_alpha(value: &str) -> bool {
    parse_float(js_trim(value)) == Some(0.0)
}

/// Any CSS colour to uppercase hex, or `None` when it carries no visible colour.
fn to_hex(raw: J) -> Option<String> {
    if nullish(raw) || is_transparent_color(raw) {
        return None;
    }
    convert_color(&jstr(raw)).map(|c| c.hex.to_uppercase())
}

fn sanitize_token_name(name: &str) -> String {
    static CAMEL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"([a-z0-9])([A-Z])").expect("constant"));
    static OTHER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9_-]+").expect("constant"));
    let trimmed = js_trim(name);
    let camel = CAMEL.replace_all(trimmed, "$1-$2");
    let dashed = OTHER.replace_all(&camel, "-");
    let cleaned = dashed.trim_matches('-').to_lowercase();
    if cleaned.is_empty() {
        "token".into()
    } else {
        cleaned
    }
}

/* ------------------------------- token groups ------------------------------- */

fn build_typography_tokens(result: J) -> Vec<(String, Fields)> {
    let mut tokens: Vec<(String, Fields)> = vec![];
    let mut used: HashSet<String> = HashSet::new();
    for (index, style) in items(at(at(result, "typography"), "styles"))
        .iter()
        .enumerate()
    {
        let s = Some(style);
        let token = compact(vec![
            (
                "fontFamily",
                normalize_font_family(or(at(s, "fontFamily"), at(s, "family"))),
            ),
            (
                "fontSize",
                normalize_dimension(or(at(s, "fontSize"), at(s, "size"))).map(Y::Str),
            ),
            (
                "fontWeight",
                normalize_font_weight(or(at(s, "fontWeight"), at(s, "weight"))),
            ),
            ("lineHeight", normalize_line_height(at(s, "lineHeight"))),
            (
                "letterSpacing",
                normalize_dimension(or(at(s, "letterSpacing"), at(s, "spacing"))).map(Y::Str),
            ),
            (
                "fontFeature",
                normalize_font_feature(or(at(s, "fontFeatures"), at(s, "fontFeature"))),
            ),
        ]);
        let has = |key: &str| token.iter().any(|(k, _)| k == key);
        if token.is_empty() || (!has("fontFamily") && !has("fontSize")) {
            continue;
        }
        let name = unique_token_name(&typography_token_name(s, index), &mut used);
        tokens.push((name, token));
    }
    tokens
}

fn build_spacing_tokens(result: J) -> Vec<(String, String)> {
    let spacing = at(result, "spacing");
    let base = normalize_dimension(at(spacing, "scaleType"));
    let mut values: Vec<String> = vec![];
    let mut add = |v: String| {
        if !values.contains(&v) {
            values.push(v);
        }
    };
    if let Some(b) = &base {
        add(b.clone());
    }
    for entry in items(at(spacing, "commonValues")) {
        if let Some(v) = normalize_dimension(or(at(Some(entry), "px"), Some(entry))) {
            add(v);
        }
    }
    values.sort_by(|a, b| pf(a).partial_cmp(&pf(b)).unwrap_or(Ordering::Equal));
    values.truncate(8);

    const NAMES: [&str; 8] = ["xs", "sm", "md", "lg", "xl", "xxl", "xxxl", "xxxxl"];
    let mut tokens: Vec<(String, String)> = vec![];
    if let Some(b) = base {
        tokens.push(("base".into(), b));
    }
    for (i, v) in values.into_iter().enumerate() {
        let name = NAMES
            .get(i)
            .map_or_else(|| format!("space-{}", i + 1), |n| n.to_string());
        set(&mut tokens, name, v);
    }
    tokens
}

fn build_rounded_tokens(result: J) -> Vec<(String, String)> {
    let mut values: Vec<String> = vec![];
    for entry in items(at(at(result, "borderRadius"), "values")) {
        if let Some(v) = normalize_radius(at(Some(entry), "value")).filter(|v| !v.is_empty())
            && !values.contains(&v)
        {
            values.push(v);
        }
    }
    values.sort_by(|a, b| pf(a).partial_cmp(&pf(b)).unwrap_or(Ordering::Equal));

    let mut tokens: Vec<(String, String)> = vec![];
    if values.iter().any(|v| v == "0px") {
        tokens.push(("none".into(), "0px".into()));
    }
    const NAMES: [&str; 4] = ["sm", "md", "lg", "xl"];
    for (i, v) in values
        .iter()
        .filter(|v| *v != "0px" && *v != "9999px")
        .take(4)
        .enumerate()
    {
        tokens.push((NAMES[i].into(), v.clone()));
    }
    if values.iter().any(|v| v == "9999px") {
        tokens.push(("full".into(), "9999px".into()));
    }
    tokens
}

/// `tokens[name] = value`, keeping the first position of a repeated name.
fn set(tokens: &mut Vec<(String, String)>, name: String, value: String) {
    match tokens.iter_mut().find(|(k, _)| *k == name) {
        Some(slot) => slot.1 = value,
        None => tokens.push((name, value)),
    }
}

fn build_component_tokens(
    result: J,
    color_roles: &[(String, String)],
    rounded: &[(String, String)],
) -> Vec<(String, Fields)> {
    let components = at(result, "components");
    let mut out: Vec<(String, Fields)> = vec![];

    let button = items(at(components, "buttons"))
        .iter()
        .filter_map(default_state)
        .find(|b| {
            truthy(at(Some(b), "backgroundColor"))
                && !is_transparent_color(at(Some(b), "backgroundColor"))
        });
    if let Some(b) = button {
        let b = Some(b);
        let color = or(at(b, "color"), at(b, "textColor"));
        let token = compact(vec![
            (
                "backgroundColor",
                color_value(at(b, "backgroundColor"), color_roles),
            ),
            ("textColor", color_value(color, color_roles)),
            ("rounded", radius_value(at(b, "borderRadius"), rounded)),
            ("padding", normalize_padding(at(b, "padding")).map(Y::Str)),
            ("height", normalize_dimension(at(b, "height")).map(Y::Str)),
        ]);
        if !token.is_empty() {
            out.push(("button-observed".into(), token));
        }
    }

    if let Some(input) = first_input(at(components, "inputs")) {
        let state = default_state(input);
        let color = or(at(state, "color"), at(state, "textColor"));
        let token = compact(vec![
            (
                "backgroundColor",
                color_value(at(state, "backgroundColor"), color_roles),
            ),
            ("textColor", color_value(color, color_roles)),
            ("rounded", radius_value(at(state, "borderRadius"), rounded)),
            (
                "padding",
                normalize_padding(at(state, "padding")).map(Y::Str),
            ),
        ]);
        if !token.is_empty() {
            out.push(("input-observed".into(), token));
        }
    }
    out
}

/// `{colors.role}` when a role holds the colour, else its hex.
fn color_value(raw: J, roles: &[(String, String)]) -> Option<Y> {
    let hex = to_hex(raw)?;
    let reference = roles
        .iter()
        .find(|(_, v)| v.to_lowercase() == hex.to_lowercase())
        .map(|(k, _)| format!("{{colors.{k}}}"));
    Some(Y::Str(reference.unwrap_or(hex)))
}

/// `{rounded.name}` when a token holds the radius, else the normalized radius.
fn radius_value(raw: J, rounded: &[(String, String)]) -> Option<Y> {
    let radius = normalize_radius(raw)?;
    let reference = rounded
        .iter()
        .find(|(_, v)| *v == radius)
        .map(|(k, _)| format!("{{rounded.{k}}}"));
    Some(Y::Str(reference.unwrap_or(radius)))
}

fn typography_token_name(style: J, index: usize) -> String {
    let contexts: Vec<String> = match at(style, "contexts") {
        Some(Json::Arr(a)) => a.iter().map(|c| jstr(Some(c)).to_lowercase()).collect(),
        _ => {
            let single = at(style, "context");
            if truthy(single) {
                vec![jstr(single).to_lowercase()]
            } else {
                vec![]
            }
        }
    };
    let any = |f: &dyn Fn(&str) -> bool| contexts.iter().any(|c| f(c));
    let name = if any(&|c| matches!(c, "display" | "h1" | "heading-1")) {
        "headline-display"
    } else if any(&|c| matches!(c, "h2" | "heading-2")) {
        "headline-lg"
    } else if any(&|c| matches!(c, "h3" | "heading-3")) {
        "headline-md"
    } else if any(&|c| {
        matches!(
            c,
            "h4" | "h5" | "h6" | "heading-4" | "heading-5" | "heading-6"
        )
    }) {
        "headline-sm"
    } else if any(&|c| matches!(c, "button" | "ui")) {
        "label-lg"
    } else if any(&|c| matches!(c, "a" | "link")) {
        "label-md"
    } else if any(&|c| c == "caption") {
        "body-sm"
    } else if any(&|c| matches!(c, "p" | "div" | "body" | "text")) {
        "body-md"
    } else {
        return format!("text-{}", index + 1);
    };
    name.into()
}

fn unique_token_name(base: &str, used: &mut HashSet<String>) -> String {
    let mut name = sanitize_token_name(base);
    let mut suffix = 2;
    while used.contains(&name) {
        name = format!("{}-{suffix}", sanitize_token_name(base));
        suffix += 1;
    }
    used.insert(name.clone());
    name
}

/* ------------------------------- normalizers -------------------------------- */

fn pf(s: &str) -> f64 {
    parse_float(s).unwrap_or(f64::NAN)
}

/// `String(parseFloat(n))`.
fn trim_number(n: &str) -> String {
    js_num(pf(n))
}

fn normalize_font_family(value: J) -> Option<Y> {
    static WS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!("[{JS_WS}]+")).expect("constant"));
    truthy(value).then(|| Y::Str(WS.replace_all(js_trim(&jstr(value)), " ").into_owned()))
}

fn normalize_font_feature(value: J) -> Option<Y> {
    if !truthy(value) {
        return None;
    }
    let raw = js_trim(&jstr(value)).to_string();
    (!raw.is_empty() && raw != "normal").then_some(Y::Str(raw))
}

/// `parseInt(String(value), 10)`, `None` for NaN.
fn normalize_font_weight(value: J) -> Option<Y> {
    if nullish(value) {
        return None;
    }
    let s = jstr(value);
    let s = js_trim(&s);
    let (sign, digits) = match s.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", s.strip_prefix('+').unwrap_or(s)),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    (end > 0).then(|| {
        Y::Num(js_num(
            format!("{sign}{}", &digits[..end])
                .parse::<f64>()
                .unwrap_or(f64::NAN),
        ))
    })
}

fn normalize_line_height(value: J) -> Option<Y> {
    if nullish(value) {
        return None;
    }
    let raw = js_trim(&jstr(value)).to_string();
    if let Some(d) = normalize_dimension_str(&raw) {
        return Some(Y::Str(d));
    }
    let parsed = parse_float(&raw)?;
    Some(Y::Num(js_num(parsed)))
}

fn normalize_dimension(value: J) -> Option<String> {
    match value {
        None | Some(Json::Leaf(Value::Null)) => None,
        Some(Json::Leaf(Value::Number(n))) => Some(format!("{}px", js_num(n.as_f64()?))),
        Some(other) => normalize_dimension_str(&jstr(Some(other))),
    }
}

fn normalize_dimension_str(value: &str) -> Option<String> {
    static DIM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(-?[0-9]*\.?[0-9]+)(px|em|rem)$").expect("constant"));
    let clean = js_trim(value.split('(').next().unwrap_or(""));
    let m = DIM.captures(clean)?;
    Some(format!("{}{}", trim_number(&m[1]), m[2].to_lowercase()))
}

fn normalize_radius(value: J) -> Option<String> {
    if nullish(value) {
        return None;
    }
    let raw = js_trim(&jstr(value)).to_string();
    if raw == "50%" || raw == "100%" {
        return Some("9999px".into());
    }
    normalize_dimension_str(&raw)
}

fn normalize_padding(value: J) -> Option<String> {
    static WS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!("[{JS_WS}]+")).expect("constant"));
    if nullish(value) {
        return None;
    }
    let raw = jstr(value);
    let parts: Option<Vec<String>> = WS
        .split(js_trim(&raw))
        .map(normalize_dimension_str)
        .collect();
    parts.map(|p| p.join(" "))
}

/* --------------------------------- sections --------------------------------- */

fn build_colors_section(roles: &[(String, String)], evidence: J) -> String {
    let mut lines = vec!["## Colors".to_string()];
    for (role, hex) in roles {
        let ev = at(evidence, role);
        let why = if jstr(at(ev, "decision")) == "elected" && !nullish(at(ev, "decision")) {
            let tokens = items(at(ev, "tokens"));
            let shown: Vec<&Json> = tokens.iter().take(2).collect();
            let list = if tokens.is_empty() {
                String::new()
            } else {
                format!(" ({})", join(&shown, ", "))
            };
            format!("Elected: {}{list}.", text(at(ev, "reason")))
        } else {
            "Observed color token extracted from the site's palette, semantic CSS, or component styles.".to_string()
        };
        lines.push(format!("- **{}** ({hex}): {why}", titleize(role)));
    }
    let primary = at(evidence, "primary");
    if jstr(at(primary, "decision")) == "refused" && !roles.iter().any(|(k, _)| k == "primary") {
        let alternates = items(at(primary, "alternates"));
        let candidates = if alternates.is_empty() {
            String::new()
        } else {
            let colors: Vec<&Json> = alternates
                .iter()
                .filter_map(|a| at(Some(a), "color"))
                .collect();
            format!(" Candidates: {}.", join(&colors, ", "))
        };
        lines.push(format!(
            "- **Primary**: not elected, {}.{candidates}",
            text(at(primary, "reason"))
        ));
    }
    lines.join("\n")
}

fn build_typography_section(result: J, tokens: &[(String, Fields)]) -> String {
    let mut lines = vec!["## Typography".to_string()];
    for (name, token) in tokens.iter().take(6) {
        let get = |key: &str| token.iter().find(|(k, _)| k == key).map(|(_, v)| v);
        let family = match get("fontFamily") {
            Some(Y::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let size = match get("fontSize") {
            Some(Y::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let weight = match get("fontWeight") {
            Some(Y::Num(n)) => human_weight(n.parse().unwrap_or(0.0)),
            _ => "",
        };
        let parts: Vec<String> = [family, size, Some(weight.to_string())]
            .into_iter()
            .flatten()
            .filter(|p| !p.is_empty())
            .map(|p| inline(&p))
            .collect();
        lines.push(format!("- **{}**: {}", titleize(name), parts.join(", ")));
    }
    let sources = at(at(result, "typography"), "sources");
    let google = items(at(sources, "googleFonts"));
    if !google.is_empty() {
        lines.push(format!(
            "- **Font source**: Google Fonts ({})",
            join(&google.iter().collect::<Vec<_>>(), ", ")
        ));
    }
    let urls = items(at(sources, "urls"));
    if !urls.is_empty() {
        lines.push(format!(
            "- **Font URLs**: {}",
            join(&urls.iter().collect::<Vec<_>>(), ", ")
        ));
    }
    lines.join("\n")
}

fn build_layout_section(result: J, spacing: &[(String, String)]) -> String {
    let scale_type = at(at(result, "spacing"), "scaleType");
    let mut lines = vec!["## Layout".to_string()];
    if truthy(scale_type) {
        lines.push(format!(
            "Observed spacing scale: {} spacing scale.",
            text(scale_type)
        ));
    }
    if !spacing.is_empty() {
        let list: Vec<String> = spacing.iter().map(|(k, v)| format!("{k} {v}")).collect();
        lines.push(format!("- **Spacing tokens**: {}", list.join(", ")));
    }
    let breakpoints = breakpoint_values(result);
    if !breakpoints.is_empty() {
        lines.push(format!(
            "- **Responsive breakpoints**: {}",
            join(&breakpoints.into_iter().take(6).collect::<Vec<_>>(), ", ")
        ));
    }
    lines.join("\n")
}

fn breakpoint_values<'a>(result: J<'a>) -> Vec<&'a Json> {
    items(at(result, "breakpoints"))
        .iter()
        .filter_map(|bp| at(Some(bp), "px"))
        .filter(|px| truthy(Some(px)))
        .collect()
}

fn build_elevation_section(result: J) -> String {
    let shadows = items(at(result, "shadows"));
    let seen: Vec<&Json> = shadows
        .iter()
        .take(3)
        .map(|s| at(Some(s), "shadow").unwrap_or(&NULL))
        .collect();
    format!(
        "## Elevation & Depth\nObserved box-shadow styles: {}",
        join(&seen, "; ")
    )
}

const NULL: Json = Json::Leaf(Value::Null);

fn build_shapes_section(rounded: &[(String, String)]) -> String {
    let list: Vec<String> = rounded.iter().map(|(k, v)| format!("{k} {v}")).collect();
    format!(
        "## Shapes\nObserved rounded-corner tokens: {}.",
        list.join(", ")
    )
}

fn build_components_section(result: J) -> Option<String> {
    let components = at(result, "components");
    let mut lines = vec!["## Components".to_string()];

    if let Some(button) = first_button(at(components, "buttons")) {
        let btn = default_state(button);
        let mut parts: Vec<String> = vec![];
        if truthy(at(btn, "borderRadius")) {
            parts.push(format!("radius {}", text(at(btn, "borderRadius"))));
        }
        let bg = at(btn, "backgroundColor");
        if truthy(bg) && !is_transparent_color(bg) {
            parts.push(format!(
                "background {}",
                to_hex(bg).unwrap_or_else(|| text(bg))
            ));
        }
        let color = or(at(btn, "color"), at(btn, "textColor"));
        if truthy(color) {
            parts.push(format!(
                "text {}",
                to_hex(color).unwrap_or_else(|| text(color))
            ));
        }
        if truthy(at(btn, "padding")) {
            parts.push(format!("padding {}", text(at(btn, "padding"))));
        }
        if has_visible_border(at(btn, "border")) {
            parts.push(format!("border {}", text(at(btn, "border"))));
        }
        if !parts.is_empty() {
            lines.push(format!(
                "- **Buttons**: Observed sample with {}",
                parts.join(", ")
            ));
        }
    }

    if let Some(input) = first_input(at(components, "inputs")) {
        let inp = default_state(input);
        let mut parts: Vec<String> = vec![];
        if has_visible_border(at(inp, "border")) {
            let border = jstr(at(inp, "border"));
            let head: Vec<&str> = border.split(' ').take(2).collect();
            parts.push(format!("{} border", inline(&head.join(" "))));
        }
        if truthy(at(inp, "borderRadius")) {
            parts.push(format!("{} radius", text(at(inp, "borderRadius"))));
        }
        if !parts.is_empty() {
            lines.push(format!(
                "- **Inputs**: Observed sample with {}",
                parts.join(", ")
            ));
        }
    }

    (lines.len() > 1).then(|| lines.join("\n"))
}

/* -------------------------------- predicates -------------------------------- */

fn has_layout_evidence(result: J, spacing: &[(String, String)]) -> bool {
    !spacing.is_empty() || !breakpoint_values(result).is_empty()
}

fn has_elevation_evidence(result: J) -> bool {
    !items(at(result, "shadows")).is_empty()
}

fn has_component_evidence(result: J) -> bool {
    let components = at(result, "components");
    first_button(at(components, "buttons")).is_some()
        || first_input(at(components, "inputs")).is_some()
}

fn first_button<'a>(buttons: J<'a>) -> Option<&'a Json> {
    let Some(Json::Arr(list)) = buttons else {
        return None;
    };
    let states: Vec<&Json> = list.iter().filter_map(default_state).collect();
    let styled = |b: &Json| {
        let b = Some(b);
        let bg = at(b, "backgroundColor");
        (truthy(bg) && !is_transparent_color(bg))
            || positive_dimension(at(b, "borderRadius"))
            || meaningful_padding(at(b, "padding"))
            || has_visible_border(at(b, "border"))
    };
    let any = |b: &Json| {
        let b = Some(b);
        [
            "backgroundColor",
            "color",
            "textColor",
            "padding",
            "borderRadius",
        ]
        .iter()
        .any(|k| truthy(at(b, k)))
            || has_visible_border(at(b, "border"))
    };
    states
        .iter()
        .copied()
        .find(|b| styled(b))
        .or_else(|| states.iter().copied().find(|b| any(b)))
}

/// The first input of any shape: a list, or groups keyed by input type.
fn first_input<'a>(inputs: J<'a>) -> Option<&'a Json> {
    if !truthy(inputs) {
        return None;
    }
    match inputs? {
        Json::Arr(a) => a.first().filter(|v| !nullish(Some(v))),
        obj => [at(Some(obj), "text"), at(Some(obj), "search")]
            .into_iter()
            .find_map(|group| items(group).first().filter(|v| !nullish(Some(v))))
            .or_else(|| {
                entries(Some(obj)).iter().find_map(|(_, v)| match v {
                    Json::Arr(a) => a.first().filter(|v| !nullish(Some(v))),
                    other => (!nullish(Some(other))).then_some(other),
                })
            }),
    }
}

fn has_visible_border(value: J) -> bool {
    if !truthy(value) {
        return false;
    }
    let raw = js_trim(&jstr(value)).to_lowercase();
    raw != "none" && !raw.contains(" none ") && !raw.starts_with("0px none")
}

fn meaningful_padding(value: J) -> bool {
    static WS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!("[{JS_WS}]+")).expect("constant"));
    truthy(value) && WS.split(&jstr(value)).any(positive_dimension_str)
}

fn positive_dimension(value: J) -> bool {
    truthy(value) && positive_dimension_str(&jstr(value))
}

fn positive_dimension_str(value: &str) -> bool {
    static PX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([0-9]*\.?[0-9]+)px$").expect("constant"));
    PX.captures(value).is_some_and(|m| pf(&m[1]) > 0.0)
}

/* ---------------------------------- text ----------------------------------- */

/// `s.replace(/[-_]+/g, ' ').replace(/\b\w/g, upper)` over ASCII word characters.
fn titleize(s: &str) -> String {
    static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[-_]+").expect("constant"));
    let spaced = SEPARATORS.replace_all(s, " ");
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = String::with_capacity(spaced.len());
    let mut prev_word = false;
    for c in spaced.chars() {
        out.push(if word(c) && !prev_word {
            c.to_ascii_uppercase()
        } else {
            c
        });
        prev_word = word(c);
    }
    inline(&out)
}

fn human_weight(n: f64) -> &'static str {
    if n == 0.0 || n.is_nan() {
        ""
    } else if n <= 300.0 {
        "light"
    } else if n <= 400.0 {
        "regular"
    } else if n <= 500.0 {
        "medium"
    } else if n <= 600.0 {
        "semi-bold"
    } else if n <= 700.0 {
        "bold"
    } else {
        "extra-bold"
    }
}
