//! Token conformance: rendered colours, radii and font sizes against a DTCG token
//! set. Port of the pinned reference `lib/token-conformance.ts`.
//!
//! Token documents are read in the order JavaScript would enumerate their keys
//! (array-index keys ascending, then insertion order), because the first nearest
//! token wins a tie.
use crate::drift::{JS_WS, count_or_one, js_num, js_round, js_string, js_trim};
use designflare_color::colors::{convert_color, delta_e2000};
use designflare_model::model::BrandingResult;
use designflare_model::normalize::parse_float;
use regex::Regex;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use std::collections::HashMap;
use std::fmt;
use std::sync::LazyLock;

/// A rendered colour within this ΔE2000 of a token counts as that token.
pub const COLOR_MATCH_DELTA_E: f64 = 2.3;
const ALIAS_DEPTH: usize = 16;
const ROOT_FONT_PX: f64 = 16.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TokenKind {
    Color,
    Radius,
    FontSize,
    Dimension,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConformanceCategory {
    Color,
    Radius,
    FontSize,
}

impl ConformanceCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Color => "color",
            Self::Radius => "radius",
            Self::FontSize => "fontSize",
        }
    }
}

/// Lowercase hex for a colour, pixels for a dimension.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TokenValue {
    Hex(String),
    Px(f64),
}

impl TokenValue {
    fn text(&self) -> String {
        match self {
            Self::Hex(h) => h.clone(),
            Self::Px(p) => js_num(*p),
        }
    }
    fn px(&self) -> f64 {
        match self {
            Self::Hex(_) => f64::NAN,
            Self::Px(p) => *p,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesignToken {
    pub name: String,
    pub kind: TokenKind,
    pub value: TokenValue,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Nearest {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OffTokenValue {
    pub category: ConformanceCategory,
    pub value: String,
    pub count: f64,
    pub nearest: Option<Nearest>,
    /// ΔE2000 for colours, pixels for dimensions.
    pub distance: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryConformance {
    pub checked: usize,
    pub off_token: usize,
    /// Tokens of this kind in the file; 0 means nothing to match against.
    pub tokens: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenCounts {
    pub color: usize,
    pub radius: usize,
    pub font_size: usize,
    pub dimension: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Categories {
    pub color: CategoryConformance,
    pub radius: CategoryConformance,
    pub font_size: CategoryConformance,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConformanceReport {
    pub checked_at: String,
    pub url: String,
    pub commit: Option<String>,
    pub token_sources: Vec<String>,
    pub tokens: TokenCounts,
    pub categories: Categories,
    pub off_token: Vec<OffTokenValue>,
}

impl ConformanceReport {
    /// The generated model type carried by `BrandingResult.token_conformance`.
    pub fn to_model(&self) -> designflare_model::model::ConformanceReport {
        serde_json::from_value(serde_json::to_value(self).unwrap_or(Value::Null))
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ConformanceOptions {
    pub color_delta_e: Option<f64>,
    pub checked_at: Option<String>,
    pub commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenFileError {
    InvalidJson { source: String },
    NoTokens { source: String },
}

impl fmt::Display for TokenFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson { source } => write!(f, "{source}: not valid JSON"),
            Self::NoTokens { source } => write!(f, "{source}: no colour or dimension tokens found"),
        }
    }
}
impl std::error::Error for TokenFileError {}

/* ------------------------------ ordered JSON ------------------------------- */

/// A JSON group tree whose objects keep JavaScript key-enumeration order.
/// Anything that is not an object (including arrays) is a plain value.
enum Node {
    Obj(Vec<(String, Node)>),
    Other(Value),
}

fn array_index(key: &str) -> Option<u32> {
    let canonical = key == "0" || key.starts_with(|c: char| ('1'..='9').contains(&c));
    if !canonical || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|&n| n != u32::MAX)
}

/// Integer-like keys first, ascending; the rest in insertion order.
fn js_key_order(mut entries: Vec<(String, Node)>) -> Vec<(String, Node)> {
    entries.sort_by_key(|(k, _)| array_index(k).map_or((1, 0), |n| (0, n)));
    entries
}

impl Node {
    fn from_value(v: &Value) -> Node {
        match v {
            Value::Object(o) => Node::Obj(js_key_order(
                o.iter()
                    .map(|(k, v)| (k.clone(), Node::from_value(v)))
                    .collect(),
            )),
            other => Node::Other(other.clone()),
        }
    }

    fn to_value(&self) -> Value {
        match self {
            Node::Obj(entries) => Value::Object(
                entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_value()))
                    .collect(),
            ),
            Node::Other(v) => v.clone(),
        }
    }
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Node;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Node, E> {
                Ok(Node::Other(Value::Bool(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Node, E> {
                Ok(Node::Other(Value::from(v)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Node, E> {
                Ok(Node::Other(Value::from(v)))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Node, E> {
                Ok(Node::Other(
                    Number::from_f64(v).map_or(Value::Null, Value::Number),
                ))
            }
            fn visit_str<E>(self, v: &str) -> Result<Node, E> {
                Ok(Node::Other(Value::String(v.to_string())))
            }
            fn visit_unit<E>(self) -> Result<Node, E> {
                Ok(Node::Other(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Node, A::Error> {
                Vec::<Value>::deserialize(de::value::SeqAccessDeserializer::new(seq))
                    .map(|v| Node::Other(Value::Array(v)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Node, A::Error> {
                let mut entries: Vec<(String, Node)> = vec![];
                let mut seen: HashMap<String, usize> = HashMap::new();
                while let Some((k, v)) = map.next_entry::<String, Node>()? {
                    // JSON.parse: a repeated key keeps its first position and takes the last value.
                    match seen.get(&k) {
                        Some(&i) => entries[i].1 = v,
                        None => {
                            seen.insert(k.clone(), entries.len());
                            entries.push((k, v));
                        }
                    }
                }
                Ok(Node::Obj(js_key_order(entries)))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/* ------------------------------ token reading ------------------------------ */

fn parse_dimension_px(value: Option<&Value>) -> Option<f64> {
    static DIMENSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(-?[0-9]+(?:\.[0-9]+)?)(px|rem)?$").expect("constant"));
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let m = DIMENSION.captures(js_trim(s))?;
            let n: f64 = m[1].parse().ok()?;
            Some(if m.get(2).is_some_and(|u| u.as_str() == "rem") {
                n * ROOT_FONT_PX
            } else {
                n
            })
        }
        Value::Object(o) => {
            let n = o.get("value")?.as_f64()?;
            Some(if o.get("unit").and_then(Value::as_str) == Some("rem") {
                n * ROOT_FONT_PX
            } else {
                n
            })
        }
        _ => None,
    }
}

fn hex_of(css: &str) -> Option<String> {
    convert_color(css).map(|c| c.hex)
}

fn parse_color_hex(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => hex_of(s),
        Value::Object(o) => {
            if let Some(Value::String(h)) = o.get("hex") {
                return hex_of(h);
            }
            let c = o.get("components")?.as_array()?;
            let nums: Vec<f64> = c.iter().take(3).filter_map(Value::as_f64).collect();
            if c.len() < 3 || nums.len() != 3 {
                return None;
            }
            let to255 = |n: f64| js_round(n.clamp(0.0, 1.0) * 255.0);
            hex_of(&format!(
                "rgb({}, {}, {})",
                to255(nums[0]),
                to255(nums[1]),
                to255(nums[2])
            ))
        }
        _ => None,
    }
}

struct RawToken {
    path: String,
    ty: Option<String>,
    value: Value,
}

/// A dimension token's kind comes from its name: a radius is never a font size,
/// whatever its pixels.
pub fn dimension_kind(path: &str) -> TokenKind {
    static RADIUS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("(?i-u:radius|rounded|corner)").expect("constant"));
    static FONT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?i-u:font|text|type|heading|body|caption|display)").expect("constant")
    });
    if RADIUS.is_match(path) {
        TokenKind::Radius
    } else if FONT.is_match(path) {
        TokenKind::FontSize
    } else {
        TokenKind::Dimension
    }
}

fn collect_tokens(
    entries: &[(String, Node)],
    path: &[&str],
    inherited: Option<&str>,
    out: &mut Vec<RawToken>,
) {
    let lookup = |key: &str| entries.iter().find(|(k, _)| k == key).map(|(_, n)| n);
    let ty = match lookup("$type") {
        Some(Node::Other(Value::String(s))) => Some(s.as_str()),
        _ => inherited,
    };
    if let Some(value) = lookup("$value") {
        out.push(RawToken {
            path: path.join("."),
            ty: ty.map(str::to_string),
            value: value.to_value(),
        });
        return;
    }
    for (key, child) in entries {
        if key.starts_with('$') {
            continue;
        }
        if let Node::Obj(inner) = child {
            let mut next = path.to_vec();
            next.push(key);
            collect_tokens(inner, &next, ty, out);
        }
    }
}

/// `/^\{.+\}$/` — `.` excludes line terminators.
fn alias_target(value: &Value) -> Option<&str> {
    let s = value.as_str()?;
    let inner = s.strip_prefix('{')?.strip_suffix('}')?;
    (!inner.is_empty() && !inner.contains(['\n', '\r', '\u{2028}', '\u{2029}'])).then_some(inner)
}

struct Resolved {
    value: Value,
    ty: Option<String>,
}

fn resolve_alias(
    value: &Value,
    raw: &[RawToken],
    by_path: &HashMap<&str, usize>,
    depth: usize,
) -> Resolved {
    let unresolved = || Resolved {
        value: value.clone(),
        ty: None,
    };
    let Some(path) = alias_target(value).filter(|_| depth <= ALIAS_DEPTH) else {
        return unresolved();
    };
    let Some(&i) = by_path.get(path) else {
        return unresolved();
    };
    let inner = resolve_alias(&raw[i].value, raw, by_path, depth + 1);
    Resolved {
        value: inner.value,
        ty: inner.ty.or_else(|| raw[i].ty.clone()),
    }
}

fn read_nodes(root: &Node, source: &str) -> Vec<DesignToken> {
    let Node::Obj(entries) = root else {
        return vec![];
    };
    let mut raw = vec![];
    collect_tokens(entries, &[], None, &mut raw);
    // Duplicate paths (a dotted key against a nested group): the later one wins.
    let by_path: HashMap<&str, usize> = raw
        .iter()
        .enumerate()
        .map(|(i, t)| (t.path.as_str(), i))
        .collect();
    let mut tokens = vec![];
    let mut push = |name: String, kind, value| {
        tokens.push(DesignToken {
            name,
            kind,
            value,
            source: source.to_string(),
        });
    };
    for t in &raw {
        let resolved = resolve_alias(&t.value, &raw, &by_path, 0);
        let ty = t.ty.as_deref().or(resolved.ty.as_deref());
        if ty == Some("typography")
            && let Value::Object(o) = &resolved.value
        {
            let size = o
                .get("fontSize")
                .map(|f| resolve_alias(f, &raw, &by_path, 0).value);
            if let Some(px) = parse_dimension_px(size.as_ref()) {
                push(
                    format!("{}.fontSize", t.path),
                    TokenKind::FontSize,
                    TokenValue::Px(px),
                );
            }
            continue;
        }
        match ty {
            Some("color") => {
                if let Some(hex) = parse_color_hex(Some(&resolved.value)) {
                    push(t.path.clone(), TokenKind::Color, TokenValue::Hex(hex));
                }
            }
            Some(kind @ ("dimension" | "fontSize")) => {
                if let Some(px) = parse_dimension_px(Some(&resolved.value)) {
                    let kind = if kind == "fontSize" {
                        TokenKind::FontSize
                    } else {
                        dimension_kind(&t.path)
                    };
                    push(t.path.clone(), kind, TokenValue::Px(px));
                }
            }
            _ => {}
        }
    }
    tokens
}

/// Flatten a DTCG document into colour and dimension tokens. Groups pass their
/// `$type` down, `{group.token}` aliases resolve through the whole file (to a depth
/// of 16, so cycles end), and a typography composite contributes its `fontSize`.
/// Anything else is skipped.
///
/// A `serde_json::Value` has already sorted its object keys, so tokens come out in
/// key order; use [`parse_token_file`] when document order matters (ties for the
/// nearest token go to the first one).
pub fn read_token_document(doc: &Value, source: &str) -> Vec<DesignToken> {
    read_nodes(&Node::from_value(doc), source)
}

/// Parse a token file, keeping the document's own key order.
pub fn parse_token_file(text: &str, source: &str) -> Result<Vec<DesignToken>, TokenFileError> {
    let root: Node = serde_json::from_str(text).map_err(|_| TokenFileError::InvalidJson {
        source: source.to_string(),
    })?;
    let tokens = read_nodes(&root, source);
    if tokens.is_empty() {
        return Err(TokenFileError::NoTokens {
            source: source.to_string(),
        });
    }
    Ok(tokens)
}

/* -------------------------------- rendering -------------------------------- */

struct Rendered {
    value: String,
    count: f64,
}

/// Insertion-ordered tally.
fn tally(rows: impl IntoIterator<Item = (String, f64)>) -> Vec<Rendered> {
    let mut out: Vec<Rendered> = vec![];
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (value, count) in rows {
        match seen.get(&value) {
            Some(&i) => out[i].count += count,
            None => {
                seen.insert(value.clone(), out.len());
                out.push(Rendered { value, count });
            }
        }
    }
    out
}

fn px_of(size: Option<&Value>) -> Option<f64> {
    static PX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(r"(-?[0-9]+(?:\.[0-9]+)?)[{JS_WS}]*px")).expect("constant")
    });
    let text = match size {
        None | Some(Value::Null) => String::new(),
        s => js_string(s),
    };
    PX.captures(&text)?[1].parse().ok()
}

fn rendered_colors(result: &Value) -> Vec<Rendered> {
    let colors = result.get("colors");
    let detected = colors
        .and_then(|c| c.get("detected"))
        .and_then(Value::as_array)
        .filter(|d| !d.is_empty());
    let rows = detected
        .or_else(|| {
            colors
                .and_then(|c| c.get("palette"))
                .and_then(Value::as_array)
        })
        .map_or(&[][..], Vec::as_slice);
    tally(rows.iter().filter_map(|r| {
        let source = match r.get("normalized") {
            None | Some(Value::Null) => r.get("color"),
            n => n,
        };
        let source = match source {
            None | Some(Value::Null) => return None,
            Some(v) => js_string(Some(v)),
        };
        Some((hex_of(&source)?, count_or_one(r.get("count"))))
    }))
}

fn rendered_radii(result: &Value) -> Vec<Rendered> {
    let values = result
        .get("borderRadius")
        .and_then(|b| b.get("values"))
        .and_then(Value::as_array);
    values
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(|v| {
            let px = px_of(v.get("value"))?;
            Some(Rendered {
                value: format!("{}px", js_num(px)),
                count: count_or_one(v.get("count")),
            })
        })
        .collect()
}

fn rendered_font_sizes(result: &Value) -> Vec<Rendered> {
    let styles = result
        .get("typography")
        .and_then(|t| t.get("styles"))
        .and_then(Value::as_array);
    tally(
        styles
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .filter_map(|s| {
                Some((
                    format!("{}px", js_num(px_of(s.get("size"))?)),
                    count_or_one(s.get("count")),
                ))
            }),
    )
}

/// First token at the smallest distance (a later equal one never replaces it).
fn nearest(
    tokens: &[DesignToken],
    distance: impl Fn(&DesignToken) -> f64,
) -> Option<(&DesignToken, f64)> {
    let mut best: Option<(&DesignToken, f64)> = None;
    for t in tokens {
        let d = distance(t);
        if best.is_none_or(|(_, b)| d < b) {
            best = Some((t, d));
        }
    }
    best
}

fn round2(n: f64) -> f64 {
    js_round(n * 100.0) / 100.0
}

/// Every rendered colour, radius and font size against the token set. A colour
/// matches within ΔE2000; a dimension matches on the pixel value. Off-token values
/// carry the nearest token and how far it is, worst offenders first.
pub fn check_conformance(
    result: &BrandingResult,
    tokens: &[DesignToken],
    options: &ConformanceOptions,
) -> ConformanceReport {
    check_conformance_value(
        &serde_json::to_value(result).unwrap_or(Value::Null),
        tokens,
        options,
    )
}

pub fn check_conformance_value(
    result: &Value,
    tokens: &[DesignToken],
    options: &ConformanceOptions,
) -> ConformanceReport {
    let by_kind = |kind: TokenKind| -> Vec<DesignToken> {
        tokens.iter().filter(|t| t.kind == kind).cloned().collect()
    };
    let color_tokens = by_kind(TokenKind::Color);
    let generic = by_kind(TokenKind::Dimension);
    // A kind with no named tokens falls back to the unnamed dimensions.
    let or_generic = |own: Vec<DesignToken>| if own.is_empty() { generic.clone() } else { own };
    let radius_tokens = or_generic(by_kind(TokenKind::Radius));
    let font_tokens = or_generic(by_kind(TokenKind::FontSize));
    let max_delta_e = options.color_delta_e.unwrap_or(COLOR_MATCH_DELTA_E);
    let mut off_token = vec![];
    let mut categories = Categories {
        color: CategoryConformance {
            tokens: color_tokens.len(),
            ..Default::default()
        },
        radius: CategoryConformance {
            tokens: radius_tokens.len(),
            ..Default::default()
        },
        font_size: CategoryConformance {
            tokens: font_tokens.len(),
            ..Default::default()
        },
    };

    for r in rendered_colors(result) {
        categories.color.checked += 1;
        let near = nearest(&color_tokens, |t| delta_e2000(&r.value, &t.value.text()));
        if near.is_some_and(|(_, d)| d <= max_delta_e) {
            continue;
        }
        categories.color.off_token += 1;
        off_token.push(OffTokenValue {
            category: ConformanceCategory::Color,
            value: r.value,
            count: r.count,
            nearest: near.map(|(t, _)| Nearest {
                name: t.name.clone(),
                value: t.value.text(),
            }),
            distance: near.map(|(_, d)| round2(d)),
        });
    }

    let dimension_rows = [
        (
            ConformanceCategory::Radius,
            rendered_radii(result),
            &radius_tokens,
        ),
        (
            ConformanceCategory::FontSize,
            rendered_font_sizes(result),
            &font_tokens,
        ),
    ];
    for (category, rows, candidates) in dimension_rows {
        for r in rows {
            let stats = match category {
                ConformanceCategory::Radius => &mut categories.radius,
                _ => &mut categories.font_size,
            };
            stats.checked += 1;
            let px = parse_float(&r.value).unwrap_or(f64::NAN);
            let near = nearest(candidates, |t| (px - t.value.px()).abs());
            if near.is_some_and(|(_, d)| d == 0.0) {
                continue;
            }
            stats.off_token += 1;
            off_token.push(OffTokenValue {
                category,
                value: r.value,
                count: r.count,
                nearest: near.map(|(t, _)| Nearest {
                    name: t.name.clone(),
                    value: format!("{}px", t.value.text()),
                }),
                distance: near.map(|(_, d)| round2(d)),
            });
        }
    }

    // Worst offenders first. Ties break on category then value; plain code-unit
    // order stands in for the reference's localeCompare (same for these ASCII values).
    off_token.sort_by(|a, b| {
        b.count
            .partial_cmp(&a.count)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.category.as_str().cmp(b.category.as_str()))
            .then_with(|| a.value.cmp(&b.value))
    });
    let mut token_sources: Vec<String> = vec![];
    for t in tokens {
        if !token_sources.contains(&t.source) {
            token_sources.push(t.source.clone());
        }
    }
    ConformanceReport {
        checked_at: options
            .checked_at
            .clone()
            .unwrap_or_else(designflare_model::iso8601::now),
        url: result
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        commit: options.commit.clone(),
        token_sources,
        tokens: TokenCounts {
            color: color_tokens.len(),
            radius: radius_tokens.len(),
            font_size: font_tokens.len(),
            dimension: generic.len(),
        },
        categories,
        off_token,
    }
}

/// The commit a pipeline is checking, from the variables CI systems set (first
/// non-empty wins).
pub fn commit_from_env(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    [
        "GITHUB_SHA",
        "BUILD_SOURCEVERSION",
        "CI_COMMIT_SHA",
        "BITBUCKET_COMMIT",
    ]
    .into_iter()
    .find_map(|key| env(key).filter(|v| !v.is_empty()))
}

/// `commit_from_env` over the process environment.
pub fn commit_from_process_env() -> Option<String> {
    commit_from_env(|key| std::env::var(key).ok())
}
