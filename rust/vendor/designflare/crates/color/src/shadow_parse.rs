use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShadowLayer {
    pub inset: bool,
    pub offset_x: String,
    pub offset_y: String,
    pub blur: String,
    pub spread: String,
    pub color: Option<String>,
}
pub fn split_shadow_layers(input: &str) -> Vec<String> {
    let (mut depth, mut current, mut layers) = (0_i32, String::new(), vec![]);
    for c in input.chars() {
        if c == '(' {
            depth += 1
        } else if c == ')' {
            depth -= 1
        }
        if c == ',' && depth == 0 {
            if !current.trim().is_empty() {
                layers.push(current.trim().to_owned())
            }
            current.clear();
        } else {
            current.push(c);
        }
    }
    if !current.trim().is_empty() {
        layers.push(current.trim().to_owned())
    }
    layers
}
pub fn parse_shadow_layer(layer: &str) -> Option<ShadowLayer> {
    static TOKEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)[a-z-]+\([^()]*(?:\([^()]*\)[^()]*)*\)|[^\s]+").unwrap());
    static LENGTH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^[+-]?([0-9]*\.)?[0-9]+(px|rem|em|%|pt|vh|vw|ch|ex)?$").unwrap()
    });
    let tokens: Vec<_> = TOKEN.find_iter(layer).map(|m| m.as_str()).collect();
    let inset = tokens.iter().any(|t| t.eq_ignore_ascii_case("inset"));
    let rest: Vec<_> = tokens
        .into_iter()
        .filter(|t| !t.eq_ignore_ascii_case("inset"))
        .collect();
    let lengths: Vec<_> = rest
        .iter()
        .filter(|t| LENGTH.is_match(t))
        .copied()
        .collect();
    if lengths.len() < 2 {
        return None;
    }
    Some(ShadowLayer {
        inset,
        offset_x: lengths[0].into(),
        offset_y: lengths[1].into(),
        blur: lengths.get(2).unwrap_or(&"0px").to_string(),
        spread: lengths.get(3).unwrap_or(&"0px").to_string(),
        color: rest
            .iter()
            .find(|t| !LENGTH.is_match(t))
            .map(|s| s.to_string()),
    })
}
pub fn parse_shadow(input: &str) -> Vec<ShadowLayer> {
    split_shadow_layers(input)
        .iter()
        .filter_map(|s| parse_shadow_layer(s))
        .collect()
}
pub fn shadow_depth(input: &str) -> f64 {
    let px = |s: &str| {
        designflare_model::normalize::parse_float(s)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
    };
    parse_shadow(input)
        .iter()
        .map(|l| px(&l.blur) + px(&l.offset_y).abs() + px(&l.spread).max(0.0))
        .reduce(f64::max)
        .unwrap_or(0.0)
}
