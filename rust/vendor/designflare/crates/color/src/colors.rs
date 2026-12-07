use crate::color_parse::{self, RgbaColor, js_number};
use designflare_model::model::{PaletteColor, Presence};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::LazyLock;

/// WCAG 2.1 relative luminance of an sRGB colour with channels in 0..=1, as defined in
/// <https://www.w3.org/TR/WCAG21/#dfn-relative-luminance> (note its 0.03928 threshold).
fn wcag_luminance(srgb: [f64; 3]) -> f64 {
    let channel = |c: f64| {
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(srgb[0]) + 0.7152 * channel(srgb[1]) + 0.0722 * channel(srgb[2])
}

/// WCAG 2.1 contrast ratio (1:1 to 21:1): <https://www.w3.org/TR/WCAG21/#dfn-contrast-ratio>.
fn wcag_ratio(fg: [f64; 3], bg: [f64; 3]) -> f64 {
    let (l1, l2) = (wcag_luminance(fg), wcag_luminance(bg));
    (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Lch {
    pub l: f64,
    pub c: f64,
    pub h: f64,
}
fn xyz([r, g, b]: [f64; 3]) -> [f64; 3] {
    [
        0.4124564 * r + 0.3575761 * g + 0.1804375 * b,
        0.2126729 * r + 0.7151522 * g + 0.0721750 * b,
        0.0193339 * r + 0.1191920 * g + 0.9503041 * b,
    ]
}
fn lab(xyz: [f64; 3], white: [f64; 3]) -> [f64; 3] {
    let f = |t: f64| {
        if t > 0.008856 {
            t.cbrt()
        } else {
            (903.3 * t + 16.0) / 116.0
        }
    };
    let [x, y, z] = std::array::from_fn(|i| f(xyz[i] / white[i]));
    [116.0 * y - 16.0, 500.0 * (x - y), 200.0 * (y - z)]
}
fn lch([l, a, b]: [f64; 3]) -> Lch {
    let mut h = b.atan2(a).to_degrees();
    if h < 0.0 {
        h += 360.0
    }
    Lch {
        l,
        c: (a * a + b * b).sqrt(),
        h,
    }
}
fn linear_rgb(r: f64, g: f64, b: f64) -> [f64; 3] {
    [r, g, b].map(|c| color_parse::linear(c / 255.0))
}
pub fn rgb_to_lab(r: f64, g: f64, b: f64) -> [f64; 3] {
    lab(xyz(linear_rgb(r, g, b)), [0.95047, 1.0, 1.08883])
}
pub fn rgb_to_lch(r: f64, g: f64, b: f64) -> Lch {
    lch(lab(
        color_parse::matrix("XYZ_D65_TO_D50", xyz(linear_rgb(r, g, b))),
        [0.96422, 1.0, 0.82521],
    ))
}
pub fn rgb_to_oklch(r: f64, g: f64, b: f64) -> Lch {
    lch(color_parse::oklab(linear_rgb(r, g, b)))
}
pub fn oklch_to_rgb(lch: Lch) -> [u8; 3] {
    let rad = lch.h.to_radians();
    let a = lch.c * rad.cos();
    let b = lch.c * rad.sin();
    color_parse::gamut_map(color_parse::from_oklab(lch.l, a, b))
}
pub fn oklch_to_hex(lch: Lch) -> String {
    let [r, g, b] = oklch_to_rgb(lch);
    format!("#{r:02x}{g:02x}{b:02x}")
}
pub fn parse_to_oklch(input: &str) -> Option<Lch> {
    let rgba = color_parse::parse_css_color(input)?;
    Some(rgb_to_oklch(rgba.r as f64, rgba.g as f64, rgba.b as f64))
}
pub fn format_lch(value: Lch, alpha: Option<f64>) -> String {
    let l = (value.l * 1000.0).round() / 1000.0;
    let c = (value.c * 1000.0).round() / 1000.0;
    let h = if c == 0.0 {
        0.0
    } else {
        (value.h * 1000.0).round() / 1000.0
    };
    let suffix = alpha
        .filter(|a| *a < 1.0)
        .map(|a| format!(" / {}", js_number(a)))
        .unwrap_or_default();
    format!(
        "lch({}% {} {}{})",
        js_number(l),
        js_number(c),
        js_number(h),
        suffix
    )
}
pub fn format_oklch(value: Lch, alpha: Option<f64>) -> String {
    let l = (value.l * 1_000_000.0).round() / 10000.0;
    let c = (value.c * 100000.0).round() / 100000.0;
    let h = if c == 0.0 {
        0.0
    } else {
        (value.h * 1000.0).round() / 1000.0
    };
    let suffix = alpha
        .filter(|a| *a < 1.0)
        .map(|a| format!(" / {}", js_number(a)))
        .unwrap_or_default();
    format!(
        "oklch({}% {} {}{})",
        js_number(l),
        js_number(c),
        js_number(h),
        suffix
    )
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertedColor {
    pub hex: String,
    pub rgb: String,
    pub lch: String,
    pub oklch: String,
    pub has_alpha: bool,
}
pub fn convert_color(input: &str) -> Option<ConvertedColor> {
    let c = color_parse::parse_css_color(input)?;
    let a = (c.a < 1.0).then_some(c.a);
    let rgb = if c.a < 1.0 {
        format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, js_number(c.a))
    } else {
        color_parse::serialize_rgb(&c)
    };
    Some(ConvertedColor {
        hex: color_parse::serialize_hex(&RgbaColor { a: 1.0, ..c }),
        rgb,
        lch: format_lch(rgb_to_lch(c.r as f64, c.g as f64, c.b as f64), a),
        oklch: format_oklch(rgb_to_oklch(c.r as f64, c.g as f64, c.b as f64), a),
        has_alpha: c.a < 1.0,
    })
}
pub const COLOR_FORMATS: [&str; 5] = ["hex", "rgb", "oklch", "lch", "source"];
pub fn is_color_format(value: &str) -> bool {
    COLOR_FORMATS.contains(&value)
}
pub fn format_color(input: &str, format: &str) -> String {
    if format == "source" {
        return input.into();
    }
    let Some(c) = convert_color(input) else {
        return input.into();
    };
    match format {
        "hex" => c.hex,
        "rgb" => c.rgb,
        "lch" => c.lch,
        "oklch" => c.oklch,
        _ => input.into(),
    }
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LegacyRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub a: Option<f64>,
}
pub fn hex_to_rgb(input: &str) -> Option<LegacyRgb> {
    let raw = input.strip_prefix('#')?;
    if ![3, 6, 8].contains(&raw.len()) {
        return None;
    }
    let c = color_parse::parse_css_color(input)?;
    Some(LegacyRgb {
        r: c.r,
        g: c.g,
        b: c.b,
        a: (raw.len() == 8).then_some(c.a),
    })
}
pub fn to_hex_color(input: &str) -> Option<String> {
    let s = input.trim();
    if let Some(c) = hex_to_rgb(s)
        && (s.len() == 4 || s.len() == 7)
    {
        return Some(format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b));
    }
    static RGB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)rgba?\(\s*([0-9]+)\s*,\s*([0-9]+)\s*,\s*([0-9]+)").unwrap()
    });
    let m = RGB.captures(s)?;
    let channel = |i| {
        m.get(i)?
            .as_str()
            .parse::<f64>()
            .ok()
            .map(|v| v.clamp(0.0, 255.0) as u8)
    };
    Some(format!(
        "#{:02x}{:02x}{:02x}",
        channel(1)?,
        channel(2)?,
        channel(3)?
    ))
}
pub fn relative_luminance(input: &str) -> Option<f64> {
    let c = hex_to_rgb(input)?;
    let rgb = linear_rgb(c.r as f64, c.g as f64, c.b as f64);
    Some(0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2])
}
pub fn contrast_ratio(a: &str, b: &str) -> Option<f64> {
    let (a, b) = (
        hex_to_rgb(&to_hex_color(a)?)?,
        hex_to_rgb(&to_hex_color(b)?)?,
    );
    Some(wcag_ratio(
        [a.r, a.g, a.b].map(|n| n as f64 / 255.0),
        [b.r, b.g, b.b].map(|n| n as f64 / 255.0),
    ))
}
pub fn hsl_chroma(input: &str) -> f64 {
    if input.len() != 7 {
        return 0.0;
    }
    let Some(c) = hex_to_rgb(input) else {
        return 0.0;
    };
    let (r, g, b) = (c.r as f64 / 255.0, c.g as f64 / 255.0, c.b as f64 / 255.0);
    let hi = r.max(g).max(b);
    let lo = r.min(g).min(b);
    let l = (hi + lo) / 2.0;
    if hi == lo || !(0.08..=0.92).contains(&l) {
        0.0
    } else if l > 0.5 {
        (hi - lo) / (2.0 - hi - lo)
    } else {
        (hi - lo) / (hi + lo)
    }
}
pub fn delta_e(a: &str, b: &str) -> f64 {
    let (Some(a), Some(b)) = (hex_to_rgb(a), hex_to_rgb(b)) else {
        return 999.0;
    };
    let a = rgb_to_lab(a.r as f64, a.g as f64, a.b as f64);
    let b = rgb_to_lab(b.r as f64, b.g as f64, b.b as f64);
    a.iter()
        .zip(b)
        .map(|(a, b)| (a - b).powi(2))
        .sum::<f64>()
        .sqrt()
}
fn flexible_lab(input: &str) -> Option<[f64; 3]> {
    if let Some(hex) = hex_to_rgb(input) {
        return Some(rgb_to_lab(hex.r as f64, hex.g as f64, hex.b as f64));
    }
    static RGB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)rgba?\(\s*([0-9]+)\s*,\s*([0-9]+)\s*,\s*([0-9]+)").unwrap()
    });
    let captures = RGB.captures(input)?;
    Some(rgb_to_lab(
        captures[1].parse().ok()?,
        captures[2].parse().ok()?,
        captures[3].parse().ok()?,
    ))
}
pub fn delta_e2000(a: &str, b: &str) -> f64 {
    if a == b {
        return 0.0;
    }
    let (Some(a), Some(b)) = (flexible_lab(a), flexible_lab(b)) else {
        return 100.0;
    };
    ciede2000(a, b)
}
pub fn ciede2000([l1, a1, b1]: [f64; 3], [l2, a2, b2]: [f64; 3]) -> f64 {
    let c1 = (a1 * a1 + b1 * b1).sqrt();
    let c2 = (a2 * a2 + b2 * b2).sqrt();
    let cab = (c1 + c2) / 2.0;
    let g = 0.5 * (1.0 - (cab.powi(7) / (cab.powi(7) + 25_f64.powi(7))).sqrt());
    let (a1p, a2p) = (a1 * (1.0 + g), a2 * (1.0 + g));
    let (c1p, c2p) = ((a1p * a1p + b1 * b1).sqrt(), (a2p * a2p + b2 * b2).sqrt());
    let angle = |b: f64, a: f64| {
        let h = b.atan2(a).to_degrees();
        if h < 0.0 { h + 360.0 } else { h }
    };
    let (h1p, h2p) = (angle(b1, a1p), angle(b2, a2p));
    let dlp = l2 - l1;
    let dcp = c2p - c1p;
    let dh = if c1p * c2p == 0.0 {
        0.0
    } else if (h2p - h1p).abs() <= 180.0 {
        h2p - h1p
    } else if h2p - h1p > 180.0 {
        h2p - h1p - 360.0
    } else {
        h2p - h1p + 360.0
    };
    let dhp = 2.0 * (c1p * c2p).sqrt() * (dh / 2.0).to_radians().sin();
    let lpm = (l1 + l2) / 2.0;
    let cpm = (c1p + c2p) / 2.0;
    let hpm = if c1p * c2p == 0.0 {
        h1p + h2p
    } else if (h1p - h2p).abs() <= 180.0 {
        (h1p + h2p) / 2.0
    } else if h1p + h2p < 360.0 {
        (h1p + h2p + 360.0) / 2.0
    } else {
        (h1p + h2p - 360.0) / 2.0
    };
    let t = 1.0 - 0.17 * (hpm - 30.0).to_radians().cos()
        + 0.24 * (2.0 * hpm).to_radians().cos()
        + 0.32 * (3.0 * hpm + 6.0).to_radians().cos()
        - 0.20 * (4.0 * hpm - 63.0).to_radians().cos();
    let sl = 1.0 + 0.015 * (lpm - 50.0).powi(2) / (20.0 + (lpm - 50.0).powi(2)).sqrt();
    let sc = 1.0 + 0.045 * cpm;
    let sh = 1.0 + 0.015 * cpm * t;
    let rc = 2.0 * (cpm.powi(7) / (cpm.powi(7) + 25_f64.powi(7))).sqrt();
    let theta = 30.0 * (-((hpm - 275.0) / 25.0).powi(2)).exp();
    let rt = -(2.0 * theta).to_radians().sin() * rc;
    ((dlp / sl).powi(2) + (dcp / sc).powi(2) + (dhp / sh).powi(2) + rt * (dcp / sc) * (dhp / sh))
        .sqrt()
}
pub fn is_large_scale(size: f64, weight: f64) -> bool {
    size >= 18.0 * (96.0 / 72.0) || (weight >= 700.0 && size >= 14.0 * (96.0 / 72.0))
}
pub fn wcag_verdict(ratio: f64, large: Option<bool>) -> Value {
    match large {
        None => json!({}),
        Some(large) => {
            let aa = if large { 3.0 } else { 4.5 };
            let aaa = if large { 4.5 } else { 7.0 };
            json!({"large":large,"requiredAA":aa,"passAA":ratio>=aa,"passAAA":ratio>=aaa})
        }
    }
}
pub fn grade_wcag_pair(pair: &Value) -> &'static str {
    if pair.get("passAA").is_none() {
        if pair["aaa"] == true {
            "AAA"
        } else if pair["aa"] == true {
            "AA"
        } else if pair["aaLarge"] == true {
            "AA-large"
        } else {
            "fail"
        }
    } else if pair["passAAA"] == true {
        "AAA"
    } else if pair["passAA"] != true {
        "fail"
    } else if pair["large"] == true {
        "AA-large"
    } else {
        "AA"
    }
}
pub fn passes_aa(pair: &Value) -> bool {
    pair.get("passAA")
        .and_then(Value::as_bool)
        .or_else(|| pair["aa"].as_bool())
        .unwrap_or(false)
}
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WcagContrastPair {
    pub fg: String,
    pub bg: String,
    pub ratio: f64,
    pub aa: bool,
    pub aa_large: bool,
    pub aaa: bool,
}
pub fn compute_wcag(palette: &[PaletteColor]) -> Vec<WcagContrastPair> {
    let colors: Vec<_> = palette
        .iter()
        .filter_map(|c| match &c.normalized {
            Presence::Value(s) if s.starts_with('#') => Some(s),
            _ => None,
        })
        .take(10)
        .collect();
    let mut pairs = vec![];
    for i in 0..colors.len() {
        for j in i + 1..colors.len() {
            let (Some(l1), Some(l2)) =
                (relative_luminance(colors[i]), relative_luminance(colors[j]))
            else {
                continue;
            };
            let ratio = (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05);
            let (fg, bg) = if l1 >= l2 {
                (colors[i], colors[j])
            } else {
                (colors[j], colors[i])
            };
            pairs.push(WcagContrastPair {
                fg: fg.clone(),
                bg: bg.clone(),
                ratio: (ratio * 100.0).round() / 100.0,
                aa: ratio >= 4.5,
                aa_large: ratio >= 3.0,
                aaa: ratio >= 7.0,
            });
        }
    }
    pairs.sort_by(|a, b| b.ratio.total_cmp(&a.ratio));
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oklch_round_trip() {
        // Red, Green, Blue, White, Black
        for hex in [
            "#ff0000", "#00ff00", "#0000ff", "#ffffff", "#000000", "#ff4800", "#0b5fff",
        ] {
            let oklch = parse_to_oklch(hex).expect("parsed");
            let back = oklch_to_hex(oklch);
            assert_eq!(back, hex, "failed roundtrip for {hex}");
        }
    }

    #[test]
    fn oklch_neutral_chroma_detection() {
        let white = parse_to_oklch("#ffffff").unwrap();
        let black = parse_to_oklch("#000000").unwrap();
        let gray = parse_to_oklch("#808080").unwrap();
        let light_gray = parse_to_oklch("#f0f0f0").unwrap();
        let red = parse_to_oklch("#ff0000").unwrap();
        let blue = parse_to_oklch("#0b5fff").unwrap();

        assert!(white.c < 0.01);
        assert!(black.c < 0.01);
        assert!(gray.c < 0.01);
        assert!(light_gray.c < 0.01);
        assert!(red.c > 0.15);
        assert!(blue.c > 0.15);
    }
}
