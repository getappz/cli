//! Drift engine: compares two extractions and reports a 0-100 score, a verdict and
//! the changes behind it. Port of the pinned reference `lib/drift.ts`.
//!
//! The comparison runs over `serde_json::Value` because persisted baselines are
//! untrusted: a viewport width may be a string, a list may be `null`. The typed
//! entry point serializes a `BrandingResult` and calls the same engine.
use designflare_color::color_parse::{js_number, parse_css_color};
use designflare_color::colors::rgb_to_lab;
use designflare_model::model::BrandingResult;
use designflare_model::normalize::parse_float;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use url::Url;

/* ------------------------------ configuration ------------------------------ */

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriftWeights {
    pub color: f64,
    pub typography: f64,
    pub spacing: f64,
    pub radius: f64,
    pub shadow: f64,
    pub logo: f64,
    pub tech: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriftConfig {
    /// ΔE at or below this: colors treated as identical.
    pub color_same: f64,
    /// ΔE at or below this (and above `color_same`): a color "shifted". Beyond: removed/added.
    pub color_shift: f64,
    /// Percent change at or below this: a dimension is unchanged.
    pub dim_pct: f64,
    /// Percent change at or below this (and above `dim_pct`): "shifted". Beyond: removed/added.
    pub dim_shift_pct: f64,
    pub weights: DriftWeights,
    /// score > fail_threshold => drift.
    pub fail_threshold: f64,
}

pub const DEFAULT_DRIFT_CONFIG: DriftConfig = DriftConfig {
    color_same: 2.3,
    color_shift: 15.0,
    dim_pct: 4.0,
    dim_shift_pct: 25.0,
    weights: DriftWeights {
        color: 1.0,
        typography: 1.0,
        spacing: 0.8,
        radius: 0.6,
        shadow: 0.6,
        logo: 0.8,
        tech: 0.6,
    },
    fail_threshold: 10.0,
};

impl Default for DriftConfig {
    fn default() -> Self {
        DEFAULT_DRIFT_CONFIG
    }
}

/// The reference's `Partial<DriftConfig>`: unset fields keep the defaults, and
/// weights merge one by one.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DriftWeightsOverride {
    pub color: Option<f64>,
    pub typography: Option<f64>,
    pub spacing: Option<f64>,
    pub radius: Option<f64>,
    pub shadow: Option<f64>,
    pub logo: Option<f64>,
    pub tech: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DriftConfigOverride {
    pub color_same: Option<f64>,
    pub color_shift: Option<f64>,
    pub dim_pct: Option<f64>,
    pub dim_shift_pct: Option<f64>,
    pub weights: DriftWeightsOverride,
    pub fail_threshold: Option<f64>,
}

impl DriftConfig {
    pub fn with(self, o: &DriftConfigOverride) -> Self {
        let w = &o.weights;
        Self {
            color_same: o.color_same.unwrap_or(self.color_same),
            color_shift: o.color_shift.unwrap_or(self.color_shift),
            dim_pct: o.dim_pct.unwrap_or(self.dim_pct),
            dim_shift_pct: o.dim_shift_pct.unwrap_or(self.dim_shift_pct),
            weights: DriftWeights {
                color: w.color.unwrap_or(self.weights.color),
                typography: w.typography.unwrap_or(self.weights.typography),
                spacing: w.spacing.unwrap_or(self.weights.spacing),
                radius: w.radius.unwrap_or(self.weights.radius),
                shadow: w.shadow.unwrap_or(self.weights.shadow),
                logo: w.logo.unwrap_or(self.weights.logo),
                tech: w.tech.unwrap_or(self.weights.tech),
            },
            fail_threshold: o.fail_threshold.unwrap_or(self.fail_threshold),
        }
    }
}

/* --------------------------------- report ---------------------------------- */

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriftKind {
    Changed,
    Added,
    Removed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriftCategory {
    Color,
    Typography,
    Spacing,
    Radius,
    Shadow,
    Logo,
    Tech,
}

impl DriftCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Color => "color",
            Self::Typography => "typography",
            Self::Spacing => "spacing",
            Self::Radius => "radius",
            Self::Shadow => "shadow",
            Self::Logo => "logo",
            Self::Tech => "tech",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriftChange {
    pub category: DriftCategory,
    pub kind: DriftKind,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// ΔE for colors, percent change for dimensions. Never non-finite.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CategoryResult {
    pub category: DriftCategory,
    /// 0..1
    pub score: f64,
    pub changed: u32,
    pub added: u32,
    pub removed: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriftStatus {
    Stable,
    Drift,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftSummary {
    pub changed: u32,
    pub added: u32,
    pub removed: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriftReport {
    /// 0..100, 0 = identical (an integer value).
    pub score: f64,
    pub status: DriftStatus,
    pub threshold: f64,
    pub summary: DriftSummary,
    pub categories: Vec<CategoryResult>,
    pub changes: Vec<DriftChange>,
    /// Comparison-validity caveats; present only when there is at least one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<String>>,
    /// Degradation excluded every comparable category: the score is 0 by
    /// construction, so a gate must treat it as "could not evaluate".
    #[serde(default, skip_serializing_if = "is_false")]
    pub inconclusive: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/* ----------------------------- JS compatibility ---------------------------- */

pub const JS_WS: &str = r"\t\n\x0B\x0C\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

pub fn is_js_ws(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `String.prototype.trim`.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_ws)
}

/// `Math.round`: halves go up, also for negatives.
pub fn js_round(x: f64) -> f64 {
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// `String(number)`, including the non-finite spellings.
pub fn js_num(n: f64) -> String {
    if n.is_infinite() {
        if n > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else {
        js_number(n)
    }
}

/// `String(value)`; `None` is `undefined`.
pub fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => js_num(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|e| match e {
                Value::Null => String::new(),
                e => js_string(Some(e)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

fn str_to_number(s: &str) -> f64 {
    static DECIMAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$").expect("constant")
    });
    let t = js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return u64::from_str_radix(rest, radix).map_or(f64::NAN, |n| n as f64);
        }
    }
    match t {
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ if DECIMAL.is_match(t) => t.parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

/// `Number(value)`; `None` is `undefined`.
pub fn js_to_number(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Object(_)) => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => str_to_number(s),
        Some(a @ Value::Array(_)) => str_to_number(&js_string(Some(a))),
    }
}

/// Boolean(value).
pub fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

/// The string when the value is a non-empty string (truthy and usable as text).
fn truthy_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn js_array(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// `a ?? b` for a count-like field.
pub fn count_or_one(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => 1.0,
        v => js_to_number(v),
    }
}

fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/* ------------------------------- color math -------------------------------- */

/// The drift engine's own reader: hex (3/6/8 digits, `#` optional) and legacy rgb().
fn parse_color(input: &str) -> Option<[f64; 3]> {
    static RGB: LazyLock<Regex> = LazyLock::new(|| {
        let ws = format!("[{JS_WS}]*");
        Regex::new(&format!(
            r"(?i)rgba?\({ws}([0-9]+){ws},{ws}([0-9]+){ws},{ws}([0-9]+)"
        ))
        .expect("constant")
    });
    let s = js_trim(input);
    let h = s.strip_prefix('#').unwrap_or(s);
    if h.chars().all(|c| c.is_ascii_hexdigit()) {
        let expanded: String;
        let mut h = h;
        if h.len() == 3 {
            expanded = h.chars().flat_map(|c| [c, c]).collect();
            h = &expanded;
        }
        if h.len() == 8 {
            h = &h[..6];
        }
        if h.len() == 6 {
            let byte = |i: usize| f64::from(u8::from_str_radix(&h[i..i + 2], 16).unwrap_or(0));
            return Some([byte(0), byte(2), byte(4)]);
        }
    }
    let m = RGB.captures(s)?;
    let n = |i: usize| m[i].parse::<f64>().ok();
    Some([n(1)?, n(2)?, n(3)?])
}

/// CIE76 distance between two color strings. Two values it cannot read are
/// incomparable, not far apart: identical text is 0, different text is Infinity.
fn delta_e(a: &str, b: &str) -> f64 {
    let (Some(ra), Some(rb)) = (parse_color(a), parse_color(b)) else {
        return if js_trim(a) == js_trim(b) {
            0.0
        } else {
            f64::INFINITY
        };
    };
    let la = rgb_to_lab(ra[0], ra[1], ra[2]);
    let lb = rgb_to_lab(rb[0], rb[1], rb[2]);
    la.iter()
        .zip(lb)
        .map(|(x, y)| (x - y).powi(2))
        .sum::<f64>()
        .sqrt()
}

/* --------------------------------- helpers --------------------------------- */

fn round1(n: f64) -> f64 {
    js_round(n * 10.0) / 10.0
}
fn clamp01(n: f64) -> f64 {
    n.clamp(0.0, 1.0)
}

fn pct_change(a: f64, b: f64) -> f64 {
    if a == 0.0 {
        return if b == 0.0 { 0.0 } else { 100.0 };
    }
    (a - b).abs() / a.abs() * 100.0
}

fn category_score(penalty: f64, base_count: usize, cand_count: usize) -> f64 {
    if base_count == 0 {
        return if cand_count > 0 { 1.0 } else { 0.0 };
    }
    clamp01(penalty / base_count as f64)
}

fn empty_result(category: DriftCategory) -> CategoryResult {
    CategoryResult {
        category,
        score: 0.0,
        changed: 0,
        added: 0,
        removed: 0,
    }
}

type Compared = (Vec<DriftChange>, CategoryResult);

fn change(
    category: DriftCategory,
    kind: DriftKind,
    label: &str,
    before: Option<&str>,
    after: Option<&str>,
    delta: Option<f64>,
) -> DriftChange {
    DriftChange {
        category,
        kind,
        label: label.to_string(),
        before: before.map(str::to_string),
        after: after.map(str::to_string),
        delta,
    }
}

/* -------------------------------- colors ----------------------------------- */

struct ColorEntry {
    hex: String,
    count: f64,
    role: Option<String>,
}

// Brand-critical roles dominate the score; structural greys barely move it.
fn role_weight(role: &str) -> f64 {
    match role.to_lowercase().as_str() {
        "accent" | "primary" | "brand" => 3.0,
        "cta" => 2.0,
        "secondary" => 1.5,
        "surface" | "background" => 0.3,
        _ => 1.0,
    }
}

fn color_weight(e: &ColorEntry) -> f64 {
    // Square-root dampening so a color used 1000x does not drown the rest.
    role_weight(e.role.as_deref().unwrap_or("")) * js_max(1.0, e.count).sqrt()
}

fn rgb_from_css(value: &str) -> Option<[f64; 3]> {
    parse_css_color(value).map(|c| [f64::from(c.r), f64::from(c.g), f64::from(c.b)])
}

/// Semantic values are authored strings: normalise to hex identity before
/// comparing, and keep an unreadable value equal to itself.
fn semantic_hex(value: &str) -> String {
    match parse_css_color(value) {
        Some(c) => format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b),
        None => value.to_string(),
    }
}

/// A role is present only if it names a colour that paints: empty and fully
/// transparent values are not colors.
fn present(value: Option<&Value>) -> Option<String> {
    if !js_truthy(value) {
        return None;
    }
    let text = js_string(value);
    if js_trim(&text).is_empty() {
        return None;
    }
    if parse_css_color(&text).is_some_and(|c| c.a == 0.0) {
        return None;
    }
    Some(text)
}

fn semantic_map(v: Option<&Value>) -> BTreeMap<&str, &Value> {
    v.and_then(Value::as_object)
        .map(|o| o.iter().map(|(k, v)| (k.as_str(), v)).collect())
        .unwrap_or_default()
}

struct SemanticOutcome {
    changes: Vec<DriftChange>,
    penalty: f64,
    weight: f64,
    changed: u32,
    added: u32,
    removed: u32,
}

/// Role by role. A moved role is scored; a role appearing or disappearing is
/// reported but never scored (its presence is a derived claim, not evidence), and
/// an unchanged role contributes neither penalty nor weight.
fn compare_semantic(
    base: Option<&Value>,
    cand: Option<&Value>,
    cfg: &DriftConfig,
) -> SemanticOutcome {
    let mut out = SemanticOutcome {
        changes: vec![],
        penalty: 0.0,
        weight: 0.0,
        changed: 0,
        added: 0,
        removed: 0,
    };
    let (b, c) = (semantic_map(base), semantic_map(cand));
    let mut roles: Vec<&str> = b.keys().chain(c.keys()).copied().collect();
    roles.sort_by(|x, y| utf16_cmp(x, y));
    roles.dedup();
    for role in roles {
        let before = present(b.get(role).copied());
        let after = present(c.get(role).copied());
        let w = role_weight(role);
        let label = format!("semantic.{role}");
        match (before, after) {
            (Some(before), Some(after)) => {
                let d = delta_e(&semantic_hex(&before), &semantic_hex(&after));
                if d <= cfg.color_same {
                    continue;
                }
                out.weight += w;
                out.changes.push(change(
                    DriftCategory::Color,
                    DriftKind::Changed,
                    &label,
                    Some(&before),
                    Some(&after),
                    // Two different unreadable values are Infinity: omit, never emit.
                    d.is_finite().then(|| round1(d)),
                ));
                // Beyond color_shift the role was replaced, not shifted: full weight.
                out.penalty += if d <= cfg.color_shift {
                    clamp01(d / cfg.color_shift) * w
                } else {
                    w
                };
                out.changed += 1;
            }
            (Some(before), None) => {
                out.changes.push(change(
                    DriftCategory::Color,
                    DriftKind::Removed,
                    &label,
                    Some(&before),
                    None,
                    None,
                ));
                out.removed += 1;
            }
            (None, Some(after)) => {
                out.changes.push(change(
                    DriftCategory::Color,
                    DriftKind::Added,
                    &label,
                    None,
                    Some(&after),
                    None,
                ));
                out.added += 1;
            }
            (None, None) => {}
        }
    }
    out
}

fn compare_colors(
    base: &[ColorEntry],
    cand: &[ColorEntry],
    cfg: &DriftConfig,
    semantic: (Option<&Value>, Option<&Value>),
) -> Compared {
    let mut changes = vec![];
    let mut used = HashSet::new();
    let (mut penalty, mut total_weight) = (0.0, 0.0);
    let (mut changed, mut removed, mut added) = (0, 0, 0);

    for bc in base {
        let w = color_weight(bc);
        total_weight += w;
        let mut best_idx = None;
        let mut best = f64::INFINITY;
        for (i, cc) in cand.iter().enumerate() {
            if used.contains(&i) {
                continue;
            }
            let d = delta_e(&bc.hex, &cc.hex);
            if d < best {
                best = d;
                best_idx = Some(i);
            }
        }
        match best_idx {
            Some(i) if best <= cfg.color_same => {
                used.insert(i);
            }
            Some(i) if best <= cfg.color_shift => {
                used.insert(i);
                changes.push(change(
                    DriftCategory::Color,
                    DriftKind::Changed,
                    &bc.hex,
                    Some(&bc.hex),
                    Some(&cand[i].hex),
                    Some(round1(best)),
                ));
                penalty += clamp01(best / cfg.color_shift) * w;
                changed += 1;
            }
            _ => {
                changes.push(change(
                    DriftCategory::Color,
                    DriftKind::Removed,
                    &bc.hex,
                    Some(&bc.hex),
                    None,
                    None,
                ));
                penalty += w;
                removed += 1;
            }
        }
    }
    for (i, cc) in cand.iter().enumerate() {
        if used.contains(&i) {
            continue;
        }
        changes.push(change(
            DriftCategory::Color,
            DriftKind::Added,
            &cc.hex,
            None,
            Some(&cc.hex),
            None,
        ));
        penalty += 0.5 * color_weight(cc);
        added += 1;
    }

    // The semantic map is scored apart from the palette, so a moved brand role is
    // not diluted by every stable palette entry; the category takes the worse one.
    let sem = compare_semantic(semantic.0, semantic.1, cfg);
    changes.extend(sem.changes);
    changed += sem.changed;
    added += sem.added;
    removed += sem.removed;

    let palette_score = if total_weight > 0.0 {
        clamp01(penalty / total_weight)
    } else if cand.is_empty() {
        0.0
    } else {
        1.0
    };
    let sem_score = if sem.weight > 0.0 {
        clamp01(sem.penalty / sem.weight)
    } else {
        0.0
    };
    let score = palette_score.max(sem_score);
    (
        changes,
        CategoryResult {
            category: DriftCategory::Color,
            score,
            changed,
            added,
            removed,
        },
    )
}

/* ------------------------------- typography -------------------------------- */

fn norm_family(f: Option<&Value>) -> String {
    let text = match f {
        None | Some(Value::Null) => String::new(),
        f => js_string(f),
    };
    let first = js_trim(text.split(',').next().unwrap_or(""));
    let first = first.strip_prefix(['"', '\'']).unwrap_or(first);
    let first = first.strip_suffix(['"', '\'']).unwrap_or(first);
    first.to_lowercase()
}

fn font_size(s: &Value) -> f64 {
    parse_float(&js_string(s.get("size"))).unwrap_or(f64::NAN)
}

fn field_diffs(b: &Value, c: &Value, cfg: &DriftConfig) -> u32 {
    let mut d = 0;
    if norm_family(b.get("family")) != norm_family(c.get("family")) {
        d += 1;
    }
    if pct_change(font_size(b), font_size(c)) > cfg.dim_pct {
        d += 1;
    }
    if js_string(b.get("weight")) != js_string(c.get("weight")) {
        d += 1;
    }
    d
}

// Typography severities. A single confirmed in-place family change must flag
// drift, and mass deletion must too; one removed style must not, and no single
// change may read as the whole type system being replaced.
const TYPO_FAMILY_PENALTY: f64 = 1.0;
const TYPO_REMOVED_PENALTY: f64 = 1.0;
const TYPO_REMOVED_PEAK: f64 = 0.6;
const TYPO_ADDED_PENALTY: f64 = 0.5;
const TYPO_PEAK_DAMP: f64 = 0.5;

/// Severity of one style's change, scaled by magnitude (0..1).
fn field_penalty(b: &Value, c: &Value, cfg: &DriftConfig) -> f64 {
    let mut p = 0.0;
    if norm_family(b.get("family")) != norm_family(c.get("family")) {
        p += TYPO_FAMILY_PENALTY;
    }
    if js_string(b.get("weight")) != js_string(c.get("weight")) {
        p += 0.5;
    }
    let size_pct = pct_change(font_size(b), font_size(c));
    if size_pct > cfg.dim_pct {
        p += clamp01(size_pct / cfg.dim_shift_pct);
    }
    clamp01(p)
}

fn style_key(s: &Value) -> String {
    let text = match s.get("context") {
        None | Some(Value::Null) => String::new(),
        c => js_string(c),
    };
    js_trim(&text.to_lowercase()).to_string()
}

fn style_fmt(s: &Value) -> String {
    format!(
        "{} {}/{}",
        js_string(s.get("family")),
        js_string(s.get("size")),
        js_string(s.get("weight"))
    )
}

fn compare_typography(base: &[Value], cand: &[Value], cfg: &DriftConfig) -> Compared {
    let mut changes = vec![];
    // Bucket candidates by context (first-seen order) so duplicate/empty contexts do not collapse.
    let mut order: Vec<Vec<&Value>> = vec![];
    let mut index: HashMap<String, usize> = HashMap::new();
    for c in cand {
        let slot = *index.entry(style_key(c)).or_insert_with(|| {
            order.push(vec![]);
            order.len() - 1
        });
        order[slot].push(c);
    }
    let (mut penalty, mut peak) = (0.0_f64, 0.0_f64);
    let (mut changed, mut removed, mut added) = (0, 0, 0);

    for b in base {
        let bucket = index
            .get(&style_key(b))
            .map(|&i| &mut order[i])
            .filter(|v| !v.is_empty());
        let label = js_string(b.get("context"));
        let Some(bucket) = bucket else {
            changes.push(change(
                DriftCategory::Typography,
                DriftKind::Removed,
                &label,
                Some(&style_fmt(b)),
                None,
                None,
            ));
            penalty += TYPO_REMOVED_PENALTY;
            peak = peak.max(TYPO_REMOVED_PEAK);
            removed += 1;
            continue;
        };
        // Within the same context, consume the nearest candidate by field diffs.
        let (mut bi, mut bd) = (0, u32::MAX);
        for (i, c) in bucket.iter().enumerate() {
            let d = field_diffs(b, c, cfg);
            if d < bd {
                bd = d;
                bi = i;
            }
        }
        let c = bucket.remove(bi);
        if bd > 0 {
            let sev = field_penalty(b, c, cfg);
            changes.push(change(
                DriftCategory::Typography,
                DriftKind::Changed,
                &label,
                Some(&style_fmt(b)),
                Some(&style_fmt(c)),
                None,
            ));
            penalty += sev;
            peak = peak.max(sev);
            changed += 1;
        }
    }
    for c in order.iter().flatten() {
        let label = js_string(c.get("context"));
        changes.push(change(
            DriftCategory::Typography,
            DriftKind::Added,
            &label,
            None,
            Some(&style_fmt(c)),
            None,
        ));
        penalty += TYPO_ADDED_PENALTY;
        peak = peak.max(TYPO_ADDED_PENALTY);
        added += 1;
    }
    // The damped peak keeps one large regression visible among many unchanged
    // styles without letting it max the category.
    let score = category_score(penalty, base.len(), cand.len()).max(peak * TYPO_PEAK_DAMP);
    (
        changes,
        CategoryResult {
            category: DriftCategory::Typography,
            score,
            changed,
            added,
            removed,
        },
    )
}

/* ------------------------------- dimensions -------------------------------- */

fn compare_dimensions(
    category: DriftCategory,
    base: &[String],
    cand: &[String],
    cfg: &DriftConfig,
) -> Compared {
    let mut changes = vec![];
    let cand_vals: Vec<(&str, f64)> = cand
        .iter()
        .filter_map(|v| {
            parse_float(v)
                .filter(|n| n.is_finite())
                .map(|n| (v.as_str(), n))
        })
        .collect();
    let mut used = HashSet::new();
    let mut penalty = 0.0;
    let (mut changed, mut removed, mut added) = (0, 0, 0);
    let mut base_count = 0;

    for raw in base {
        let Some(num) = parse_float(raw).filter(|n| n.is_finite()) else {
            continue;
        };
        base_count += 1;
        let mut best_idx = None;
        let mut best_pct = f64::INFINITY;
        for (i, (_, n)) in cand_vals.iter().enumerate() {
            if used.contains(&i) {
                continue;
            }
            let p = pct_change(num, *n);
            if p < best_pct {
                best_pct = p;
                best_idx = Some(i);
            }
        }
        match best_idx {
            Some(i) if best_pct <= cfg.dim_pct => {
                used.insert(i);
            }
            Some(i) if best_pct <= cfg.dim_shift_pct => {
                used.insert(i);
                changes.push(change(
                    category,
                    DriftKind::Changed,
                    raw,
                    Some(raw.as_str()),
                    Some(cand_vals[i].0),
                    Some(round1(best_pct)),
                ));
                penalty += clamp01(best_pct / cfg.dim_shift_pct);
                changed += 1;
            }
            _ => {
                changes.push(change(
                    category,
                    DriftKind::Removed,
                    raw,
                    Some(raw.as_str()),
                    None,
                    None,
                ));
                penalty += 1.0;
                removed += 1;
            }
        }
    }
    for (i, (raw, _)) in cand_vals.iter().enumerate() {
        if used.contains(&i) {
            continue;
        }
        changes.push(change(
            category,
            DriftKind::Added,
            raw,
            None,
            Some(raw),
            None,
        ));
        penalty += 0.5;
        added += 1;
    }
    let score = category_score(penalty, base_count, cand_vals.len());
    (
        changes,
        CategoryResult {
            category,
            score,
            changed,
            added,
            removed,
        },
    )
}

/* --------------------------------- shadows --------------------------------- */

fn shadow_norm(s: &str) -> String {
    s.split(is_js_ws)
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn compare_shadows(base: &[String], cand: &[String]) -> Compared {
    let mut changes = vec![];
    let cand_set: HashSet<String> = cand.iter().map(|s| shadow_norm(s)).collect();
    let base_set: HashSet<String> = base.iter().map(|s| shadow_norm(s)).collect();
    let (mut penalty, mut removed, mut added) = (0.0, 0, 0);
    for b in base {
        if !cand_set.contains(&shadow_norm(b)) {
            changes.push(change(
                DriftCategory::Shadow,
                DriftKind::Removed,
                b,
                Some(b.as_str()),
                None,
                None,
            ));
            penalty += 1.0;
            removed += 1;
        }
    }
    for c in cand {
        if !base_set.contains(&shadow_norm(c)) {
            changes.push(change(
                DriftCategory::Shadow,
                DriftKind::Added,
                c,
                None,
                Some(c.as_str()),
                None,
            ));
            penalty += 0.5;
            added += 1;
        }
    }
    let score = category_score(penalty, base.len(), cand.len());
    (
        changes,
        CategoryResult {
            category: DriftCategory::Shadow,
            score,
            changed: 0,
            added,
            removed,
        },
    )
}

/* ---------------------------------- logo ----------------------------------- */

/// A logo's identity at each tier, strongest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogoIdentity {
    pub markup: Option<String>,
    pub bytes: Option<String>,
    pub url: Option<String>,
}

/// An image optimizer rewrites these on every deploy while serving the same mark.
const VOLATILE_LOGO_PARAMS: [&str; 5] = ["w", "q", "dpl", "dpr", "s"];

/// `origin + pathname + search` after deleting the volatile query parameters.
/// The query is re-serialized as form-urlencoded exactly as `URLSearchParams.delete`
/// does, even when nothing was deleted.
fn normalized_logo_url(raw: &str) -> String {
    let Ok(u) = Url::parse(raw) else {
        return raw.to_string();
    };
    let pairs: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| !VOLATILE_LOGO_PARAMS.contains(&k.as_ref()))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let search = if pairs.is_empty() {
        String::new()
    } else {
        format!(
            "?{}",
            url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&pairs)
                .finish()
        )
    };
    format!("{}{}{}", u.origin().ascii_serialization(), u.path(), search)
}

pub fn logo_identity_value(e: &Value) -> Option<LogoIdentity> {
    let logo = e.get("logo").filter(|l| js_truthy(Some(l)))?;
    let id = LogoIdentity {
        markup: truthy_str(logo.get("markup")).map(str::to_string),
        bytes: truthy_str(logo.get("dataUri")).map(str::to_string),
        url: truthy_str(logo.get("url")).map(normalized_logo_url),
    };
    (id != LogoIdentity::default()).then_some(id)
}

pub fn logo_identity(e: &BrandingResult) -> Option<LogoIdentity> {
    logo_identity_value(&to_value(e))
}

/// `None` when the two snapshots share no tier: they describe the logo
/// differently, which is not evidence that the mark changed.
fn same_logo(base: &LogoIdentity, cand: &LogoIdentity) -> Option<bool> {
    [
        (&base.markup, &cand.markup),
        (&base.bytes, &cand.bytes),
        (&base.url, &cand.url),
    ]
    .into_iter()
    .find_map(|(b, c)| Some(b.as_ref()? == c.as_ref()?))
}

fn logo_short(id: &LogoIdentity) -> String {
    let v = id
        .url
        .as_ref()
        .or(id.bytes.as_ref())
        .or(id.markup.as_ref())
        .map_or("", String::as_str);
    let units: Vec<u16> = v.encode_utf16().collect();
    if units.len() > 60 {
        format!("{}…", String::from_utf16_lossy(&units[..57]))
    } else {
        v.to_string()
    }
}

fn compare_logo(base: Option<&LogoIdentity>, cand: Option<&LogoIdentity>) -> Compared {
    let result = |score, changed, added, removed| CategoryResult {
        category: DriftCategory::Logo,
        score,
        changed,
        added,
        removed,
    };
    match (base, cand) {
        (Some(b), None) => (
            vec![change(
                DriftCategory::Logo,
                DriftKind::Removed,
                "logo",
                Some(&logo_short(b)),
                None,
                None,
            )],
            result(1.0, 0, 0, 1),
        ),
        (None, Some(c)) => (
            vec![change(
                DriftCategory::Logo,
                DriftKind::Added,
                "logo",
                None,
                Some(&logo_short(c)),
                None,
            )],
            result(0.5, 0, 1, 0),
        ),
        (Some(b), Some(c)) if same_logo(b, c) == Some(false) => (
            vec![change(
                DriftCategory::Logo,
                DriftKind::Changed,
                "logo",
                Some(&logo_short(b)),
                Some(&logo_short(c)),
                None,
            )],
            result(1.0, 1, 0, 0),
        ),
        _ => (vec![], empty_result(DriftCategory::Logo)),
    }
}

/* ----------------------------------- tech ---------------------------------- */

type TechEntries = Vec<(String, Option<String>)>;

fn tech_set(entries: &mut TechEntries, name: String, version: Option<String>) {
    match entries.iter_mut().find(|(n, _)| *n == name) {
        Some(slot) => slot.1 = version,
        None => entries.push((name, version)),
    }
}

fn tech_entries(e: &Value) -> TechEntries {
    let mut out = vec![];
    let version = |v: &Value| truthy_str(v.get("version")).map(str::to_string);
    for f in js_array(e.get("frameworks")) {
        if f.get("confidence").and_then(Value::as_str) == Some("high") {
            tech_set(&mut out, js_string(f.get("name")), version(f));
        }
    }
    for i in js_array(e.get("iconSystem")) {
        if i.get("name").and_then(Value::as_str) != Some("SVG Icons") {
            tech_set(&mut out, js_string(i.get("name")), version(i));
        }
    }
    out
}

fn meta_field<'a>(e: &'a Value, key: &str) -> Option<&'a Value> {
    e.get("meta").and_then(|m| m.get(key))
}

fn states_tech(e: &Value) -> bool {
    let text = match meta_field(e, "schemaVersion") {
        None | Some(Value::Null) => String::new(),
        v => js_string(v),
    };
    let mut parts = text.split('.').map(str_to_number);
    let major = parts.next().unwrap_or(f64::NAN);
    let minor = parts.next().unwrap_or(f64::NAN);
    major > 1.0 || (major == 1.0 && minor >= 18.0)
}

fn major_of(version: &str) -> Option<&str> {
    static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new("[0-9]+").expect("constant"));
    DIGITS.find(version).map(|m| m.as_str())
}

fn compare_tech(baseline: &Value, candidate: &Value) -> Compared {
    let mut changes = vec![];
    let mut result = empty_result(DriftCategory::Tech);
    let same_rules =
        meta_field(baseline, "designflareVersion") == meta_field(candidate, "designflareVersion");
    if !same_rules || !states_tech(baseline) || !states_tech(candidate) {
        return (changes, result);
    }
    let (base, cand) = (tech_entries(baseline), tech_entries(candidate));
    let find = |list: &TechEntries, name: &str| {
        list.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone())
    };
    let mut penalty = 0.0;
    for (name, before) in &base {
        let Some(after) = find(&cand, name) else {
            changes.push(change(
                DriftCategory::Tech,
                DriftKind::Removed,
                name,
                before.as_deref(),
                None,
                None,
            ));
            result.removed += 1;
            penalty += 1.0;
            continue;
        };
        let (Some(before), Some(after)) = (before, after) else {
            continue;
        };
        if *before == after {
            continue;
        }
        changes.push(change(
            DriftCategory::Tech,
            DriftKind::Changed,
            name,
            Some(before.as_str()),
            Some(&after),
            None,
        ));
        result.changed += 1;
        if major_of(before) != major_of(&after) {
            penalty += 1.0;
        }
    }
    for (name, after) in &cand {
        if find(&base, name).is_some() {
            continue;
        }
        changes.push(change(
            DriftCategory::Tech,
            DriftKind::Added,
            name,
            None,
            after.as_deref(),
            None,
        ));
        result.added += 1;
        penalty += 0.5;
    }
    result.score = clamp01(penalty / base.len().max(1) as f64);
    (changes, result)
}

/* ---------------------------------- entry ---------------------------------- */

/// Palette entries with usage count, plus a brand role when the color matches a
/// semantic role (the palette itself carries no role).
fn palette_entries(e: &Value) -> Vec<ColorEntry> {
    let colors = e.get("colors");
    let mut role_by_rgb: HashMap<String, &str> = HashMap::new();
    for (role, value) in semantic_map(colors.and_then(|c| c.get("semantic"))) {
        // Notations parse_color cannot read (oklch, lch) fall back to the spec parser.
        let text = js_string(Some(value));
        if let Some(rgb) = parse_color(&text).or_else(|| rgb_from_css(&text)) {
            role_by_rgb.insert(format!("{},{},{}", rgb[0], rgb[1], rgb[2]), role);
        }
    }
    js_array(colors.and_then(|c| c.get("palette")))
        .iter()
        .filter_map(|c| {
            let hex = truthy_str(c.get("normalized")).or_else(|| truthy_str(c.get("color")))?;
            let role = parse_color(hex)
                .and_then(|rgb| role_by_rgb.get(&format!("{},{},{}", rgb[0], rgb[1], rgb[2])))
                .map(|r| (*r).to_string());
            Some(ColorEntry {
                hex: hex.to_string(),
                count: count_or_one(c.get("count")),
                role,
            })
        })
        .collect()
}

/// Negative or pill-style (9999px) values are not part of a scale.
fn is_realistic_dimension(v: &str) -> bool {
    parse_float(v).is_some_and(|n| n.is_finite() && (0.0..=500.0).contains(&n))
}

/// oklab/oklch/color() shadows are not handled by the string compare: drop them.
fn is_supported_shadow(s: &str) -> bool {
    !s.is_empty() && !s.contains("oklab(") && !s.contains("oklch(") && !s.contains("color(")
}

/// Low-confidence tokens surface inconsistently between two extractions of the same design.
fn not_low_confidence(t: &Value) -> bool {
    t.get("confidence").and_then(Value::as_str) != Some("low")
}

// Shared with CI's evidence guard: filtered-out tokens cannot establish that
// the scorer actually compared an observed scale or shadow.
pub fn eligible_spacing(e: &Value) -> Vec<String> {
    js_array(e.get("spacing").and_then(|s| s.get("commonValues")))
        .iter()
        .map(|s| js_string(s.get("px")))
        .filter(|v| is_realistic_dimension(v))
        .collect()
}

pub fn eligible_radii(e: &Value) -> Vec<String> {
    js_array(e.get("borderRadius").and_then(|s| s.get("values")))
        .iter()
        .filter(|t| not_low_confidence(t))
        .map(|r| js_string(r.get("value")))
        .filter(|v| is_realistic_dimension(v))
        .collect()
}

pub fn eligible_shadows(e: &Value) -> Vec<String> {
    js_array(e.get("shadows"))
        .iter()
        .filter(|t| not_low_confidence(t))
        .filter_map(|s| s.get("shadow")?.as_str())
        .filter(|s| is_supported_shadow(s))
        .map(str::to_string)
        .collect()
}

fn viewport_px(v: Option<&Value>) -> Option<f64> {
    let n = js_to_number(v);
    (n.is_finite() && n > 0.0).then_some(n)
}

/// Layout-dependent tokens vary by viewport width. Old snapshots lack
/// `meta.viewport`; only warn when both sides carry two real widths.
fn viewport_warning(baseline: &Value, candidate: &Value) -> Option<String> {
    let (b, c) = (
        meta_field(baseline, "viewport"),
        meta_field(candidate, "viewport"),
    );
    if !js_truthy(b) || !js_truthy(c) {
        return None;
    }
    let (b, c) = (b?, c?);
    let (bw, cw) = (viewport_px(b.get("width"))?, viewport_px(c.get("width"))?);
    if bw == cw {
        return None;
    }
    let dim = |v: &Value, w: f64| {
        format!(
            "{}x{}",
            js_num(w),
            viewport_px(v.get("height")).map_or("?".into(), js_num)
        )
    };
    Some(format!(
        "baseline extracted at {}, candidate at {} — layout-dependent changes below may be viewport-induced, not design drift. Re-extract both at the same width (--screen-size).",
        dim(b, bw),
        dim(c, cw)
    ))
}

fn page_key(u: &Url) -> String {
    let host = u.host_str().unwrap_or("");
    let host = host.strip_prefix("www.").unwrap_or(host);
    let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
    format!("{host}{port}{}", u.path().trim_end_matches('/'))
}

/// Both extracts must come from the same page after redirects.
fn page_mismatch_warning(baseline: &Value, candidate: &Value) -> Option<String> {
    let b = Url::parse(&js_string(baseline.get("url"))).ok()?;
    let c = Url::parse(&js_string(candidate.get("url"))).ok()?;
    if page_key(&b) == page_key(&c) {
        return None;
    }
    Some(format!(
        "baseline was extracted from {}, candidate from {} — different pages after redirects, the diff compares two different surfaces.",
        b.as_str(),
        c.as_str()
    ))
}

/// `--dark-mode` and `--mobile` merge extra passes into the palette.
fn flag_mismatch_warnings(baseline: &Value, candidate: &Value) -> Vec<String> {
    let flag = |e: &Value, name: &str| js_truthy(meta_field(e, "flags").and_then(|f| f.get(name)));
    [("darkMode", "--dark-mode"), ("mobile", "--mobile")]
        .into_iter()
        .filter_map(|(key, name)| {
            let (b, c) = (flag(baseline, key), flag(candidate, key));
            (b != c).then(|| {
                format!(
                    "{name} was on for the {} only — palette drift may be flag-induced, not design drift. Re-extract with matching flags.",
                    if b { "baseline" } else { "candidate" }
                )
            })
        })
        .collect()
}

const CONTEXT_DIALS: [&str; 7] = [
    "deviceScaleFactor",
    "isMobile",
    "hasTouch",
    "colorScheme",
    "reducedMotion",
    "forcedColors",
    "locale",
];

/// Two contexts that differ in a rendering dial are two measurements, not a before and an after.
fn context_mismatch_warning(baseline: &Value, candidate: &Value) -> Option<String> {
    let (b, c) = (
        meta_field(baseline, "context"),
        meta_field(candidate, "context"),
    );
    if !js_truthy(b) || !js_truthy(c) {
        return None;
    }
    let (b, c) = (b?, c?);
    let moved: Vec<String> = CONTEXT_DIALS
        .iter()
        .filter_map(|d| {
            let (x, y) = (js_string(b.get(*d)), js_string(c.get(*d)));
            (x != y).then(|| format!("{d} {x} -> {y}"))
        })
        .collect();
    if moved.is_empty() {
        return None;
    }
    Some(format!(
        "baseline and candidate were measured under different browser contexts ({}) — the diff compares two renderings, not one design over time. Re-extract both under the same context.",
        moved.join(", ")
    ))
}

/// A snapshot taken before web fonts finished loading carries fallback families.
fn fonts_warning(baseline: &Value, candidate: &Value) -> Option<String> {
    let not_ready = |e: &Value| meta_field(e, "fontsReady") == Some(&Value::Bool(false));
    let sides: Vec<&str> = [("baseline", baseline), ("candidate", candidate)]
        .into_iter()
        .filter(|(_, e)| not_ready(e))
        .map(|(n, _)| n)
        .collect();
    if sides.is_empty() {
        return None;
    }
    let mut pending: Vec<&Value> = vec![];
    for e in [baseline, candidate] {
        for p in js_array(meta_field(e, "pendingFonts")) {
            if !pending.contains(&p) {
                pending.push(p);
            }
        }
    }
    let detail = if pending.is_empty() {
        String::new()
    } else {
        let names: Vec<String> = pending
            .iter()
            .map(|p| {
                if p.is_null() {
                    String::new()
                } else {
                    js_string(Some(p))
                }
            })
            .collect();
        format!(" (pending: {})", names.join(", "))
    };
    Some(format!(
        "web fonts had not finished loading in the {} extraction{detail} — typography family changes may be fallback fonts, not design drift.",
        sides.join(" and ")
    ))
}

/// Extractor stages mapped to the drift category they invalidate. Every pass that
/// merges colors into the palette degrades color when it fails.
fn stage_category(stage: &str) -> Option<DriftCategory> {
    Some(match stage {
        "colors" | "dark-mode" | "mobile" | "reveal" | "hover-focus" | "gradient-colors"
        | "svg-logo-colors" | "manifest" => DriftCategory::Color,
        "typography" => DriftCategory::Typography,
        "spacing" => DriftCategory::Spacing,
        "borderRadius" => DriftCategory::Radius,
        "shadows" => DriftCategory::Shadow,
        "logo" => DriftCategory::Logo,
        "frameworks" | "iconSystem" => DriftCategory::Tech,
        _ => return None,
    })
}

fn degraded_categories(e: &Value) -> HashSet<DriftCategory> {
    let errors = js_array(meta_field(e, "errors"))
        .iter()
        .filter_map(|x| x.get("stage")?.as_str());
    let degraded = js_array(meta_field(e, "degraded"))
        .iter()
        .filter_map(Value::as_str);
    errors.chain(degraded).filter_map(stage_category).collect()
}

struct Part {
    changes: Vec<DriftChange>,
    result: CategoryResult,
    weight: f64,
    comparable: bool,
}

fn to_value(e: &BrandingResult) -> Value {
    serde_json::to_value(e).unwrap_or(Value::Null)
}

/// Compare a baseline and a candidate extraction.
pub fn compute_drift(
    baseline: &BrandingResult,
    candidate: &BrandingResult,
    config: &DriftConfigOverride,
) -> DriftReport {
    compute_drift_value(&to_value(baseline), &to_value(candidate), config)
}

/// The engine over raw JSON, for persisted blobs that may not fit the typed model.
pub fn compute_drift_value(
    baseline: &Value,
    candidate: &Value,
    config: &DriftConfigOverride,
) -> DriftReport {
    let cfg = DriftConfig::default().with(config);
    let (bc, cc) = (baseline.get("colors"), candidate.get("colors"));
    let (base_palette, cand_palette) = (palette_entries(baseline), palette_entries(candidate));
    let typo = |e: &'_ Value| js_array(e.get("typography").and_then(|t| t.get("styles"))).to_vec();
    let (base_typo, cand_typo) = (typo(baseline), typo(candidate));
    // Filter before the comparable check: a list of only unparseable entries
    // means "nothing to compare", not a guaranteed-zero category.
    let (base_spacing, cand_spacing) = (eligible_spacing(baseline), eligible_spacing(candidate));
    let (base_radius, cand_radius) = (eligible_radii(baseline), eligible_radii(candidate));
    let (base_shadows, cand_shadows) = (eligible_shadows(baseline), eligible_shadows(candidate));
    let (base_logo, cand_logo) = (
        logo_identity_value(baseline),
        logo_identity_value(candidate),
    );

    // A category empty on BOTH sides carries no information.
    let comparable = |b: usize, c: usize| b + c > 0;
    let sem_keys = |v: Option<&Value>| semantic_map(v.and_then(|c| c.get("semantic"))).len();
    let w = &cfg.weights;
    let part = |(changes, result): Compared, weight, comparable| Part {
        changes,
        result,
        weight,
        comparable,
    };
    let parts = vec![
        part(
            compare_colors(
                &base_palette,
                &cand_palette,
                &cfg,
                (
                    bc.and_then(|c| c.get("semantic")),
                    cc.and_then(|c| c.get("semantic")),
                ),
            ),
            w.color,
            // A page with no palette but a detected semantic map still has colour to compare.
            comparable(base_palette.len(), cand_palette.len())
                || comparable(sem_keys(bc), sem_keys(cc)),
        ),
        part(
            compare_typography(&base_typo, &cand_typo, &cfg),
            w.typography,
            comparable(base_typo.len(), cand_typo.len()),
        ),
        part(
            compare_dimensions(DriftCategory::Spacing, &base_spacing, &cand_spacing, &cfg),
            w.spacing,
            comparable(base_spacing.len(), cand_spacing.len()),
        ),
        part(
            compare_dimensions(DriftCategory::Radius, &base_radius, &cand_radius, &cfg),
            w.radius,
            comparable(base_radius.len(), cand_radius.len()),
        ),
        part(
            compare_shadows(&base_shadows, &cand_shadows),
            w.shadow,
            comparable(base_shadows.len(), cand_shadows.len()),
        ),
        part(
            compare_logo(base_logo.as_ref(), cand_logo.as_ref()),
            w.logo,
            base_logo.is_some() || cand_logo.is_some(),
        ),
        part(compare_tech(baseline, candidate), w.tech, false),
    ];

    let mut warnings: Vec<String> = [
        viewport_warning(baseline, candidate),
        page_mismatch_warning(baseline, candidate),
    ]
    .into_iter()
    .flatten()
    .chain(flag_mismatch_warnings(baseline, candidate))
    .chain(context_mismatch_warning(baseline, candidate))
    .chain(fonts_warning(baseline, candidate))
    .collect();

    let (base_degraded, cand_degraded) = (
        degraded_categories(baseline),
        degraded_categories(candidate),
    );
    // Weighted average over categories that actually have something to compare.
    let (mut weighted, mut total_w) = (0.0, 0.0);
    let mut categories = vec![];
    let mut changes = vec![];
    for p in parts {
        let cat = p.result.category;
        let sides: Vec<&str> = [
            (base_degraded.contains(&cat), "baseline"),
            (cand_degraded.contains(&cat), "candidate"),
        ]
        .into_iter()
        .filter_map(|(hit, name)| hit.then_some(name))
        .collect();
        if !sides.is_empty() {
            // A degraded category failed extraction, the brand did not change: its
            // phantom tokens must not enter the score, changes, summary or annotations.
            categories.push(empty_result(cat));
            warnings.push(format!(
                "{} extraction was degraded in the {} — category excluded from the drift score.",
                cat.as_str(),
                sides.join(" and ")
            ));
            continue;
        }
        if p.comparable {
            weighted += p.result.score * p.weight;
            total_w += p.weight;
        }
        categories.push(p.result);
        changes.extend(p.changes);
    }

    // Degradation can exclude every comparable category: the 0 is then by
    // construction, not by evidence.
    let inconclusive = total_w == 0.0 && (!base_degraded.is_empty() || !cand_degraded.is_empty());
    if inconclusive {
        warnings.push(
            "no category could be scored: every comparable category was degraded — this compare is inconclusive, not stable. Re-extract and retry."
                .into(),
        );
    }

    let tech_score = categories
        .iter()
        .find(|c| c.category == DriftCategory::Tech)
        .map_or(0.0, |c| c.score);
    let tokens = if total_w > 0.0 {
        weighted / total_w
    } else {
        0.0
    };
    let with_tech = if tech_score > 0.0 {
        (weighted + tech_score * w.tech) / (total_w + w.tech)
    } else {
        0.0
    };
    let score = js_round(tokens.max(with_tech) * 100.0);
    let mut summary = DriftSummary::default();
    for c in &changes {
        match c.kind {
            DriftKind::Changed => summary.changed += 1,
            DriftKind::Added => summary.added += 1,
            DriftKind::Removed => summary.removed += 1,
        }
    }
    DriftReport {
        score,
        status: if score > cfg.fail_threshold {
            DriftStatus::Drift
        } else {
            DriftStatus::Stable
        },
        threshold: cfg.fail_threshold,
        summary,
        categories,
        changes,
        warnings: (!warnings.is_empty()).then_some(warnings),
        inconclusive,
    }
}
