//! DTCG 2025.10 validator (port of `lib/dtcg/validate.ts`).
//!
//! Operates on `serde_json::Value`. Object members are visited the way JavaScript
//! enumerates them (integer-like keys ascending, then the map's own order); without
//! serde_json's `preserve_order` feature that order is sorted, so only the order of
//! reported messages can differ from the reference, never their content.
use designflare_tokens::drift::{js_num, js_string, js_to_number, js_trim, js_truthy};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

const VALID_TOKEN_TYPES: [&str; 13] = [
    "color",
    "dimension",
    "fontFamily",
    "fontWeight",
    "duration",
    "cubicBezier",
    "number",
    "strokeStyle",
    "border",
    "transition",
    "shadow",
    "gradient",
    "typography",
];

const FONT_WEIGHT_ALIASES: [(&str, u32); 18] = [
    ("thin", 100),
    ("hairline", 100),
    ("extra-light", 200),
    ("ultra-light", 200),
    ("light", 300),
    ("normal", 400),
    ("regular", 400),
    ("book", 400),
    ("medium", 500),
    ("semi-bold", 600),
    ("demi-bold", 600),
    ("bold", 700),
    ("extra-bold", 800),
    ("ultra-bold", 800),
    ("black", 900),
    ("heavy", 900),
    ("extra-black", 950),
    ("ultra-black", 950),
];

const STROKE_STYLE_VALUES: [&str; 8] = [
    "solid", "dashed", "dotted", "double", "groove", "ridge", "outset", "inset",
];

const RESERVED_DOLLAR_KEYS: [&str; 8] = [
    "$value",
    "$type",
    "$description",
    "$extensions",
    "$deprecated",
    "$extends",
    "$ref",
    "$schema",
];

const INF: f64 = f64::INFINITY;
const UNIT: [(f64, f64); 3] = [(0.0, 1.0); 3];
const FREE: [(f64, f64); 3] = [(-INF, INF); 3];

/// Colour spaces in the reference's enumeration order, each with its component ranges.
const COLOR_SPACES: [(&str, [(f64, f64); 3]); 14] = [
    ("srgb", UNIT),
    ("srgb-linear", UNIT),
    ("hsl", [(0.0, 360.0), (0.0, 100.0), (0.0, 100.0)]),
    ("hwb", [(0.0, 360.0), (0.0, 100.0), (0.0, 100.0)]),
    ("lab", [(0.0, 100.0), (-INF, INF), (-INF, INF)]),
    ("lch", [(0.0, 100.0), (0.0, INF), (0.0, 360.0)]),
    ("oklab", [(0.0, 1.0), (-INF, INF), (-INF, INF)]),
    ("oklch", [(0.0, 1.0), (0.0, INF), (0.0, 360.0)]),
    ("display-p3", UNIT),
    ("a98-rgb", UNIT),
    ("prophoto-rgb", UNIT),
    ("rec2020", UNIT),
    ("xyz-d65", FREE),
    ("xyz-d50", FREE),
];

/// Property names every plain JS object inherits: `COLOR_SPACES[name]` is truthy for these.
const OBJECT_PROTOTYPE_KEYS: [&str; 12] = [
    "constructor",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "toString",
    "valueOf",
    "__proto__",
    "__defineGetter__",
    "__defineSetter__",
    "__lookupGetter__",
    "__lookupSetter__",
];

static REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\{[^\n\r\u{2028}\u{2029}]+\}$").expect("constant"));
static BAD_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[{}."]"#).expect("constant"));
static HEX6: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#[0-9a-fA-F]{6}$").expect("constant"));

/// Outcome of a validation run (the reference's `{ valid, errors, warnings, ... }`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationResult {
    pub valid: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    /// Absent when validation stopped before the document was walked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_count: Option<usize>,
    /// `"resolver"` for a Resolver Module document.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_count: Option<usize>,
}

impl ValidationResult {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            valid: false,
            errors: vec![message.into()],
            warnings: vec![],
            token_count: None,
            document_type: None,
            resolution_count: None,
        }
    }
}

/* ----------------------------- JS value helpers ---------------------------- */

fn is_object(v: &Value) -> bool {
    matches!(v, Value::Object(_) | Value::Array(_))
}

fn is_plain_object(v: &Value) -> bool {
    matches!(v, Value::Object(_))
}

/// `key in v` for the names this module tests (never array indices).
fn has(v: &Value, key: &str) -> bool {
    v.as_object().is_some_and(|o| o.contains_key(key))
}

fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.as_object().and_then(|o| o.get(key))
}

fn is_str(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::String(_)))
}

fn array_index(key: &str) -> Option<u32> {
    let canonical = key == "0" || key.starts_with(|c: char| ('1'..='9').contains(&c));
    if !canonical || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|&n| n != u32::MAX)
}

/// `Object.entries`: integer-like keys ascending first, then the remaining keys in map order.
fn entries(v: &Value) -> Vec<(String, &Value)> {
    match v {
        Value::Object(o) => {
            let mut all: Vec<(String, &Value)> = o.iter().map(|(k, v)| (k.clone(), v)).collect();
            all.sort_by_key(|(k, _)| array_index(k).map_or((1, 0), |n| (0, n)));
            all
        }
        Value::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        _ => vec![],
    }
}

fn keys(v: &Value) -> Vec<String> {
    entries(v).into_iter().map(|(k, _)| k).collect()
}

/// `Object.prototype.hasOwnProperty.call(node, key)` for objects and arrays.
fn has_own<'a>(node: &'a Value, key: &str) -> Option<&'a Value> {
    match node {
        Value::Object(o) => o.get(key),
        Value::Array(a) => array_index(key).and_then(|i| a.get(i as usize)),
        _ => None,
    }
}

fn is_reference(v: &Value) -> bool {
    v.as_str().is_some_and(|s| REFERENCE.is_match(s))
}

fn extract_reference_path(reference: &str) -> &str {
    let s = reference.strip_prefix('{').unwrap_or(reference);
    s.strip_suffix('}').unwrap_or(s)
}

/// `{ "$ref": "..." }`: the pointer string when `v` is a property-level JSON Pointer reference.
fn pointer_ref(v: Option<&Value>) -> Option<&str> {
    v.and_then(|v| get(v, "$ref")).and_then(Value::as_str)
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64()
}

fn is_number(v: &Value) -> bool {
    v.is_number()
}

/* ------------------------- registry and JSON pointers ---------------------- */

struct Entry {
    value: Value,
    ty: Value,
}

type Registry = HashMap<String, Entry>;

struct Ctx<'a> {
    root: &'a Value,
}

fn resolve_json_pointer(ctx: &Ctx, pointer: &Value) -> Result<Value, String> {
    let p = match pointer.as_str() {
        Some(p) if p.starts_with('#') => p,
        _ => {
            return Err(format!(
                "JSON Pointer \"{}\" must start with \"#\"",
                js_string(Some(pointer))
            ));
        }
    };
    let frag = &p[1..];
    if frag.is_empty() || frag == "/" {
        return Ok(ctx.root.clone());
    }
    if !frag.starts_with('/') {
        return Err(format!("JSON Pointer \"{p}\" must start with \"#/\""));
    }
    let mut current = ctx.root;
    for seg in frag.split('/').skip(1) {
        let seg = seg.replace("~1", "/").replace("~0", "~");
        match current {
            Value::Null => {
                return Err(format!(
                    "JSON Pointer \"{p}\" cannot be resolved (missing \"{seg}\")"
                ));
            }
            Value::Array(a) => {
                let idx = js_to_number(Some(&Value::String(seg.clone())));
                if !(idx.is_finite() && idx.fract() == 0.0 && idx >= 0.0 && idx < a.len() as f64) {
                    return Err(format!(
                        "JSON Pointer \"{p}\" has an invalid array index \"{seg}\""
                    ));
                }
                current = &a[idx as usize];
            }
            Value::Object(o) => match o.get(&seg) {
                Some(next) => current = next,
                None => {
                    return Err(format!(
                        "JSON Pointer \"{p}\" cannot be resolved (no \"{seg}\")"
                    ));
                }
            },
            _ => {
                return Err(format!(
                    "JSON Pointer \"{p}\" cannot descend into primitive at \"{seg}\""
                ));
            }
        }
    }
    Ok(current.clone())
}

/// Resolves a JSON Pointer and follows any further `$ref` / curly-brace references.
fn resolve_pointer_deep(
    ctx: &Ctx,
    pointer: &Value,
    registry: Option<&Registry>,
    visited: &mut Vec<Value>,
) -> Result<Value, String> {
    if visited.contains(pointer) {
        let chain: Vec<String> = visited.iter().map(|v| js_string(Some(v))).collect();
        return Err(format!(
            "Circular $ref detected: {} → {}",
            chain.join(" → "),
            js_string(Some(pointer))
        ));
    }
    visited.push(pointer.clone());
    let value = resolve_json_pointer(ctx, pointer)?;
    if let Some(next) = get(&value, "$ref").filter(|r| r.is_string()) {
        return resolve_pointer_deep(ctx, next, registry, visited);
    }
    if is_reference(&value)
        && let Some(registry) = registry
    {
        let path = extract_reference_path(value.as_str().unwrap_or_default());
        return resolve_reference(path, registry, &mut vec![]).map(|(v, _)| v);
    }
    Ok(value)
}

fn pointer_value(ctx: &Ctx, pointer: &str, registry: Option<&Registry>) -> Result<Value, String> {
    resolve_pointer_deep(ctx, &Value::String(pointer.into()), registry, &mut vec![])
}

fn resolve_reference(
    path: &str,
    registry: &Registry,
    visited: &mut Vec<String>,
) -> Result<(Value, Value), String> {
    if visited.iter().any(|v| v == path) {
        return Err(format!(
            "Circular reference detected: {} → {path}",
            visited.join(" → ")
        ));
    }
    let Some(token) = registry.get(path) else {
        return Err(format!(
            "Reference \"{{{path}}}\" points to non-existent token"
        ));
    };
    visited.push(path.to_string());
    if is_reference(&token.value) {
        let next = extract_reference_path(token.value.as_str().unwrap_or_default());
        return resolve_reference(next, registry, visited);
    }
    Ok((token.value.clone(), token.ty.clone()))
}

fn or_value(v: Option<&Value>, fallback: &Value) -> Value {
    match v {
        Some(v) if js_truthy(Some(v)) => v.clone(),
        _ => fallback.clone(),
    }
}

fn build_token_registry(
    ctx: &Ctx,
    obj: &Value,
    path: &str,
    registry: &mut Registry,
    parent_type: &Value,
) {
    for (key, value) in entries(obj) {
        if key.starts_with('$') && key != "$root" {
            continue;
        }
        let current = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        if !is_object(value) {
            continue;
        }
        if has(value, "$value") {
            registry.insert(
                current,
                Entry {
                    value: get(value, "$value").cloned().unwrap_or(Value::Null),
                    ty: or_value(get(value, "$type"), parent_type),
                },
            );
        } else if let Some(pointer) = get(value, "$ref").filter(|r| r.is_string()) {
            registry.insert(
                current,
                Entry {
                    value: resolve_json_pointer(ctx, pointer).unwrap_or(Value::Null),
                    ty: or_value(get(value, "$type"), parent_type),
                },
            );
        } else {
            let group_type = or_value(get(value, "$type"), parent_type);
            build_token_registry(ctx, value, &current, registry, &group_type);
        }
    }
}

/* ------------------------------ value validators --------------------------- */

fn validate_color_value(ctx: &Ctx, value: &Value, path: &str, errors: &mut Vec<String>) {
    match value {
        Value::String(_) => {
            if !is_reference(value) {
                errors.push(format!(
                    "Color at {path} must be an object with colorSpace and components, or a reference. Bare strings like \"#0066cc\" are not valid color values (Color Module §4.1)."
                ));
            }
        }
        Value::Object(_) | Value::Array(_) => {
            let space = get(value, "colorSpace");
            if !js_truthy(space) {
                errors.push(format!(
                    "Color object at {path} must have colorSpace property"
                ));
                return;
            }
            let space_key = js_string(space);
            let known = COLOR_SPACES.iter().find(|(name, _)| *name == space_key);
            if known.is_none() && !OBJECT_PROTOTYPE_KEYS.contains(&space_key.as_str()) {
                let supported: Vec<&str> = COLOR_SPACES.iter().map(|(n, _)| *n).collect();
                errors.push(format!(
                    "Color at {path} has unsupported colorSpace \"{space_key}\". Supported: {}",
                    supported.join(", ")
                ));
                return;
            }
            let Some(components) = get(value, "components").and_then(Value::as_array) else {
                errors.push(format!("Color object at {path} must have components array"));
                return;
            };
            if known.is_none() || components.len() != 3 {
                let expected = if known.is_some() { "3" } else { "undefined" };
                errors.push(format!(
                    "Color object at {path} must have components array with exactly {expected} values"
                ));
                return;
            }
            let ranges = known.map(|(_, r)| r).expect("checked above");
            let space_name = space.and_then(Value::as_str);
            for (idx, component) in components.iter().enumerate() {
                if let Some(pointer) = pointer_ref(Some(component)) {
                    match pointer_value(ctx, pointer, None) {
                        Err(e) => errors.push(format!("{e} at {path}.components[{idx}]")),
                        Ok(v) if v.as_str() != Some("none") && !is_number(&v) => errors.push(
                            format!(
                                "Color component reference at {path}.components[{idx}] must resolve to a number or \"none\""
                            ),
                        ),
                        Ok(_) => {}
                    }
                    continue;
                }
                if component.as_str() != Some("none") && !is_number(component) {
                    errors.push(format!(
                        "Color component at {path}.components[{idx}] must be a number or \"none\""
                    ));
                    continue;
                }
                let Some(n) = num(component) else { continue };
                let (min, max) = ranges[idx];
                let is_hue = matches!(
                    (space_name, idx),
                    (Some("hsl" | "hwb"), 0) | (Some("lch" | "oklch"), 2)
                );
                if is_hue {
                    if !(0.0..360.0).contains(&n) {
                        errors.push(format!(
                            "Color hue component at {path}.components[{idx}] must be >= 0 and < 360"
                        ));
                    }
                } else if min != -INF && max != INF {
                    if n < min || n > max {
                        errors.push(format!(
                            "Color component at {path}.components[{idx}] must be between {} and {}",
                            js_num(min),
                            js_num(max)
                        ));
                    }
                } else if min != -INF && max == INF && n < min {
                    errors.push(format!(
                        "Color component at {path}.components[{idx}] must be >= {}",
                        js_num(min)
                    ));
                }
            }
            if let Some(hex) = get(value, "hex") {
                match hex.as_str() {
                    None => errors.push(format!("Color hex property at {path} must be a string")),
                    Some(h) if !HEX6.is_match(h) => errors.push(format!(
                        "Color hex property at {path} must be 6-digit hex format (#rrggbb)"
                    )),
                    Some(_) => {}
                }
            }
            if let Some(alpha) = get(value, "alpha") {
                let out_of_range = |n: f64| !(0.0..=1.0).contains(&n);
                if let Some(pointer) = pointer_ref(Some(alpha)) {
                    match pointer_value(ctx, pointer, None) {
                        Err(e) => errors.push(format!("{e} at {path}.alpha")),
                        Ok(v) => match num(&v) {
                            None => errors.push(format!(
                                "Color alpha reference at {path}.alpha must resolve to a number"
                            )),
                            Some(n) if out_of_range(n) => errors.push(format!(
                                "Color alpha property at {path} must be between 0 and 1"
                            )),
                            Some(_) => {}
                        },
                    }
                } else {
                    match num(alpha) {
                        None => {
                            errors.push(format!("Color alpha property at {path} must be a number"))
                        }
                        Some(n) if out_of_range(n) => errors.push(format!(
                            "Color alpha property at {path} must be between 0 and 1"
                        )),
                        Some(_) => {}
                    }
                }
            }
        }
        _ => errors.push(format!("Color at {path} must be a string or object")),
    }
}

/// Shared by dimension and duration: `{ value, unit }` where `unit` is one of `units`.
fn validate_unit_value(
    ctx: &Ctx,
    value: &Value,
    path: &str,
    errors: &mut Vec<String>,
    kind: &str,
    units: [&str; 2],
) {
    let field = get(value, "value");
    if let Some(pointer) = pointer_ref(field) {
        match pointer_value(ctx, pointer, None) {
            Err(e) => errors.push(format!("{e} at {path}.value")),
            Ok(v) if !is_number(&v) => errors.push(format!(
                "{kind} value reference at {path}.value must resolve to a number"
            )),
            Ok(_) => {}
        }
    } else if !field.is_some_and(Value::is_number) {
        errors.push(format!(
            "{kind} object at {path} must have numeric value property"
        ));
    }
    let unit = get(value, "unit");
    let [a, b] = units;
    if let Some(pointer) = pointer_ref(unit) {
        match pointer_value(ctx, pointer, None) {
            Err(e) => errors.push(format!("{e} at {path}.unit")),
            Ok(v) if v.as_str() != Some(a) && v.as_str() != Some(b) => errors.push(format!(
                "{kind} unit reference at {path}.unit must resolve to \"{a}\" or \"{b}\""
            )),
            Ok(_) => {}
        }
    } else if unit.and_then(Value::as_str) != Some(a) && unit.and_then(Value::as_str) != Some(b) {
        errors.push(format!("{kind} unit at {path} must be \"{a}\" or \"{b}\""));
    }
}

fn validate_dimension_value(ctx: &Ctx, value: &Value, path: &str, errors: &mut Vec<String>) {
    if is_reference(value) {
        return;
    }
    if is_plain_object(value) {
        validate_unit_value(ctx, value, path, errors, "Dimension", ["px", "rem"]);
    } else {
        errors.push(format!(
            "Dimension at {path} must be an object {{ value, unit }} with unit \"px\" or \"rem\", or a reference. Bare numbers and strings like \"8px\" are not valid (§8.2)."
        ));
    }
}

fn validate_duration_value(ctx: &Ctx, value: &Value, path: &str, errors: &mut Vec<String>) {
    if is_reference(value) {
        return;
    }
    if is_plain_object(value) {
        validate_unit_value(ctx, value, path, errors, "Duration", ["ms", "s"]);
    } else {
        errors.push(format!(
            "Duration at {path} must be an object {{ value, unit }} with unit \"ms\" or \"s\", or a reference."
        ));
    }
}

fn validate_cubic_bezier_value(value: &Value, path: &str, errors: &mut Vec<String>) {
    let Some(points) = value.as_array().filter(|a| a.len() == 4) else {
        errors.push(format!(
            "cubicBezier at {path} must be an array of exactly 4 numbers"
        ));
        return;
    };
    for (idx, point) in points.iter().enumerate() {
        if !is_number(point) {
            errors.push(format!("cubicBezier at {path}[{idx}] must be a number"));
        }
    }
    for (idx, label) in [(0, "P1x"), (2, "P2x")] {
        if let Some(n) = num(&points[idx])
            && !(0.0..=1.0).contains(&n)
        {
            errors.push(format!(
                "cubicBezier at {path}[{idx}] ({label}) must be in range [0, 1]"
            ));
        }
    }
}

fn validate_stroke_style_value(ctx: &Ctx, value: &Value, path: &str, errors: &mut Vec<String>) {
    if is_reference(value) {
        return;
    }
    match value {
        Value::String(s) => {
            if !STROKE_STYLE_VALUES.contains(&s.as_str()) {
                errors.push(format!(
                    "strokeStyle at {path} must be one of: {}",
                    STROKE_STYLE_VALUES.join(", ")
                ));
            }
        }
        Value::Object(_) | Value::Array(_) => {
            let dash = get(value, "dashArray");
            if !js_truthy(dash) {
                errors.push(format!(
                    "strokeStyle object at {path} must have dashArray property"
                ));
            } else if let Some(Value::Array(items)) = dash {
                for (i, d) in items.iter().enumerate() {
                    validate_sub_value(
                        ctx,
                        d,
                        "dimension",
                        &format!("{path}.dashArray[{i}]"),
                        errors,
                    );
                }
            } else {
                errors.push(format!("strokeStyle dashArray at {path} must be an array"));
            }
            let cap = get(value, "lineCap");
            if !js_truthy(cap) {
                errors.push(format!(
                    "strokeStyle object at {path} must have lineCap property"
                ));
            } else if !matches!(
                cap.and_then(Value::as_str),
                Some("round" | "butt" | "square")
            ) {
                errors.push(format!(
                    "strokeStyle lineCap at {path} must be \"round\", \"butt\", or \"square\""
                ));
            }
        }
        _ => errors.push(format!("strokeStyle at {path} must be a string or object")),
    }
}

/// Validates the listed `(field, type)` members of an object-shaped composite, reporting
/// a missing field with `missing(field)`.
fn validate_fields(
    ctx: &Ctx,
    value: &Value,
    path: &str,
    errors: &mut Vec<String>,
    fields: &[(&str, &str)],
    missing: impl Fn(&str) -> String,
) {
    for (field, sub_type) in fields {
        match get(value, field) {
            Some(v) => validate_sub_value(ctx, v, sub_type, &format!("{path}.{field}"), errors),
            None => errors.push(missing(field)),
        }
    }
}

fn validate_border_value(ctx: &Ctx, value: &Value, path: &str, errors: &mut Vec<String>) {
    if is_reference(value) {
        return;
    }
    if !is_object(value) {
        errors.push(format!("Border at {path} must be an object"));
        return;
    }
    let fields = [
        ("color", "color"),
        ("width", "dimension"),
        ("style", "strokeStyle"),
    ];
    validate_fields(ctx, value, path, errors, &fields, |f| {
        format!("Border at {path} must have {f} property")
    });
}

fn validate_transition_value(ctx: &Ctx, value: &Value, path: &str, errors: &mut Vec<String>) {
    if is_reference(value) {
        return;
    }
    if !is_object(value) {
        errors.push(format!("Transition at {path} must be an object"));
        return;
    }
    let fields = [
        ("duration", "duration"),
        ("delay", "duration"),
        ("timingFunction", "cubicBezier"),
    ];
    validate_fields(ctx, value, path, errors, &fields, |f| {
        format!("Transition at {path} must have {f} property")
    });
}

fn validate_single_shadow(ctx: &Ctx, shadow: &Value, path: &str, errors: &mut Vec<String>) {
    if is_reference(shadow) {
        return;
    }
    if !is_object(shadow) {
        errors.push(format!("Shadow at {path} must be an object or a reference"));
        return;
    }
    let fields = [
        ("color", "color"),
        ("offsetX", "dimension"),
        ("offsetY", "dimension"),
        ("blur", "dimension"),
        ("spread", "dimension"),
    ];
    validate_fields(ctx, shadow, path, errors, &fields, |f| {
        format!("Shadow at {path} is missing required field: {f}")
    });
    if get(shadow, "inset").is_some_and(|v| !v.is_boolean()) {
        errors.push(format!("Shadow inset property at {path} must be a boolean"));
    }
}

fn validate_shadow_value(ctx: &Ctx, value: &Value, path: &str, errors: &mut Vec<String>) {
    if is_reference(value) {
        return;
    }
    match value {
        Value::Array(layers) => {
            for (idx, shadow) in layers.iter().enumerate() {
                validate_single_shadow(ctx, shadow, &format!("{path}[{idx}]"), errors);
            }
        }
        single => validate_single_shadow(ctx, single, path, errors),
    }
}

fn validate_gradient_value(ctx: &Ctx, value: &Value, path: &str, errors: &mut Vec<String>) {
    if is_reference(value) {
        return;
    }
    let Some(stops) = value.as_array() else {
        errors.push(format!(
            "Gradient at {path} must be an array of gradient stops"
        ));
        return;
    };
    for (idx, stop) in stops.iter().enumerate() {
        let stop_path = format!("{path}[{idx}]");
        if is_reference(stop) {
            continue;
        }
        if !is_object(stop) {
            errors.push(format!(
                "Gradient stop at {stop_path} must be an object or a reference"
            ));
            continue;
        }
        let fields = [("color", "color"), ("position", "number")];
        validate_fields(ctx, stop, &stop_path, errors, &fields, |f| {
            format!("Gradient stop at {stop_path} must have {f} property")
        });
    }
}

fn validate_typography_value(
    ctx: &Ctx,
    value: &Value,
    path: &str,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    if is_reference(value) {
        return;
    }
    if !is_object(value) {
        errors.push(format!("Typography at {path} must be an object"));
        return;
    }
    let fields = [
        ("fontFamily", "fontFamily"),
        ("fontSize", "dimension"),
        ("fontWeight", "fontWeight"),
        ("letterSpacing", "dimension"),
        ("lineHeight", "number"),
    ];
    validate_fields(ctx, value, path, errors, &fields, |f| {
        format!("Typography at {path} is missing required field: {f}")
    });
    for field in keys(value) {
        if !fields.iter().any(|(f, _)| *f == field) {
            warnings.push(format!("Typography at {path} has unknown field: {field}"));
        }
    }
}

fn validate_font_weight_value(value: &Value, path: &str, errors: &mut Vec<String>) {
    match value {
        Value::Number(_) => {
            if num(value).is_some_and(|n| !(1.0..=1000.0).contains(&n)) {
                errors.push(format!(
                    "fontWeight at {path} must be a number between 1-1000"
                ));
            }
        }
        Value::String(s) => {
            if !FONT_WEIGHT_ALIASES.iter().any(|(alias, _)| alias == s) {
                errors.push(format!(
                    "fontWeight at {path} must be a valid weight alias (e.g., \"bold\", \"normal\") or a number between 1-1000"
                ));
            }
        }
        _ => errors.push(format!("fontWeight at {path} must be a number or string")),
    }
}

fn validate_font_family_value(value: &Value, path: &str, errors: &mut Vec<String>) {
    if !value.is_string() && !value.is_array() {
        errors.push(format!("fontFamily at {path} must be a string or array"));
    }
}

fn validate_number_value(value: &Value, path: &str, errors: &mut Vec<String>) {
    if !is_number(value) {
        errors.push(format!("number at {path} must be a number"));
    }
}

/// A composite sub-value of `expected` type, or a reference to one.
fn validate_sub_value(
    ctx: &Ctx,
    value: &Value,
    expected: &str,
    path: &str,
    errors: &mut Vec<String>,
) {
    if is_reference(value) {
        return;
    }
    if let Some(pointer) = pointer_ref(Some(value)) {
        match pointer_value(ctx, pointer, None) {
            Err(e) => errors.push(format!("{e} at {path}")),
            Ok(resolved) => validate_sub_value(ctx, &resolved, expected, path, errors),
        }
        return;
    }
    match expected {
        "color" => validate_color_value(ctx, value, path, errors),
        "dimension" => validate_dimension_value(ctx, value, path, errors),
        "duration" => validate_duration_value(ctx, value, path, errors),
        "cubicBezier" => validate_cubic_bezier_value(value, path, errors),
        "strokeStyle" => validate_stroke_style_value(ctx, value, path, errors),
        "fontWeight" => validate_font_weight_value(value, path, errors),
        "fontFamily" => validate_font_family_value(value, path, errors),
        "number" => validate_number_value(value, path, errors),
        _ => {}
    }
}

/* ------------------------------ tokens and groups -------------------------- */

fn validate_deprecated(obj: &Value, path: &str, errors: &mut Vec<String>) {
    if get(obj, "$deprecated").is_some_and(|d| !d.is_boolean() && !d.is_string()) {
        errors.push(format!(
            "$deprecated at {path} must be a boolean or a string explanation"
        ));
    }
}

fn resolve_group_node(ctx: &Ctx, reference: &str) -> Result<Value, String> {
    let as_value = Value::String(reference.into());
    if is_reference(&as_value) {
        let mut node = ctx.root;
        for seg in extract_reference_path(reference).split('.') {
            match has_own(node, seg) {
                Some(next) => node = next,
                None => {
                    return Err(format!(
                        "$extends target \"{reference}\" cannot be resolved"
                    ));
                }
            }
        }
        return Ok(node.clone());
    }
    if reference.starts_with('#') {
        return resolve_json_pointer(ctx, &as_value);
    }
    Err("$extends must be a reference to a group".into())
}

fn validate_extends(ctx: &Ctx, group: &Value, path: &str, errors: &mut Vec<String>) {
    if !has(group, "$extends") {
        return;
    }
    let mut chain: HashSet<String> = HashSet::new();
    let mut node = group.clone();
    let mut label = path.to_string();
    while is_object(&node) && has(&node, "$extends") {
        let ext = get(&node, "$extends").cloned().unwrap_or(Value::Null);
        let reference = ext
            .as_str()
            .filter(|e| is_reference(&ext) || e.starts_with('#'));
        let Some(reference) = reference else {
            errors.push(format!(
                "$extends at {label} must be a reference to a group"
            ));
            return;
        };
        let key = if is_reference(&ext) {
            extract_reference_path(reference).to_string()
        } else {
            reference.to_string()
        };
        if key == path || chain.contains(&key) {
            errors.push(format!("Circular $extends detected involving {path}"));
            return;
        }
        chain.insert(key.clone());
        let target = match resolve_group_node(ctx, reference) {
            Ok(t) => t,
            Err(e) => {
                errors.push(format!("{e} at {label}"));
                return;
            }
        };
        if !is_plain_object(&target) {
            errors.push(format!(
                "$extends target \"{reference}\" at {label} is not a group"
            ));
            return;
        }
        if has(&target, "$value") || has(&target, "$ref") {
            errors.push(format!(
                "$extends at {label} must not reference a token (§6.4)"
            ));
            return;
        }
        node = target;
        label = key;
    }
}

fn validate_token_value(
    ctx: &Ctx,
    token: &Value,
    path: &str,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
    registry: &Registry,
    parent_type: &Value,
) {
    let mut ty = or_value(get(token, "$type"), parent_type);
    if !has(token, "$value") && !has(token, "$ref") {
        errors.push(format!("Token at {path} is missing $value"));
        return;
    }
    let value = if let Some(raw) = get(token, "$value") {
        if is_reference(raw) {
            let reference = extract_reference_path(raw.as_str().unwrap_or_default());
            match resolve_reference(reference, registry, &mut vec![]) {
                Err(e) => {
                    errors.push(format!("{e} at {path}"));
                    return;
                }
                Ok((resolved, resolved_type)) => {
                    if !js_truthy(Some(&ty)) {
                        ty = resolved_type;
                    }
                    resolved
                }
            }
        } else {
            raw.clone()
        }
    } else {
        let pointer = get(token, "$ref").cloned().unwrap_or(Value::Null);
        match resolve_pointer_deep(ctx, &pointer, Some(registry), &mut vec![]) {
            Err(e) => {
                errors.push(format!("{e} at {path}"));
                return;
            }
            Ok(v) => v,
        }
    };
    let type_name = ty.as_str();
    if js_truthy(Some(&ty)) && !type_name.is_some_and(|t| VALID_TOKEN_TYPES.contains(&t)) {
        warnings.push(format!(
            "Unknown $type \"{}\" at {path}",
            js_string(Some(&ty))
        ));
    }
    if !js_truthy(Some(&ty)) {
        errors.push(format!(
            "Token at {path} has no determinable type (no $type property or group type)"
        ));
        return;
    }
    match type_name {
        Some("color") => validate_color_value(ctx, &value, path, errors),
        Some("dimension") => validate_dimension_value(ctx, &value, path, errors),
        Some("fontFamily") => validate_font_family_value(&value, path, errors),
        Some("fontWeight") => validate_font_weight_value(&value, path, errors),
        Some("duration") => validate_duration_value(ctx, &value, path, errors),
        Some("cubicBezier") => validate_cubic_bezier_value(&value, path, errors),
        Some("number") => validate_number_value(&value, path, errors),
        Some("strokeStyle") => validate_stroke_style_value(ctx, &value, path, errors),
        Some("border") => validate_border_value(ctx, &value, path, errors),
        Some("transition") => validate_transition_value(ctx, &value, path, errors),
        Some("shadow") => validate_shadow_value(ctx, &value, path, errors),
        Some("gradient") => validate_gradient_value(ctx, &value, path, errors),
        Some("typography") => validate_typography_value(ctx, &value, path, errors, warnings),
        _ => {}
    }
}

fn validate_token(
    ctx: &Ctx,
    obj: &Value,
    path: &str,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
    registry: &Registry,
    parent_type: &Value,
) {
    if path.is_empty() {
        validate_deprecated(obj, "root", errors);
        validate_extends(ctx, obj, "root", errors);
    }
    for (key, value) in entries(obj) {
        let current = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        if key.starts_with('$') && key != "$root" {
            if !RESERVED_DOLLAR_KEYS.contains(&key.as_str()) {
                errors.push(format!(
                    "Name \"{key}\" at {current} must not begin with \"$\" (reserved by the spec, §5.1.1)"
                ));
            }
            continue;
        }
        if BAD_NAME.is_match(&key) {
            errors.push(format!(
                "Token name \"{key}\" at {current} contains invalid characters ({{, }}, ., or \")"
            ));
        }
        if !is_object(value) {
            continue;
        }
        validate_deprecated(value, &current, errors);
        if has(value, "$value") || has(value, "$ref") {
            validate_token_value(
                ctx,
                value,
                &current,
                errors,
                warnings,
                registry,
                parent_type,
            );
        } else if has(value, "$type")
            && !keys(value)
                .iter()
                .any(|k| !k.starts_with('$') || k == "$root")
        {
            errors.push(format!("Token at {current} is missing $value"));
        } else {
            let group_type = or_value(get(value, "$type"), parent_type);
            validate_extends(ctx, value, &current, errors);
            validate_token(
                ctx,
                value,
                &current,
                errors,
                warnings,
                registry,
                &group_type,
            );
        }
    }
}

fn count_tokens(obj: &Value) -> usize {
    entries(obj)
        .into_iter()
        .filter(|(key, value)| (!key.starts_with('$') || key == "$root") && is_object(value))
        .map(|(_, value)| {
            if has(value, "$value") || has(value, "$ref") {
                1
            } else {
                count_tokens(value)
            }
        })
        .sum()
}

/* --------------------------------- entry points ---------------------------- */

/// Validates a design tokens JSON string against the W3C DTCG specification.
pub fn validate_tokens(json: &str) -> ValidationResult {
    if js_trim(json).is_empty() {
        return ValidationResult::failed("Input is empty");
    }
    match serde_json::from_str::<Value>(json) {
        Ok(tokens) => validate_parsed(&tokens),
        Err(e) => ValidationResult::failed(format!("Invalid JSON: {e}")),
    }
}

/// Validates an already-parsed tokens document (`Null` is the reference's missing input).
pub fn validate_tokens_object(tokens: &Value) -> ValidationResult {
    if !js_truthy(Some(tokens)) {
        return ValidationResult::failed("Input is empty");
    }
    validate_parsed(tokens)
}

fn validate_parsed(tokens: &Value) -> ValidationResult {
    if !is_plain_object(tokens) {
        return ValidationResult::failed("Root must be an object");
    }
    if is_resolver_document(tokens) {
        return validate_resolver_object(tokens);
    }
    let ctx = Ctx { root: tokens };
    let mut registry = Registry::new();
    build_token_registry(&ctx, tokens, "", &mut registry, &Value::Null);
    let (mut errors, mut warnings) = (vec![], vec![]);
    validate_token(
        &ctx,
        tokens,
        "",
        &mut errors,
        &mut warnings,
        &registry,
        &Value::Null,
    );
    ValidationResult {
        valid: errors.is_empty(),
        errors,
        warnings,
        token_count: Some(count_tokens(tokens)),
        document_type: None,
        resolution_count: None,
    }
}

/* ---------------------------------- resolver ------------------------------- */

fn is_resolver_document(obj: &Value) -> bool {
    let is_js_object =
        |v: Option<&Value>| matches!(v, Some(Value::Object(_) | Value::Array(_) | Value::Null));
    get(obj, "resolutionOrder").is_some_and(Value::is_array)
        || (is_str(get(obj, "version"))
            && (is_js_object(get(obj, "sets")) || is_js_object(get(obj, "modifiers"))))
}

fn validate_resolver_sources(sources: &Value, label: &str, errors: &mut Vec<String>) {
    let Some(sources) = sources.as_array() else {
        errors.push(format!("{label} must be an array of sources"));
        return;
    };
    for (i, source) in sources.iter().enumerate() {
        if !is_plain_object(source) {
            errors.push(format!(
                "{label}[{i}] must be a token source object or a {{ \"$ref\": … }} reference"
            ));
        } else if get(source, "$ref").is_some_and(|r| !r.is_string()) {
            errors.push(format!("{label}[{i}].$ref must be a string"));
        }
    }
}

fn describe_text(obj: &Value, what: &str, errors: &mut Vec<String>) {
    if get(obj, "description").is_some_and(|d| !d.is_string()) {
        errors.push(format!("{what} description must be a string"));
    }
}

fn validate_resolver_object(doc: &Value) -> ValidationResult {
    let (mut errors, mut warnings) = (vec![], vec![]);

    match get(doc, "version") {
        None => errors.push("Resolver document must declare a version (Resolver §4.1.2)".into()),
        Some(v) if v.as_str() != Some("2025.10") => {
            errors.push("Resolver version must be \"2025.10\"".into())
        }
        Some(_) => {}
    }
    if get(doc, "name").is_some_and(|n| !n.is_string()) {
        errors.push("Resolver \"name\" must be a string".into());
    }
    if get(doc, "description").is_some_and(|n| !n.is_string()) {
        errors.push("Resolver \"description\" must be a string".into());
    }

    if let Some(sets) = get(doc, "sets") {
        if !is_plain_object(sets) {
            errors.push("Resolver \"sets\" must be a map of named sets".into());
        } else {
            for (name, set) in entries(sets) {
                if !is_plain_object(set) {
                    errors.push(format!("Set \"{name}\" must be an object"));
                    continue;
                }
                match get(set, "sources") {
                    None => errors.push(format!(
                        "Set \"{name}\" must contain a sources array (Resolver §4.1.4)"
                    )),
                    Some(sources) => validate_resolver_sources(
                        sources,
                        &format!("Set \"{name}\" sources"),
                        &mut errors,
                    ),
                }
                describe_text(set, &format!("Set \"{name}\""), &mut errors);
            }
        }
    }

    if let Some(modifiers) = get(doc, "modifiers") {
        if !is_plain_object(modifiers) {
            errors.push("Resolver \"modifiers\" must be a map of named modifiers".into());
        } else {
            for (name, modifier) in entries(modifiers) {
                if !is_plain_object(modifier) {
                    errors.push(format!("Modifier \"{name}\" must be an object"));
                    continue;
                }
                match get(modifier, "contexts") {
                    None => errors.push(format!(
                        "Modifier \"{name}\" must declare a contexts map (Resolver §4.1.5.1)"
                    )),
                    Some(contexts) if !is_plain_object(contexts) => {
                        errors.push(format!("Modifier \"{name}\" contexts must be a map"))
                    }
                    Some(contexts) => {
                        let context_keys = keys(contexts);
                        match context_keys.len() {
                            0 => errors.push(format!(
                                "Modifier \"{name}\" must not have an empty contexts map"
                            )),
                            1 => warnings.push(format!(
                                "Modifier \"{name}\" should have two or more contexts (one is equivalent to a set)"
                            )),
                            _ => {}
                        }
                        for (ctx_name, sources) in entries(contexts) {
                            validate_resolver_sources(
                                sources,
                                &format!("Modifier \"{name}\" context \"{ctx_name}\""),
                                &mut errors,
                            );
                        }
                        if let Some(default) = get(modifier, "default")
                            && !default
                                .as_str()
                                .is_some_and(|d| context_keys.iter().any(|k| k == d))
                        {
                            errors.push(format!(
                                "Modifier \"{name}\" default \"{}\" must be one of its contexts",
                                js_string(Some(default))
                            ));
                        }
                    }
                }
                describe_text(modifier, &format!("Modifier \"{name}\""), &mut errors);
            }
        }
    }

    match get(doc, "resolutionOrder") {
        None => {
            errors.push("Resolver document must declare resolutionOrder (Resolver §4.1.6)".into())
        }
        Some(Value::Array(items)) => {
            let mut inline_names: HashSet<&str> = HashSet::new();
            for (i, item) in items.iter().enumerate() {
                if !is_plain_object(item) {
                    errors.push(format!(
                        "resolutionOrder[{i}] must be a reference object or an inline set/modifier"
                    ));
                    continue;
                }
                if let Some(reference) = get(item, "$ref") {
                    match reference.as_str() {
                        None => errors.push(format!("resolutionOrder[{i}].$ref must be a string")),
                        Some(r) if r.starts_with("#/resolutionOrder") => errors.push(format!(
                            "resolutionOrder[{i}] must not reference the resolutionOrder array (Resolver §4.2.1)"
                        )),
                        Some(_) => {}
                    }
                    continue;
                }
                if !matches!(
                    get(item, "type").and_then(Value::as_str),
                    Some("set" | "modifier")
                ) {
                    errors.push(format!(
                        "resolutionOrder[{i}] inline item must have type \"set\" or \"modifier\""
                    ));
                }
                match get(item, "name").and_then(Value::as_str) {
                    None => {
                        errors.push(format!("resolutionOrder[{i}] inline item must have a name"))
                    }
                    Some(name) if !inline_names.insert(name) => errors.push(format!(
                        "resolutionOrder inline name \"{name}\" is duplicated"
                    )),
                    Some(_) => {}
                }
            }
        }
        Some(_) => errors.push("resolutionOrder must be an array".into()),
    }

    ValidationResult {
        valid: errors.is_empty(),
        errors,
        warnings,
        token_count: Some(0),
        document_type: Some("resolver"),
        resolution_count: Some(
            get(doc, "resolutionOrder")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
        ),
    }
}

/* ------------------------------ error analysis ----------------------------- */

/// One validation error with its category and a suggested fix.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalyzedError {
    pub number: usize,
    pub message: String,
    pub category: &'static str,
    pub path: String,
    pub suggestion: Option<String>,
    pub details: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    pub summary: String,
    /// Empty when there were no errors; otherwise all five categories in the reference's order.
    pub categories: Vec<(&'static str, Vec<AnalyzedError>)>,
    pub suggestions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnalyzedResult {
    pub result: ValidationResult,
    pub analysis: Analysis,
}

/// Groups a result's errors by category with a suggested fix for each.
pub fn analyze_errors(result: &ValidationResult) -> AnalyzedResult {
    if result.errors.is_empty() {
        return AnalyzedResult {
            result: result.clone(),
            analysis: Analysis {
                summary: "No errors found".into(),
                categories: vec![],
                suggestions: vec![],
            },
        };
    }
    let mut categories: Vec<(&'static str, Vec<AnalyzedError>)> =
        ["structure", "type", "value", "naming", "reference"]
            .into_iter()
            .map(|c| (c, vec![]))
            .collect();
    let mut suggestions = vec![];
    for (index, error) in result.errors.iter().enumerate() {
        let analyzed = analyze_error(error, index + 1);
        if let Some(s) = &analyzed.suggestion {
            suggestions.push(s.clone());
        }
        categories
            .iter_mut()
            .find(|(c, _)| *c == analyzed.category)
            .expect("known category")
            .1
            .push(analyzed);
    }
    let counts: Vec<String> = categories
        .iter()
        .filter(|(_, e)| !e.is_empty())
        .map(|(c, e)| format!("{} {c}", e.len()))
        .collect();
    AnalyzedResult {
        result: result.clone(),
        analysis: Analysis {
            summary: format!(
                "Found {} error(s): {}",
                result.errors.len(),
                counts.join(", ")
            ),
            categories,
            suggestions,
        },
    }
}

fn first_capture(pattern: &str, text: &str) -> Option<String> {
    Regex::new(pattern)
        .ok()?
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

fn analyze_error(message: &str, number: usize) -> AnalyzedError {
    let mut error = AnalyzedError {
        number,
        message: message.to_string(),
        category: "value",
        path: extract_path(message),
        suggestion: None,
        details: None,
    };
    let has = |s: &str| message.contains(s);
    let set = |e: &mut AnalyzedError, category, suggestion: Option<String>, details: &str| {
        e.category = category;
        e.suggestion = suggestion;
        e.details = Some(details.to_string());
    };
    if has("Invalid JSON") {
        set(&mut error, "structure", Some("Check for missing commas, brackets, or quotes. Use a JSON validator to find syntax errors.".into()), "The input is not valid JSON. Common issues include trailing commas, unquoted keys, or mismatched brackets.");
    } else if has("Root must be an object") {
        set(
            &mut error,
            "structure",
            Some(
                "Wrap your tokens in a JSON object with curly braces: { \"color\": { ... } }"
                    .into(),
            ),
            "Design tokens must be defined within a root object, not as an array or primitive value.",
        );
    } else if has("Input is empty") {
        set(
            &mut error,
            "structure",
            Some("Paste your design tokens JSON into the editor.".into()),
            "No input was provided for validation.",
        );
    } else if has("missing $value") {
        let suggestion = format!(
            "Add a \"$value\" property to the token at {}. Example: \"$value\": \"#ff0000\"",
            error.path
        );
        set(
            &mut error,
            "structure",
            Some(suggestion),
            "All tokens must have a $value property that contains the actual token value.",
        );
    } else if has("Unknown $type") {
        let suggestion = first_capture(r#""([^"]+)""#, message).map(|t| {
            format!(
                "Change \"$type\": \"{t}\" to one of: {}",
                VALID_TOKEN_TYPES.join(", ")
            )
        });
        set(
            &mut error,
            "type",
            suggestion,
            "The $type must be one of the 13 supported token types defined in the DTCG Format Module.",
        );
    } else if has("contains invalid characters") {
        set(&mut error, "naming", Some("Token names cannot contain dots (.), curly braces ({ }), or quotes (\"). Use hyphens or underscores instead.".into()), "Token names must follow DTCG naming conventions: alphanumeric, hyphens, and underscores only.");
    } else if has("colorSpace") {
        let suggestion = if has("must have colorSpace") {
            Some("Add \"colorSpace\" property. Example: \"colorSpace\": \"srgb\"".to_string())
        } else if has("unsupported colorSpace") {
            let spaces: Vec<&str> = COLOR_SPACES.iter().map(|(n, _)| *n).collect();
            Some(format!(
                "Use one of the 14 supported color spaces: {}",
                spaces.join(", ")
            ))
        } else {
            None
        };
        set(
            &mut error,
            "value",
            suggestion,
            "Color tokens using object format must specify a valid colorSpace from the Color Module 2025.10.",
        );
    } else if has("components") {
        let suggestion = if has("must have components array") {
            Some("Add \"components\" array with color values. Example: \"components\": [1, 0, 0] for red in sRGB.".to_string())
        } else if has("exactly 3 values") {
            Some(
                "Color components must be an array of exactly 3 numeric values or \"none\"."
                    .to_string(),
            )
        } else if has("must be a number or \"none\"") {
            Some("Each component must be either a number or the string \"none\".".to_string())
        } else if has("must be between") {
            Regex::new(r"between ([\d.]+) and ([\d.]+)")
                .ok()
                .and_then(|r| r.captures(message))
                .map(|c| {
                    format!(
                        "Component value must be in range [{}, {}]. Check the color space requirements.",
                        &c[1], &c[2]
                    )
                })
        } else if has("must be >= 0 and < 360") {
            Some("Hue values must be in the range [0, 360) - note that 360 is NOT valid, use 0 instead for a full rotation.".to_string())
        } else {
            None
        };
        set(
            &mut error,
            "value",
            suggestion,
            "Color components must conform to the range requirements of their color space.",
        );
    } else if has("alpha") {
        set(&mut error, "value", Some("Alpha must be a number between 0 and 1, where 0 is fully transparent and 1 is fully opaque.".into()), "The alpha channel controls opacity and must be a numeric value in the range [0, 1].");
    } else if has("fontWeight") {
        let suggestion = if has("between 1-1000") {
            let first: Vec<&str> = FONT_WEIGHT_ALIASES
                .iter()
                .take(5)
                .map(|(a, _)| *a)
                .collect();
            Some(format!(
                "Use a numeric weight between 1-1000, or use an alias like: {}, etc.",
                first.join(", ")
            ))
        } else if has("valid weight alias") {
            let all: Vec<&str> = FONT_WEIGHT_ALIASES.iter().map(|(a, _)| *a).collect();
            Some(format!("Use one of these aliases: {}", all.join(", ")))
        } else {
            None
        };
        set(
            &mut error,
            "value",
            suggestion,
            "Font weight must be a number 1-1000 or a recognized weight alias.",
        );
    } else if has("dimension") && has("unit") {
        set(
            &mut error,
            "value",
            Some(
                "Dimension units must be \"px\" or \"rem\" per the DTCG Format Module 2025.10."
                    .into(),
            ),
            "The specification only allows \"px\" and \"rem\" units for dimensions.",
        );
    } else if has("duration") && has("unit") {
        set(
            &mut error,
            "value",
            Some("Duration units must be \"ms\" (milliseconds) or \"s\" (seconds).".into()),
            "Duration values must use milliseconds or seconds as the unit.",
        );
    } else if has("cubicBezier") {
        let suggestion = if has("exactly 4 numbers") {
            Some("cubicBezier must be an array of 4 numbers: [P1x, P1y, P2x, P2y]. Example: [0.42, 0, 0.58, 1]".to_string())
        } else if has("must be in range [0, 1]") {
            Some("X coordinates (P1x and P2x) must be between 0 and 1. Y coordinates can be any value.".to_string())
        } else {
            None
        };
        set(
            &mut error,
            "value",
            suggestion,
            "Cubic bezier values define easing curves with control points.",
        );
    } else if has("Shadow") && has("missing required field") {
        let suggestion = first_capture(r"field: ([A-Za-z0-9_]+)", message).map(|f| {
            format!("Add the \"{f}\" property to your shadow object. Shadows require: offsetX, offsetY, blur, spread, and color.")
        });
        set(
            &mut error,
            "structure",
            suggestion,
            "Shadow tokens must have all required fields: offsetX, offsetY, blur, spread, and color. Inset is optional.",
        );
    } else if has("Typography") && has("missing required field") {
        let suggestion = first_capture(r"field: ([A-Za-z0-9_]+)", message).map(|f| {
            format!("Add the \"{f}\" property. Typography requires: fontFamily, fontSize, fontWeight, lineHeight, and letterSpacing.")
        });
        set(
            &mut error,
            "structure",
            suggestion,
            "Typography tokens must have all 5 required fields per the Format Module.",
        );
    } else if has("strokeStyle") {
        set(
            &mut error,
            "value",
            Some(format!(
                "Use one of: {}, or provide an object with dashArray and optional lineCap.",
                STROKE_STYLE_VALUES.join(", ")
            )),
            "Stroke style can be a predefined string or a custom object with dash patterns.",
        );
    } else if has("Gradient") {
        let suggestion = if has("must be an array") {
            Some("Gradients must be an array of stops. Example: [{\"color\": \"#000\", \"position\": 0}, {\"color\": \"#fff\", \"position\": 1}]".to_string())
        } else if has("must have color property") {
            Some("Each gradient stop must have a \"color\" property.".to_string())
        } else if has("must have position property") {
            Some(
                "Each gradient stop must have a \"position\" property (typically 0 to 1)."
                    .to_string(),
            )
        } else {
            None
        };
        set(
            &mut error,
            "value",
            suggestion,
            "Gradients are arrays of color stops, each with a color and position.",
        );
    } else if has("Border") && has("must have") {
        let suggestion = first_capture(r"must have ([A-Za-z0-9_]+) property", message).map(|f| {
            format!("Add the \"{f}\" property. Border requires: color, width, and style.")
        });
        set(
            &mut error,
            "structure",
            suggestion,
            "Border tokens are composite types requiring color, width, and style properties.",
        );
    } else if has("Transition") && has("must have") {
        let suggestion = first_capture(r"must have ([A-Za-z0-9_]+) property", message).map(|f| {
            format!("Add the \"{f}\" property. Transition requires: duration, delay, and timingFunction.")
        });
        set(
            &mut error,
            "structure",
            suggestion,
            "Transition tokens define animation timing with duration, delay, and easing.",
        );
    }
    error
}

fn extract_path(message: &str) -> String {
    static AT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"at ([A-Za-z0-9_.\[\]]+)").expect("constant"));
    static QUOTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""([A-Za-z0-9_.]+)""#).expect("constant"));
    if let Some(c) = AT.captures(message) {
        return c[1].to_string();
    }
    if let Some(c) = QUOTED.captures(message) {
        return c[1].to_string();
    }
    "root".into()
}
