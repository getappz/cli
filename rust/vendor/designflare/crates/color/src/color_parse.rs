//! Rust port of the pinned Dembrandt CSS Color 4 parser and gamut mapping.
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: f64,
}
static DATA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/color-data.json"))
        .expect("generated color constants")
});
pub fn matrix(name: &str, v: [f64; 3]) -> [f64; 3] {
    let m = &DATA[name];
    std::array::from_fn(|i| {
        m[i][0].as_f64().unwrap() * v[0]
            + m[i][1].as_f64().unwrap() * v[1]
            + m[i][2].as_f64().unwrap() * v[2]
    })
}
pub fn linear(c: f64) -> f64 {
    let a = c.abs();
    if a <= 0.04045 {
        c / 12.92
    } else {
        c.signum() * ((a + 0.055) / 1.055).powf(2.4)
    }
}
fn gamma(c: f64) -> f64 {
    let a = c.abs();
    if a <= 0.0031308 {
        c * 12.92
    } else {
        c.signum() * (1.055 * a.powf(1.0 / 2.4) - 0.055)
    }
}
pub fn oklab([r, g, b]: [f64; 3]) -> [f64; 3] {
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    [
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    ]
}
pub fn from_oklab(l: f64, a: f64, b: f64) -> [f64; 3] {
    let ll = (l + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (l - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (l - 0.0894841775 * a - 1.2914855480 * b).powi(3);
    [
        4.0767416621 * ll - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * ll + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * ll - 0.7034186147 * m + 1.7076147010 * s,
    ]
}
fn in_gamut(rgb: [f64; 3]) -> bool {
    rgb.iter().all(|&c| (-0.000075..=1.000075).contains(&c))
}
fn encode(rgb: [f64; 3]) -> [u8; 3] {
    rgb.map(|c| (gamma(c).clamp(0.0, 1.0) * 255.0).round() as u8)
}
pub fn gamut_map(rgb: [f64; 3]) -> [u8; 3] {
    if in_gamut(rgb) {
        return encode(rgb);
    }
    let ok = oklab(rgb);
    if ok[0] >= 1.0 {
        return [255; 3];
    }
    if ok[0] <= 0.0 {
        return [0; 3];
    }
    let chroma = (ok[1] * ok[1] + ok[2] * ok[2]).sqrt();
    let a = if chroma == 0.0 { 0.0 } else { ok[1] / chroma };
    let b = if chroma == 0.0 { 0.0 } else { ok[2] / chroma };
    let (mut min, mut max, mut min_in_gamut, mut current) = (0.0, chroma, true, rgb);
    while max - min > 0.0001 {
        let mid = (min + max) / 2.0;
        current = from_oklab(ok[0], a * mid, b * mid);
        if min_in_gamut && in_gamut(current) {
            min = mid;
        } else {
            let clipped = current.map(|c| c.clamp(0.0, 1.0));
            let clipped_ok = oklab(clipped);
            let de = ((clipped_ok[0] - ok[0]).powi(2)
                + (clipped_ok[1] - a * mid).powi(2)
                + (clipped_ok[2] - b * mid).powi(2))
            .sqrt();
            if de < 0.02 {
                if 0.02 - de < 0.0001 {
                    return encode(clipped);
                }
                min_in_gamut = false;
                min = mid;
            } else {
                max = mid;
            }
        }
    }
    encode(current.map(|c| c.clamp(0.0, 1.0)))
}
fn numeric(raw: &str, percent: f64) -> Option<f64> {
    if raw == "none" {
        return Some(0.0);
    }
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:e[+-]?[0-9]+)?$").unwrap()
    });
    let (raw, is_percent) = raw.strip_suffix('%').map_or((raw, false), |s| (s, true));
    if !NUMBER.is_match(raw) {
        return None;
    }
    let mut v = raw.parse::<f64>().ok()?;
    if is_percent {
        v = (v / 100.0) * percent;
    }
    v.is_finite().then_some(v)
}
fn hue(raw: &str) -> Option<f64> {
    if raw == "none" {
        return Some(0.0);
    }
    static HUE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:e[+-]?[0-9]+)?)(deg|rad|grad|turn)?$")
            .unwrap()
    });
    let parts = HUE.captures(raw)?;
    let scale = match parts.get(2).map(|m| m.as_str()) {
        Some("rad") => 180.0 / std::f64::consts::PI,
        Some("grad") => 0.9,
        Some("turn") => 360.0,
        _ => 1.0,
    };
    numeric(&parts[1], 1.0).map(|n| n * scale)
}
fn hsl(h: f64, s: f64, l: f64) -> [u8; 3] {
    let (s, l) = (s.clamp(0.0, 1.0), l.clamp(0.0, 1.0));
    let h = ((h % 360.0) + 360.0) % 360.0;
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let rgb = if h < 60.0 {
        [c, x, 0.0]
    } else if h < 120.0 {
        [x, c, 0.0]
    } else if h < 180.0 {
        [0.0, c, x]
    } else if h < 240.0 {
        [0.0, x, c]
    } else if h < 300.0 {
        [x, 0.0, c]
    } else {
        [c, 0.0, x]
    };
    rgb.map(|c| ((c + m) * 255.0).round() as u8)
}
fn lab_linear(l: f64, a: f64, b: f64) -> [f64; 3] {
    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    let inv = |v: f64| {
        if v * v * v > 0.008856 {
            v * v * v
        } else {
            (116.0 * v - 16.0) / 903.3
        }
    };
    matrix(
        "XYZ_D65_TO_LINEAR_SRGB",
        matrix(
            "XYZ_D50_TO_D65",
            [inv(fx) * 0.96422, inv(fy), inv(fz) * 0.82521],
        ),
    )
}
pub fn parse_css_color(input: &str) -> Option<RgbaColor> {
    let input = input.trim();
    if let Some(hex) = input.strip_prefix('#') {
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let raw = match hex.len() {
            3 | 4 => hex.chars().flat_map(|c| [c, c]).collect::<String>(),
            6 | 8 => hex.to_string(),
            _ => return None,
        };
        let pair = |i| u8::from_str_radix(&raw[i..i + 2], 16).ok();
        return Some(RgbaColor {
            r: pair(0)?,
            g: pair(2)?,
            b: pair(4)?,
            a: if raw.len() == 8 {
                pair(6)? as f64 / 255.0
            } else {
                1.0
            },
        });
    }
    let lower = input.to_ascii_lowercase();
    if lower == "transparent" {
        return Some(RgbaColor {
            r: 0,
            g: 0,
            b: 0,
            a: 0.0,
        });
    }
    if let Some(hex) = DATA["NAMED_COLORS"].get(&lower).and_then(Value::as_str) {
        return parse_css_color(&format!("#{hex}"));
    }
    static FUNCTION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([a-z-]+)\(\s*([^)]*)\s*\)$").unwrap());
    let captures = FUNCTION.captures(&lower)?;
    let name = &captures[1];
    let body = captures[2].trim();
    let (channels, alpha): (Vec<&str>, Option<&str>) = if body.contains(',') {
        let parts: Vec<_> = body.split(',').map(str::trim).collect();
        if parts.iter().any(|s| s.is_empty()) {
            return None;
        }
        match parts.len() {
            3 => (parts, None),
            4 => (parts[..3].to_vec(), Some(parts[3])),
            _ => return None,
        }
    } else {
        let parts: Vec<_> = body.split('/').collect();
        if parts.len() > 2 {
            return None;
        }
        let alpha = parts.get(1).map(|s| s.trim());
        if alpha == Some("") {
            return None;
        }
        (parts[0].split_whitespace().collect(), alpha)
    };
    let alpha = alpha
        .map_or(Some(1.0), |a| numeric(a, 1.0))?
        .clamp(0.0, 1.0);
    if channels.len() != if name == "color" { 4 } else { 3 } {
        return None;
    }
    let n = |i: usize, p: f64| numeric(channels[i], p);
    let percent = |i: usize| {
        let v = n(i, 1.0)?;
        Some(if channels[i].ends_with('%') || channels[i] == "none" {
            v
        } else {
            v / 100.0
        })
    };
    let rgb = match name {
        "rgb" | "rgba" => {
            [n(0, 255.0)?, n(1, 255.0)?, n(2, 255.0)?].map(|n| n.round().clamp(0.0, 255.0) as u8)
        }
        "hsl" | "hsla" => hsl(hue(channels[0])?, percent(1)?, percent(2)?),
        "hwb" => {
            let h = hue(channels[0])?;
            let (w, b) = (percent(1)?.clamp(0.0, 1.0), percent(2)?.clamp(0.0, 1.0));
            if w + b >= 1.0 {
                [(w / (w + b) * 255.0).round() as u8; 3]
            } else {
                hsl(h, 1.0, 0.5)
                    .map(|c| ((c as f64 / 255.0 * (1.0 - w - b) + w) * 255.0).round() as u8)
            }
        }
        "oklab" => gamut_map(from_oklab(
            n(0, 1.0)?.clamp(0.0, 1.0),
            n(1, 0.4)?,
            n(2, 0.4)?,
        )),
        "oklch" => {
            let l = n(0, 1.0)?.clamp(0.0, 1.0);
            let c = n(1, 0.4)?.max(0.0);
            let h = hue(channels[2])?.to_radians();
            gamut_map(from_oklab(l, c * h.cos(), c * h.sin()))
        }
        "lab" => gamut_map(lab_linear(
            n(0, 100.0)?.clamp(0.0, 100.0),
            n(1, 125.0)?,
            n(2, 125.0)?,
        )),
        "lch" => {
            let l = n(0, 100.0)?.clamp(0.0, 100.0);
            let c = n(1, 150.0)?.max(0.0);
            let h = hue(channels[2])?.to_radians();
            gamut_map(lab_linear(l, c * h.cos(), c * h.sin()))
        }
        "color" => {
            let v = [n(1, 1.0)?, n(2, 1.0)?, n(3, 1.0)?];
            let lin = match channels[0] {
                "srgb" => v.map(linear),
                "srgb-linear" => v,
                "display-p3" => matrix(
                    "XYZ_D65_TO_LINEAR_SRGB",
                    matrix("LINEAR_P3_TO_XYZ_D65", v.map(linear)),
                ),
                "xyz" | "xyz-d65" => matrix("XYZ_D65_TO_LINEAR_SRGB", v),
                "xyz-d50" => matrix("XYZ_D65_TO_LINEAR_SRGB", matrix("XYZ_D50_TO_D65", v)),
                _ => return None,
            };
            gamut_map(lin)
        }
        _ => return None,
    };
    Some(RgbaColor {
        r: rgb[0],
        g: rgb[1],
        b: rgb[2],
        a: alpha,
    })
}
pub fn js_number(n: f64) -> String {
    if !n.is_finite() {
        return match n {
            n if n.is_nan() => "NaN",
            n if n > 0.0 => "Infinity",
            _ => "-Infinity",
        }
        .into();
    }
    if n == 0.0 {
        return "0".into();
    }
    if (0.000001..1e21).contains(&n.abs()) {
        return n.to_string();
    }
    let raw = format!("{n:e}");
    if let Some((m, e)) = raw.split_once('e')
        && !e.starts_with('-')
    {
        return format!("{m}e+{e}");
    }
    raw
}
pub fn serialize_hex(c: &RgbaColor) -> String {
    let base = format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b);
    if c.a >= 1.0 {
        base
    } else {
        format!("{base}{:02x}", (c.a.clamp(0.0, 1.0) * 255.0).round() as u8)
    }
}
pub fn serialize_rgb(c: &RgbaColor) -> String {
    if c.a >= 1.0 {
        format!("rgb({}, {}, {})", c.r, c.g, c.b)
    } else {
        format!(
            "rgba({}, {}, {}, {})",
            c.r,
            c.g,
            c.b,
            js_number((c.a.clamp(0.0, 1.0) * 10000.0).round() / 10000.0)
        )
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedColor {
    pub hex: String,
    pub legacy: String,
    pub alpha: f64,
}
pub fn normalize_css_color(input: &str) -> Option<NormalizedColor> {
    let c = parse_css_color(input)?;
    Some(NormalizedColor {
        hex: serialize_hex(&RgbaColor { a: 1.0, ..c }),
        legacy: serialize_rgb(&c),
        alpha: c.a,
    })
}

#[cfg(test)]
mod js_number_tests {
    use super::js_number;

    #[test]
    fn non_finite_values_print_like_javascript() {
        assert_eq!(js_number(f64::INFINITY), "Infinity");
        assert_eq!(js_number(f64::NEG_INFINITY), "-Infinity");
        assert_eq!(js_number(f64::NAN), "NaN");
    }

    #[test]
    fn finite_values_keep_javascript_formatting() {
        assert_eq!(js_number(0.0), "0");
        assert_eq!(js_number(-0.0), "0");
        assert_eq!(js_number(12.5), "12.5");
        assert_eq!(js_number(1e21), "1e+21");
        assert_eq!(js_number(1e-7), "1e-7");
    }
}
