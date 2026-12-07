use regex::Regex;
use serde_json::{Number, Value};
use std::sync::LazyLock;

/// JavaScript parseFloat compatibility for legacy CSS-like numeric fields.
pub fn parse_float(value: &str) -> Option<f64> {
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[+-]?(?:Infinity|(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?)")
            .expect("constant regex")
    });
    let raw = PREFIX.find(value.trim_start())?.as_str();
    match raw {
        "Infinity" | "+Infinity" => Some(f64::INFINITY),
        "-Infinity" => Some(f64::NEG_INFINITY),
        _ => raw.parse().ok(),
    }
}
fn number(value: &Value) -> Option<f64> {
    let n = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => parse_float(s),
        _ => None,
    }?;
    n.is_finite().then_some(n)
}
fn json_number(n: f64) -> Value {
    if n.fract() == 0.0 && n >= i64::MIN as f64 && n < i64::MAX as f64 {
        Value::from(n as i64)
    } else {
        Value::Number(Number::from_f64(n).expect("finite normalized number"))
    }
}
pub fn strip_transient(input: &Value) -> Value {
    let mut output = input.clone();
    if let Some(object) = output.as_object_mut() {
        for key in ["_discoveredLinks", "_extractedUrls", "_pageResults"] {
            object.remove(key);
        }
    }
    if let Some(colors) = output.get_mut("colors").and_then(Value::as_object_mut) {
        colors.remove("_raw");
    }
    output
}
pub fn normalize_extraction(input: &Value) -> Value {
    let mut output = strip_transient(input);
    if let Some(styles) = output
        .pointer_mut("/typography/styles")
        .and_then(Value::as_array_mut)
    {
        for style in styles {
            if let Some(weight) = style.get("weight").and_then(number) {
                style["weight"] = json_number(weight);
            }
        }
    }
    if let Some(values) = output
        .pointer_mut("/spacing/commonValues")
        .and_then(Value::as_array_mut)
    {
        for value in values {
            if !value.is_object() {
                continue;
            }
            let px = value.get("px").and_then(number);
            if let Some(px) = px {
                value["px"] = json_number(px);
            }
            if value.get("display").is_none() {
                let display =
                    px.map(|n| format!("{n}px"))
                        .unwrap_or_else(|| match value.get("px") {
                            Some(Value::String(s)) => s.clone(),
                            None => "undefined".into(),
                            Some(v) => v.to_string(),
                        });
                value["display"] = Value::String(display);
            }
        }
    }
    if let Some(adobe) = output.pointer_mut("/typography/sources/adobeFonts")
        && adobe.is_boolean()
    {
        *adobe = Value::Array(vec![]);
    }
    if let Some(components) = output.get_mut("components").and_then(Value::as_object_mut) {
        for (name, key) in [("inputs", "text"), ("badges", "all")] {
            if let Some(value) = components.get_mut(name)
                && value.is_object()
            {
                *value = value
                    .get(key)
                    .filter(|v| !v.is_null())
                    .cloned()
                    .unwrap_or(Value::Array(vec![]));
            }
        }
    }
    output
}
pub fn spacing_base(input: &Value) -> u64 {
    static BASE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:base-(\d+)|(\d+)px)$").expect("constant regex"));
    let Some(s) = input.as_str() else { return 0 };
    BASE.captures(s)
        .and_then(|c| c.get(1).or(c.get(2)))
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0)
}
pub fn is_extraction(input: &Value) -> bool {
    input.as_object().is_some_and(|v| v.contains_key("colors"))
}
