//! W3C Design Tokens (DTCG) & Figma Tokens Studio Exporter (Feature 22).
//!
//! Converts extracted design systems into:
//! 1. Canonical W3C Design Tokens Community Group (DTCG) JSON (`tokens.dtcg.json`)
//!    Specification: https://www.designtokens.org/TR/2025.10/format/
//! 2. Figma Tokens Studio compatible format (`figma.tokens.json`)
//!    Specification: https://tokens.studio/
//! 3. Figma Variables REST API manifest (`figma.variables.json`)
//!
//! Directly references `.refs/dembrandt/lib/formatters/dtcg.ts` for schema compatibility.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Standard W3C DTCG Color Value.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DtcgColorValue {
    pub color_space: String,
    pub components: Vec<f64>,
    pub hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alpha: Option<f64>,
}

/// Standard W3C DTCG Dimension Value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DtcgDimensionValue {
    pub value: f64,
    pub unit: String,
}

/// Sanitizes token names to ensure W3C DTCG compliance:
/// - Cannot start with `$`
/// - Cannot contain `{`, `}`, or `.`
pub fn sanitize_token_name(name: &str) -> String {
    let s = name.trim_start_matches('$');
    s.chars()
        .map(|c| match c {
            '{' | '}' | '.' | ' ' | '/' | '_' => '-',
            _ => c.to_ascii_lowercase(),
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Converts a hex or rgba color into DTCG color format with sRGB components.
pub fn hex_to_dtcg_color(color: &str) -> DtcgColorValue {
    let clean = color.trim();

    // Check rgba(r, g, b, a)
    if let Some(inner) = clean
        .strip_prefix("rgba(")
        .or_else(|| clean.strip_prefix("rgb("))
        && let Some(inner) = inner.strip_suffix(')')
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() >= 3 {
            let r: f64 = parts[0].parse().unwrap_or(0.0) / 255.0;
            let g: f64 = parts[1].parse().unwrap_or(0.0) / 255.0;
            let b: f64 = parts[2].parse().unwrap_or(0.0) / 255.0;
            let alpha: f64 = if parts.len() >= 4 {
                parts[3].parse().unwrap_or(1.0)
            } else {
                1.0
            };

            let r_byte = (r * 255.0).round().clamp(0.0, 255.0) as u8;
            let g_byte = (g * 255.0).round().clamp(0.0, 255.0) as u8;
            let b_byte = (b * 255.0).round().clamp(0.0, 255.0) as u8;
            let hex_str = format!("#{r_byte:02x}{g_byte:02x}{b_byte:02x}");

            return DtcgColorValue {
                color_space: "srgb".to_string(),
                components: vec![
                    (r * 1000.0).round() / 1000.0,
                    (g * 1000.0).round() / 1000.0,
                    (b * 1000.0).round() / 1000.0,
                ],
                hex: hex_str,
                alpha: if (alpha - 1.0).abs() > 0.001 {
                    Some((alpha * 1000.0).round() / 1000.0)
                } else {
                    None
                },
            };
        }
    }

    let hex = clean.trim_start_matches('#');
    let mut alpha: f64 = 1.0;

    // Handle 3-char shorthand
    let expanded = if hex.len() == 3 {
        hex.chars().flat_map(|c| [c, c]).collect::<String>()
    } else if hex.len() == 8 {
        if let Ok(a_val) = u8::from_str_radix(&hex[6..8], 16) {
            alpha = a_val as f64 / 255.0;
        }
        hex[0..6].to_string()
    } else {
        hex.to_string()
    };

    let r_byte = u8::from_str_radix(expanded.get(0..2).unwrap_or("00"), 16).unwrap_or(0);
    let g_byte = u8::from_str_radix(expanded.get(2..4).unwrap_or("00"), 16).unwrap_or(0);
    let b_byte = u8::from_str_radix(expanded.get(4..6).unwrap_or("00"), 16).unwrap_or(0);

    let r = r_byte as f64 / 255.0;
    let g = g_byte as f64 / 255.0;
    let b = b_byte as f64 / 255.0;

    DtcgColorValue {
        color_space: "srgb".to_string(),
        components: vec![
            (r * 1000.0).round() / 1000.0,
            (g * 1000.0).round() / 1000.0,
            (b * 1000.0).round() / 1000.0,
        ],
        hex: format!("#{}", expanded.to_ascii_lowercase()),
        alpha: if (alpha - 1.0).abs() > 0.001 {
            Some((alpha * 1000.0).round() / 1000.0)
        } else {
            None
        },
    }
}

/// Converts a dimension value (number, px string, rem string) into DTCG dimension format.
/// DTCG restricts dimensions to `px` or `rem`.
pub fn to_dtcg_dimension(val: &Value) -> Option<DtcgDimensionValue> {
    if let Some(n) = val.as_f64() {
        return Some(DtcgDimensionValue {
            value: (n * 10.0).round() / 10.0,
            unit: "px".to_string(),
        });
    }

    if let Some(obj) = val.as_object() {
        if let Some(value) = obj.get("value").and_then(Value::as_f64)
            && let Some(unit @ ("px" | "rem")) = obj.get("unit").and_then(Value::as_str)
        {
            return value.is_finite().then(|| DtcgDimensionValue {
                value,
                unit: unit.to_string(),
            });
        }
        return ["numericValue", "px", "display", "value"]
            .iter()
            .filter_map(|key| obj.get(*key))
            .find_map(to_dtcg_dimension);
    }

    let s = val.as_str()?.trim();
    let clean = s.split('(').next().unwrap_or(s).trim();

    if let Some(num_str) = clean.strip_suffix("rem") {
        let n: f64 = num_str.trim().parse().ok()?;
        return Some(DtcgDimensionValue {
            value: (n * 100.0).round() / 100.0,
            unit: "rem".to_string(),
        });
    }

    if let Some(num_str) = clean.strip_suffix("em") {
        let n: f64 = num_str.trim().parse().ok()?;
        return Some(DtcgDimensionValue {
            value: (n * 100.0).round() / 100.0,
            unit: "rem".to_string(),
        });
    }

    if let Some(num_str) = clean.strip_suffix("px") {
        let n: f64 = num_str.trim().parse().ok()?;
        return Some(DtcgDimensionValue {
            value: (n * 10.0).round() / 10.0,
            unit: "px".to_string(),
        });
    }

    if let Ok(n) = clean.parse::<f64>() {
        return Some(DtcgDimensionValue {
            value: (n * 10.0).round() / 10.0,
            unit: "px".to_string(),
        });
    }

    None
}

/// Converts an extracted design system JSON into canonical W3C DTCG tokens format.
pub fn to_dtcg_tokens(system: &Value) -> Value {
    let mut dtcg = Map::new();

    // 1. $extensions (provenance)
    dtcg.insert(
        "$extensions".to_string(),
        json!({
            "org.designflare": {
                "version": "0.1.0",
                "format": "W3C-DTCG-2025.10",
                "url": system.get("url").and_then(Value::as_str).unwrap_or("designflare-extracted")
            }
        }),
    );

    // 2. Color tokens
    let mut color_map = Map::new();

    // Semantic colors
    if let Some(semantic) = system
        .pointer("/colors/semantic")
        .and_then(Value::as_object)
    {
        let mut sem_map = Map::new();
        for (k, v) in semantic {
            let color_str = if let Some(s) = v.as_str() {
                s
            } else if let Some(s) = v.get("color").and_then(Value::as_str) {
                s
            } else {
                continue;
            };

            let name = sanitize_token_name(k);
            let dtcg_col = hex_to_dtcg_color(color_str);
            sem_map.insert(
                name,
                json!({
                    "$type": "color",
                    "$value": dtcg_col,
                    "$description": format!("Semantic role: {k}")
                }),
            );
        }
        if !sem_map.is_empty() {
            color_map.insert("semantic".to_string(), Value::Object(sem_map));
        }
    }

    // Palette colors
    let mut pal_map = Map::new();
    if let Some(palette_arr) = system.pointer("/colors/palette").and_then(Value::as_array) {
        for (idx, entry) in palette_arr.iter().take(30).enumerate() {
            let col = entry
                .get("color")
                .and_then(Value::as_str)
                .or_else(|| entry.as_str());
            if let Some(c) = col {
                let name = format!("palette-{}", idx + 1);
                let dtcg_col = hex_to_dtcg_color(c);
                pal_map.insert(
                    name,
                    json!({
                        "$type": "color",
                        "$value": dtcg_col
                    }),
                );
            }
        }
    } else if let Some(colors_arr) = system.get("colors").and_then(Value::as_array) {
        for (idx, entry) in colors_arr.iter().take(30).enumerate() {
            let col = entry
                .get("hex")
                .or_else(|| entry.get("value"))
                .and_then(Value::as_str)
                .or_else(|| entry.as_str());
            if let Some(c) = col {
                let name = format!("palette-{}", idx + 1);
                let dtcg_col = hex_to_dtcg_color(c);
                pal_map.insert(
                    name,
                    json!({
                        "$type": "color",
                        "$value": dtcg_col
                    }),
                );
            }
        }
    }

    if !pal_map.is_empty() {
        color_map.insert("palette".to_string(), Value::Object(pal_map));
    }

    if !color_map.is_empty() {
        dtcg.insert("color".to_string(), Value::Object(color_map));
    }

    // 3. Typography tokens
    let mut typo_map = Map::new();
    let mut font_family_map = Map::new();
    let mut style_map = Map::new();

    if let Some(styles) = system
        .pointer("/typography/styles")
        .and_then(Value::as_array)
    {
        let mut seen_families = std::collections::HashSet::new();
        for (idx, s) in styles.iter().take(15).enumerate() {
            let fam = s
                .get("fontFamily")
                .or_else(|| s.get("family"))
                .and_then(Value::as_str);
            if let Some(f) = fam {
                let clean_f = f
                    .split(',')
                    .next()
                    .unwrap_or(f)
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'');
                let fam_key = sanitize_token_name(clean_f);
                if seen_families.insert(fam_key.clone()) {
                    font_family_map.insert(
                        fam_key.clone(),
                        json!({
                            "$type": "fontFamily",
                            "$value": clean_f
                        }),
                    );
                }

                let size = s.get("fontSize").or_else(|| s.get("size"));
                if let Some(sz) = size.and_then(to_dtcg_dimension) {
                    let weight = s
                        .get("fontWeight")
                        .or_else(|| s.get("weight"))
                        .and_then(|w| {
                            w.as_u64()
                                .or_else(|| w.as_str().and_then(|s| s.parse().ok()))
                        })
                        .unwrap_or(400);

                    let line_height = s
                        .get("lineHeight")
                        .and_then(|lh| {
                            lh.as_f64()
                                .or_else(|| lh.as_str().and_then(|s| s.parse().ok()))
                        })
                        .unwrap_or(1.5);

                    let context_name = s
                        .get("context")
                        .and_then(Value::as_str)
                        .map(sanitize_token_name)
                        .unwrap_or_else(|| format!("text-{}", idx + 1));

                    style_map.insert(
                        context_name,
                        json!({
                            "$type": "typography",
                            "$value": {
                                "fontFamily": format!("{{typography.font-family.{fam_key}}}"),
                                "fontSize": sz,
                                "fontWeight": weight,
                                "lineHeight": line_height,
                                "letterSpacing": { "value": 0, "unit": "px" }
                            }
                        }),
                    );
                }
            }
        }
    }

    if !font_family_map.is_empty() {
        typo_map.insert("font-family".to_string(), Value::Object(font_family_map));
    }
    if !style_map.is_empty() {
        typo_map.insert("style".to_string(), Value::Object(style_map));
    }
    if !typo_map.is_empty() {
        dtcg.insert("typography".to_string(), Value::Object(typo_map));
    }

    // 4. Spacing tokens
    let mut spacing_map = Map::new();
    if let Some(scale) = system.pointer("/spacing/scale").and_then(Value::as_array) {
        for (idx, item) in scale.iter().take(16).enumerate() {
            if let Some(dim) = to_dtcg_dimension(item) {
                spacing_map.insert(
                    format!("spacing-{}", idx + 1),
                    json!({
                        "$type": "dimension",
                        "$value": dim
                    }),
                );
            }
        }
    } else if let Some(common) = system
        .pointer("/spacing/commonValues")
        .and_then(Value::as_array)
    {
        for (idx, item) in common.iter().take(16).enumerate() {
            if let Some(dim) = to_dtcg_dimension(item) {
                spacing_map.insert(
                    format!("spacing-{}", idx + 1),
                    json!({
                        "$type": "dimension",
                        "$value": dim
                    }),
                );
            }
        }
    }
    if !spacing_map.is_empty() {
        dtcg.insert("spacing".to_string(), Value::Object(spacing_map));
    }

    // 5. Border radius tokens
    let mut radius_map = Map::new();
    if let Some(radii_arr) = system
        .pointer("/borderRadius/values")
        .or_else(|| system.get("radii"))
        .or_else(|| system.get("borderRadius"))
        .and_then(Value::as_array)
    {
        for (idx, item) in radii_arr.iter().take(8).enumerate() {
            let val = item.get("value").unwrap_or(item);
            if let Some(dim) = to_dtcg_dimension(val) {
                radius_map.insert(
                    format!("radius-{}", idx + 1),
                    json!({
                        "$type": "dimension",
                        "$value": dim
                    }),
                );
            }
        }
    }
    if !radius_map.is_empty() {
        dtcg.insert("radius".to_string(), Value::Object(radius_map));
    }

    // 6. Shadow tokens
    let mut shadow_map = Map::new();
    if let Some(shadow_arr) = system.get("shadows").and_then(Value::as_array) {
        for (idx, entry) in shadow_arr.iter().take(6).enumerate() {
            let shadow_str = entry
                .get("shadow")
                .or_else(|| entry.get("value"))
                .and_then(Value::as_str);
            if let Some(sh) = shadow_str {
                let mut layers: Vec<Value> = designflare_color::shadow_parse::parse_shadow(sh)
                    .into_iter()
                    .filter_map(|layer| {
                        // An omitted CSS color inherits currentColor, which this export cannot infer.
                        let normalized =
                            designflare_color::color_parse::normalize_css_color(&layer.color?)?;
                        let mut color = hex_to_dtcg_color(&normalized.hex);
                        color.alpha = (normalized.alpha < 1.0).then_some(normalized.alpha);
                        Some(json!({
                            "offsetX": to_dtcg_dimension(&json!(layer.offset_x))?,
                            "offsetY": to_dtcg_dimension(&json!(layer.offset_y))?,
                            "blur": to_dtcg_dimension(&json!(layer.blur))?,
                            "spread": to_dtcg_dimension(&json!(layer.spread))?,
                            "color": color,
                            "inset": layer.inset
                        }))
                    })
                    .collect();
                let value = match layers.len() {
                    0 => continue,
                    1 => layers.remove(0),
                    _ => Value::Array(layers),
                };
                shadow_map.insert(
                    format!("shadow-{}", idx + 1),
                    json!({
                        "$type": "shadow",
                        "$value": value
                    }),
                );
            }
        }
    }
    if !shadow_map.is_empty() {
        dtcg.insert("shadow".to_string(), Value::Object(shadow_map));
    }

    Value::Object(dtcg)
}

/// Converts to Figma Tokens Studio format with `$themes` and token sets.
pub fn to_figma_tokens_studio(system: &Value) -> Value {
    let dtcg_tokens = to_dtcg_tokens(system);

    json!({
        "global": dtcg_tokens,
        "$themes": [
            {
                "id": "light-default",
                "name": "Default Light",
                "selectedTokenSets": {
                    "global": "enabled"
                }
            }
        ],
        "$metadata": {
            "tokenSetOrder": ["global"]
        }
    })
}

/// Converts to Figma Variables REST API import payload format.
pub fn to_figma_variables_manifest(system: &Value) -> Value {
    let mut color_vars = Vec::new();
    let mut number_vars = Vec::new();
    let mut string_vars = Vec::new();

    // Primary & Semantic colors
    if let Some(semantic) = system
        .pointer("/colors/semantic")
        .and_then(Value::as_object)
    {
        for (k, v) in semantic {
            let color_str = v
                .as_str()
                .or_else(|| v.get("color").and_then(Value::as_str));
            if let Some(c) = color_str {
                let dtcg_col = hex_to_dtcg_color(c);
                let r = dtcg_col.components.first().copied().unwrap_or(0.0);
                let g = dtcg_col.components.get(1).copied().unwrap_or(0.0);
                let b = dtcg_col.components.get(2).copied().unwrap_or(0.0);

                color_vars.push(json!({
                    "name": format!("color/{}", sanitize_token_name(k)),
                    "resolvedType": "COLOR",
                    "valuesByMode": {
                        "mode-1": { "r": r, "g": g, "b": b, "a": dtcg_col.alpha.unwrap_or(1.0) }
                    }
                }));
            }
        }
    }

    // Spacing numbers
    if let Some(scale) = system
        .pointer("/spacing/commonValues")
        .or_else(|| system.pointer("/spacing/scale"))
        .and_then(Value::as_array)
    {
        for (idx, item) in scale.iter().take(12).enumerate() {
            if let Some(dim) = to_dtcg_dimension(item) {
                number_vars.push(json!({
                    "name": format!("spacing/{}", idx + 1),
                    "resolvedType": "FLOAT",
                    "valuesByMode": {
                        // Figma FLOAT dimensions use pixels; rem follows the existing 16px root convention.
                        "mode-1": if dim.unit == "rem" { dim.value * 16.0 } else { dim.value }
                    }
                }));
            }
        }
    }

    // Radii numbers
    if let Some(radii_arr) = system
        .pointer("/borderRadius/values")
        .or_else(|| system.get("radii"))
        .or_else(|| system.get("borderRadius"))
        .and_then(Value::as_array)
    {
        for (idx, item) in radii_arr.iter().take(6).enumerate() {
            let val = item.get("value").unwrap_or(item);
            if let Some(dim) = to_dtcg_dimension(val) {
                number_vars.push(json!({
                    "name": format!("radius/{}", idx + 1),
                    "resolvedType": "FLOAT",
                    "valuesByMode": {
                        "mode-1": if dim.unit == "rem" { dim.value * 16.0 } else { dim.value }
                    }
                }));
            }
        }
    }

    // Fonts
    if let Some(styles) = system
        .pointer("/typography/styles")
        .and_then(Value::as_array)
    {
        for (idx, s) in styles.iter().take(4).enumerate() {
            if let Some(fam) = s
                .get("fontFamily")
                .or_else(|| s.get("family"))
                .and_then(Value::as_str)
            {
                string_vars.push(json!({
                    "name": format!("typography/family-{}", idx + 1),
                    "resolvedType": "STRING",
                    "valuesByMode": {
                        "mode-1": fam
                    }
                }));
            }
        }
    }

    json!({
        "variableCollections": [
            {
                "name": "Designflare Design System",
                "initialModeId": "mode-1",
                "modes": [
                    { "modeId": "mode-1", "name": "Value" }
                ]
            }
        ],
        "variables": {
            "colors": color_vars,
            "numbers": number_vars,
            "strings": string_vars
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_css_colors_normalize_without_inventing_unresolved_colors() {
        let exported = to_dtcg_tokens(&json!({"shadows": [
            {"shadow": "1px 2px 3px blue"},
            {"shadow": "1px 2px 3px color(srgb 1 0 0 / 0.5)"},
            {"shadow": "1px 2px 3px currentColor"},
            {"shadow": "1px 2px 3px unsupported-color"}
        ]}));
        let blue = &exported["shadow"]["shadow-1"]["$value"]["color"];
        assert_eq!(blue["components"], json!([0.0, 0.0, 1.0]));
        assert_eq!(blue["hex"], "#0000ff");
        assert!(blue.get("alpha").is_none());
        let red = &exported["shadow"]["shadow-2"]["$value"]["color"];
        assert_eq!(red["components"], json!([1.0, 0.0, 0.0]));
        assert_eq!(red["hex"], "#ff0000");
        assert_eq!(red["alpha"], 0.5);
        assert!(exported["shadow"].get("shadow-3").is_none());
        assert!(exported["shadow"].get("shadow-4").is_none());
    }

    #[test]
    fn native_extraction_values_reach_figma_exports() {
        let mut input: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/legacy/extraction-synthetic.sample.json"
        ))
        .unwrap();
        input["colors"]["semantic"]["background"] = json!("#ffffff");
        input["typography"]["styles"] = json!([
            {"family": "Atkinson Hyperlegible", "size": "37px", "weight": "650", "context": "heading"}
        ]);
        input["spacing"]["commonValues"] = json!([
            {"numericValue": 23.5, "display": "23.5px"}, {"px": "41px"}, {"display": "2rem"}
        ]);
        input["borderRadius"]["values"] = json!([{"value": "13px"}]);
        input["shadows"] = json!([{"shadow": "inset 3px 7px 11px 2px #12345680"}]);
        let native: designflare_model::model::BrandingResult =
            serde_json::from_value(input).unwrap();
        let serialized = serde_json::to_value(native).unwrap();
        let manifest = to_figma_variables_manifest(&serialized);
        let numbers = manifest["variables"]["numbers"].as_array().unwrap();
        for (name, expected) in [
            ("spacing/1", 23.5),
            ("spacing/2", 41.0),
            ("spacing/3", 32.0),
            ("radius/1", 13.0),
        ] {
            let token = numbers.iter().find(|v| v["name"] == name).unwrap();
            assert_eq!(token["valuesByMode"]["mode-1"], expected);
        }
        assert_eq!(
            manifest["variables"]["strings"][0]["valuesByMode"]["mode-1"],
            "Atkinson Hyperlegible"
        );
        let studio = to_figma_tokens_studio(&serialized);
        assert_eq!(
            studio["global"]["spacing"]["spacing-1"]["$value"]["value"],
            23.5
        );
        assert_eq!(
            studio["global"]["radius"]["radius-1"]["$value"]["value"],
            13.0
        );
        assert_eq!(
            studio["global"]["typography"]["style"]["heading"]["$value"]["fontSize"]["value"],
            37.0
        );
        assert_eq!(
            studio["global"]["typography"]["style"]["heading"]["$value"]["fontWeight"],
            650
        );
        let shadow = &studio["global"]["shadow"]["shadow-1"]["$value"];
        assert_eq!(shadow["offsetX"]["value"], 3.0);
        assert_eq!(shadow["offsetY"]["value"], 7.0);
        assert_eq!(shadow["blur"]["value"], 11.0);
        assert_eq!(shadow["spread"]["value"], 2.0);
        assert_eq!(shadow["inset"], true);
        assert_eq!(shadow["color"]["hex"], "#123456");
    }

    fn sample_system() -> Value {
        json!({
            "url": "https://material.io",
            "colors": {
                "semantic": {
                    "primary": "#6200EE",
                    "secondary": "#03DAC6",
                    "background": "#FFFFFF",
                    "surface": "rgba(255, 255, 255, 0.85)"
                },
                "palette": [
                    { "color": "#6200EE", "confidence": "high" },
                    { "color": "#03DAC6", "confidence": "high" },
                    { "color": "#B00020", "confidence": "medium" }
                ]
            },
            "typography": {
                "styles": [
                    { "fontFamily": "Roboto, sans-serif", "fontSize": "16px", "fontWeight": 400, "context": "body" },
                    { "fontFamily": "Roboto", "fontSize": "2.125rem", "fontWeight": "700", "context": "heading" }
                ]
            },
            "spacing": {
                "scale": [4, 8, 16, 24, 32, 48]
            },
            "radii": [
                { "value": "4px" },
                { "value": "8px" }
            ],
            "shadows": [
                { "shadow": "0 2px 4px rgba(0,0,0,0.1)" }
            ]
        })
    }

    #[test]
    fn hex_to_dtcg_color_converts_correctly() {
        let col = hex_to_dtcg_color("#6200EE");
        assert_eq!(col.color_space, "srgb");
        assert_eq!(col.components.len(), 3);
        assert!((col.components[0] - 0.384).abs() < 0.05);
        assert_eq!(col.hex, "#6200ee");
        assert!(col.alpha.is_none());

        let col_rgba = hex_to_dtcg_color("rgba(0, 0, 0, 0.5)");
        assert_eq!(col_rgba.alpha, Some(0.5));
    }

    #[test]
    fn to_dtcg_dimension_parses_px_and_rem() {
        let d_px = to_dtcg_dimension(&json!("16px")).unwrap();
        assert_eq!(d_px.value, 16.0);
        assert_eq!(d_px.unit, "px");

        let d_rem = to_dtcg_dimension(&json!("1.5rem")).unwrap();
        assert_eq!(d_rem.value, 1.5);
        assert_eq!(d_rem.unit, "rem");

        let d_num = to_dtcg_dimension(&json!(24)).unwrap();
        assert_eq!(d_num.value, 24.0);
        assert_eq!(d_num.unit, "px");
    }

    #[test]
    fn to_dtcg_tokens_generates_valid_w3c_format() {
        let sys = sample_system();
        let dtcg = to_dtcg_tokens(&sys);

        assert!(dtcg["$extensions"]["org.designflare"].is_object());
        assert!(dtcg["color"]["semantic"]["primary"]["$type"] == "color");
        assert!(dtcg["typography"]["font-family"]["roboto"]["$type"] == "fontFamily");
        assert!(dtcg["spacing"]["spacing-1"]["$type"] == "dimension");
        assert!(dtcg["radius"]["radius-1"]["$type"] == "dimension");
        assert!(dtcg["shadow"]["shadow-1"]["$type"] == "shadow");
    }

    #[test]
    fn figma_tokens_studio_and_variables_manifest_structure() {
        let sys = sample_system();
        let figma_studio = to_figma_tokens_studio(&sys);
        assert!(figma_studio["global"].is_object());
        assert!(figma_studio["$themes"].is_array());

        let figma_vars = to_figma_variables_manifest(&sys);
        assert!(figma_vars["variableCollections"].is_array());
        assert!(figma_vars["variables"]["colors"].is_array());
        assert!(figma_vars["variables"]["numbers"].is_array());
    }
}
