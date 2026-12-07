//! DTCG 2025.10 export (port of `lib/formatters/dtcg.ts`).
//!
//! The logic runs over the serialized extraction (`serde_json::Value`) so the loose
//! JavaScript semantics (truthiness, `??`, `parseFloat`) carry over unchanged. Object
//! members are emitted in serde_json's map order, which is sorted unless the crate enables
//! `preserve_order`; the reference emits them in insertion order.
use designflare_color::shadow_parse::parse_shadow;
use designflare_model::model::BrandingResult;
use designflare_model::normalize::parse_float;
use designflare_model::version::{EXTENSION_KEY, build_designflare_provenance};
use designflare_tokens::drift::{JS_WS, is_js_ws, js_round, js_string, js_trim, js_truthy};
use regex::Regex;
use serde_json::{Map, Number, Value, json};
use std::sync::LazyLock;

fn num_value(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        Value::from(n as i64)
    } else {
        Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

fn round3(n: f64) -> f64 {
    js_round(n * 1000.0) / 1000.0
}

fn dtcg_color(rgb: [f64; 3], hex: String, alpha: Option<f64>) -> Value {
    let mut out = json!({
        "colorSpace": "srgb",
        "components": rgb.map(|c| num_value(round3(c / 255.0))),
        "hex": hex,
    });
    if let Some(alpha) = alpha.filter(|a| *a != 1.0) {
        out["alpha"] = num_value(round3(alpha));
    }
    out
}

/// Leading base-10 (or `0x` hex) integer of a string, like `parseInt`.
fn parse_int(s: &str) -> Option<f64> {
    let s = s.trim_start_matches(is_js_ws);
    let (negative, s) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let (radix, digits) = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(rest) => (16, rest),
        None => (10, s),
    };
    let end = digits
        .find(|c: char| !c.is_digit(radix))
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    let n = digits[..end].chars().fold(0.0, |acc, c| {
        acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
    });
    Some(if negative { -n } else { n })
}

fn parse_int_of(v: Option<&Value>) -> Option<f64> {
    parse_int(&js_string(v))
}

fn parse_float_of(v: Option<&Value>) -> Option<f64> {
    parse_float(js_string(v).trim_start_matches(is_js_ws))
}

/// Converts a CSS colour string to the DTCG colour object; anything unreadable becomes black.
fn hex_to_dtcg_color(color: &Value) -> Value {
    static RGBA: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"rgba?\(([0-9]+),[{JS_WS}]*([0-9]+),[{JS_WS}]*([0-9]+)(?:,[{JS_WS}]*([0-9.]+))?\)"
        ))
        .expect("constant")
    });
    static RGB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"rgb\(([0-9]+),[{JS_WS}]*([0-9]+),[{JS_WS}]*([0-9]+)\)"
        ))
        .expect("constant")
    });
    static HEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^#?[0-9a-f]{3,8}$").expect("constant"));
    let black = || dtcg_color([0.0; 3], "#000000".into(), None);
    let text = color.as_str().unwrap_or_default();

    let channels = |m: &regex::Captures| -> ([f64; 3], String) {
        let parse = |i: usize| m[i].parse::<f64>().unwrap_or(f64::NAN);
        let hex = |i: usize| format!("{:02x}", m[i].parse::<u128>().unwrap_or(u128::MAX));
        (
            [parse(1), parse(2), parse(3)],
            format!("#{}{}{}", hex(1), hex(2), hex(3)),
        )
    };
    if text.contains("rgba")
        && let Some(m) = RGBA.captures(text)
    {
        let (rgb, hex) = channels(&m);
        let alpha = m
            .get(4)
            .map_or(1.0, |a| parse_float(a.as_str()).unwrap_or(f64::NAN));
        return dtcg_color(rgb, hex, Some(alpha));
    }
    if text.contains("rgb")
        && let Some(m) = RGB.captures(text)
    {
        let (rgb, hex) = channels(&m);
        return dtcg_color(rgb, hex, None);
    }

    let mut clean = if HEX.is_match(text) {
        text.replacen('#', "", 1)
    } else {
        String::new()
    };
    if clean.len() == 3 {
        clean = clean.chars().flat_map(|c| [c, c]).collect();
    }
    let mut alpha = 1.0;
    if clean.len() == 8 {
        alpha = f64::from(u8::from_str_radix(&clean[6..8], 16).unwrap_or(0)) / 255.0;
        clean.truncate(6);
    }
    if clean.len() != 6 {
        return black();
    }
    let channel = |i: usize| f64::from(u8::from_str_radix(&clean[i..i + 2], 16).unwrap_or(0));
    dtcg_color(
        [channel(0), channel(2), channel(4)],
        format!("#{clean}"),
        Some(alpha),
    )
}

/// A `{ value, unit }` DTCG dimension, or `None` for anything not expressible as px/rem.
fn to_dtcg_dimension(value: &Value) -> Option<Value> {
    static NUMERIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(r"(?i)^([-0-9.]+)[{JS_WS}]*([a-z%]*)$")).expect("constant")
    });
    let mut unit = "px".to_string();
    let n = match value {
        Value::String(s) => {
            let head = js_trim(s.split('(').next().unwrap_or_default());
            let m = NUMERIC.captures(head)?;
            if !m[2].is_empty() {
                unit = m[2].to_lowercase();
            }
            parse_float(&m[1]).unwrap_or(f64::NAN)
        }
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::Object(o) if o.contains_key("px") => o["px"].as_f64().unwrap_or(f64::NAN),
        other => parse_float_of(Some(other)).unwrap_or(f64::NAN),
    };
    if !n.is_finite() {
        return None;
    }
    if unit == "em" {
        unit = "rem".into();
    }
    (unit == "px" || unit == "rem").then(|| json!({"value": num_value(n), "unit": unit}))
}

/// Lowercases, replaces `{`, `}`, `.` and whitespace with `-`, and drops a leading `$`.
fn sanitize_token_name(name: &Value) -> String {
    static WS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"[{JS_WS}]+")).expect("constant"));
    let name = js_string(Some(name));
    let name = name.strip_prefix('$').unwrap_or(&name);
    let name: String = name
        .chars()
        .map(|c| if matches!(c, '{' | '}' | '.') { '-' } else { c })
        .collect();
    WS.replace_all(&name, "-").to_lowercase()
}

fn array_of<'a>(v: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    v.get(key)
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
}

fn confidence_is_low(entry: &Value) -> bool {
    entry.get("confidence").and_then(Value::as_str) == Some("low")
}

fn non_empty(map: Map<String, Value>) -> Option<Value> {
    (!map.is_empty()).then_some(Value::Object(map))
}

fn token(ty: &str, value: Value) -> Value {
    json!({"$type": ty, "$value": value})
}

fn export_colors(colors: &Value) -> Option<Value> {
    let palette = array_of(colors, "palette")?;
    let mut tokens = Map::new();

    if let Some(semantic) = colors.get("semantic").filter(|s| js_truthy(Some(s))) {
        let mut out = Map::new();
        let entries = semantic.as_object().into_iter().flatten();
        for (key, value) in entries.filter(|(_, v)| js_truthy(Some(v))) {
            let color = if value.is_string() {
                Some(value)
            } else {
                value.get("color")
            };
            if let Some(color) = color.filter(|c| js_truthy(Some(c))) {
                out.insert(
                    sanitize_token_name(&Value::String(key.clone())),
                    token("color", hex_to_dtcg_color(color)),
                );
            }
        }
        if let Some(out) = non_empty(out) {
            tokens.insert("semantic".into(), out);
        }
    }

    let mut out = Map::new();
    let kept = palette.iter().filter(|e| !confidence_is_low(e)).take(30);
    for (index, entry) in kept.enumerate() {
        let truthy_or = |key: &str, fallback: &str| {
            let v = entry.get(key);
            if js_truthy(v) {
                js_string(v)
            } else {
                fallback.to_string()
            }
        };
        let mut t = token(
            "color",
            hex_to_dtcg_color(entry.get("color").unwrap_or(&Value::Null)),
        );
        t["$description"] = format!(
            "Count: {}, Confidence: {}",
            truthy_or("count", "0"),
            truthy_or("confidence", "unknown")
        )
        .into();
        out.insert(format!("palette-{}", index + 1), t);
    }
    if let Some(out) = non_empty(out) {
        tokens.insert("palette".into(), out);
    }
    non_empty(tokens)
}

fn export_typography(typography: &Value) -> Option<Value> {
    let styles = array_of(typography, "styles")?;
    let mut tokens = Map::new();

    let mut families: Vec<&Value> = vec![];
    for family in styles
        .iter()
        .filter_map(|s| s.get("family"))
        .filter(|f| js_truthy(Some(f)))
    {
        if !families.contains(&family) {
            families.push(family);
        }
    }
    if !families.is_empty() {
        let mut out = Map::new();
        for (index, family) in families.into_iter().enumerate() {
            let name = sanitize_token_name(family);
            let name = if name.is_empty() {
                format!("font-{}", index + 1)
            } else {
                name
            };
            out.insert(name, token("fontFamily", family.clone()));
        }
        tokens.insert("font-family".into(), Value::Object(out));
    }

    let mut text_styles = Map::new();
    for (index, style) in styles.iter().take(10).enumerate() {
        let (family, size) = (style.get("family"), style.get("size"));
        if !js_truthy(family) || !js_truthy(size) {
            continue;
        }
        let (family, size) = (family.expect("truthy"), size.expect("truthy"));
        let Some(font_size) = to_dtcg_dimension(size) else {
            continue;
        };

        let context = style.get("context").filter(|c| js_truthy(Some(c)));
        let name = match context {
            Some(c) => format!("text-{}", sanitize_token_name(c)),
            None => format!("text-{}", index + 1),
        };
        let family_name = sanitize_token_name(family);
        let family_name = if family_name.is_empty() {
            format!("font-{}", index + 1)
        } else {
            family_name
        };

        let weight = match style.get("weight") {
            Some(w) if w.is_number() => w.clone(),
            w => num_value(parse_int_of(w).filter(|n| *n != 0.0).unwrap_or(400.0)),
        };
        let line_height = match style.get("lineHeight") {
            Some(l) if js_truthy(Some(l)) => {
                num_value(parse_float_of(Some(l)).filter(|n| *n != 0.0).unwrap_or(1.5))
            }
            _ => json!(1.5),
        };
        let spacing = style
            .get("letterSpacing")
            .filter(|v| !v.is_null())
            .or_else(|| style.get("spacing"))
            .filter(|v| js_truthy(Some(v)));
        let letter_spacing = spacing
            .and_then(to_dtcg_dimension)
            .unwrap_or_else(|| json!({"value": 0, "unit": "px"}));

        text_styles.insert(
            name,
            token(
                "typography",
                json!({
                    "fontFamily": format!("{{typography.font-family.{family_name}}}"),
                    "fontSize": font_size,
                    "fontWeight": weight,
                    "lineHeight": line_height,
                    "letterSpacing": letter_spacing,
                }),
            ),
        );
    }
    if let Some(out) = non_empty(text_styles) {
        tokens.insert("style".into(), out);
    }
    non_empty(tokens)
}

fn export_spacing(spacing: &Value) -> Option<Value> {
    let values = array_of(spacing, "commonValues")?;
    let mut out = Map::new();
    for (index, value) in values.iter().take(12).enumerate() {
        let px = value
            .get("px")
            .filter(|p| js_truthy(Some(p)))
            .unwrap_or(value);
        if let Some(dim) = to_dtcg_dimension(px) {
            out.insert(format!("spacing-{}", index + 1), token("dimension", dim));
        }
    }
    non_empty(out)
}

fn export_border_radius(border_radius: &Value) -> Option<Value> {
    let values = array_of(border_radius, "values")?;
    let mut out = Map::new();
    let kept = values.iter().filter(|e| !confidence_is_low(e)).take(6);
    for (index, entry) in kept.enumerate() {
        if let Some(dim) = entry.get("value").and_then(to_dtcg_dimension) {
            out.insert(format!("radius-{}", index + 1), token("dimension", dim));
        }
    }
    non_empty(out)
}

fn export_borders(borders: &Value) -> Option<Value> {
    let combinations = array_of(borders, "combinations")?;
    let (mut widths, mut colors) = (Map::new(), Map::new());
    let (mut seen_widths, mut seen_colors): (Vec<&Value>, Vec<&Value>) = (vec![], vec![]);

    let kept = combinations
        .iter()
        .filter(|c| !confidence_is_low(c))
        .take(10);
    for combo in kept {
        if let Some(width) = combo.get("width").filter(|w| js_truthy(Some(w)))
            && !seen_widths.contains(&width)
            && let Some(dim) = to_dtcg_dimension(width)
        {
            widths.insert(
                format!("border-width-{}", seen_widths.len() + 1),
                token("dimension", dim),
            );
            seen_widths.push(width);
        }
        if let Some(color) = combo.get("color").filter(|c| js_truthy(Some(c)))
            && !seen_colors.contains(&color)
        {
            colors.insert(
                format!("border-color-{}", seen_colors.len() + 1),
                token("color", hex_to_dtcg_color(color)),
            );
            seen_colors.push(color);
        }
    }

    let mut tokens = Map::new();
    if let Some(widths) = non_empty(widths) {
        tokens.insert("width".into(), widths);
    }
    if let Some(colors) = non_empty(colors) {
        tokens.insert("color".into(), colors);
    }
    non_empty(tokens)
}

fn export_shadows(shadows: &Value) -> Option<Value> {
    let shadows = shadows.as_array().filter(|a| !a.is_empty())?;
    let dim = |v: &str| {
        to_dtcg_dimension(&Value::String(v.into()))
            .unwrap_or_else(|| json!({"value": 0, "unit": "px"}))
    };
    let mut out = Map::new();
    let kept = shadows.iter().filter(|e| !confidence_is_low(e)).take(6);
    for (index, entry) in kept.enumerate() {
        let source = entry
            .get("shadow")
            .map(|s| js_string(Some(s)))
            .unwrap_or_default();
        let mut layers: Vec<Value> = parse_shadow(&source)
            .into_iter()
            .map(|layer| {
                let color = Value::String(layer.color.unwrap_or_else(|| "#000000".into()));
                let mut out = json!({
                    "offsetX": dim(&layer.offset_x),
                    "offsetY": dim(&layer.offset_y),
                    "blur": dim(&layer.blur),
                    "spread": dim(&layer.spread),
                    "color": hex_to_dtcg_color(&color),
                });
                if layer.inset {
                    out["inset"] = Value::Bool(true);
                }
                out
            })
            .collect();
        let value = match layers.len() {
            0 => continue,
            1 => layers.remove(0),
            _ => Value::Array(layers),
        };
        out.insert(format!("shadow-{}", index + 1), token("shadow", value));
    }
    non_empty(out)
}

/// Converts a serialized extraction result into a W3C DTCG token document.
pub fn to_dtcg_tokens_value(result: &Value) -> Value {
    let mut tokens = Map::new();
    tokens.insert(
        "$extensions".into(),
        json!({ EXTENSION_KEY: build_designflare_provenance(result) }),
    );
    type Export = fn(&Value) -> Option<Value>;
    let exporters: [(&str, &str, Export); 6] = [
        ("color", "colors", export_colors),
        ("typography", "typography", export_typography),
        ("spacing", "spacing", export_spacing),
        ("radius", "borderRadius", export_border_radius),
        ("border", "borders", export_borders),
        ("shadow", "shadows", export_shadows),
    ];
    for (group, field, export) in exporters {
        let source = result.get(field).filter(|v| js_truthy(Some(v)));
        if let Some(out) = source.and_then(export) {
            tokens.insert(group.into(), out);
        }
    }
    Value::Object(tokens)
}

/// Converts an extraction result into a W3C DTCG token document.
pub fn to_dtcg_tokens(result: &BrandingResult) -> Value {
    to_dtcg_tokens_value(&serde_json::to_value(result).unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_cover_hex_rgb_and_fallback() {
        let c = |s: &str| hex_to_dtcg_color(&json!(s));
        assert_eq!(c("#fff")["hex"], "#ffffff");
        assert_eq!(c("#00000033")["alpha"], json!(0.2));
        assert_eq!(c("rgba(255, 0, 0, 0.5)")["alpha"], json!(0.5));
        assert_eq!(c("rgb(0, 128, 255)")["components"], json!([0, 0.502, 1]));
        assert_eq!(c("red")["hex"], "#000000");
        assert_eq!(c("#abcd")["hex"], "#000000");
        assert_eq!(c("#FFAA00ff").get("alpha"), None);
    }

    #[test]
    fn dimensions_normalize_units() {
        let d = |v: Value| to_dtcg_dimension(&v);
        assert_eq!(
            d(json!("1.00rem (16px)")),
            Some(json!({"value": 1, "unit": "rem"}))
        );
        assert_eq!(
            d(json!("0.05em")),
            Some(json!({"value": 0.05, "unit": "rem"}))
        );
        assert_eq!(d(json!("50%")), None);
        assert_eq!(d(json!(12)), Some(json!({"value": 12, "unit": "px"})));
        assert_eq!(d(json!({"px": "8px"})), None);
    }
}
