//! shadcn/ui theme slots (port of `lib/formatters/shadcn.ts`).
//!
//! A slot is written only when the page supplied a value; an omitted slot keeps shadcn's own
//! default rather than an invention that reads as measured once it is in the file. Input is the
//! ordered [`Json`] of `tailwind`, so a first-match walk sees keys in JavaScript order.
use super::tailwind::{J, Json, at, items, jstr, nullish, num, truthy};
use designflare_color::colors::{convert_color, relative_luminance};
use designflare_model::model::BrandingResult;
use designflare_tokens::drift::{JS_WS, js_trim};
use regex::Regex;
use serde_json::Value;
use std::cmp::Ordering;
use std::sync::LazyLock;

pub const SHADCN_SLOTS: [&str; 18] = [
    "background",
    "foreground",
    "card",
    "card-foreground",
    "popover",
    "popover-foreground",
    "primary",
    "primary-foreground",
    "secondary",
    "secondary-foreground",
    "muted",
    "muted-foreground",
    "accent",
    "accent-foreground",
    "destructive",
    "border",
    "input",
    "ring",
];

/// Colour notation for opaque slot values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShadcnFormat {
    #[default]
    Oklch,
    Hex,
    Rgb,
}

#[derive(Debug, Clone, Default)]
pub struct ShadcnOptions {
    pub version: Option<String>,
    /// `None` follows the extraction's `meta.darkMode`.
    pub dark: Option<bool>,
    pub format: ShadcnFormat,
}

/// Observed slots in the order they were assigned.
pub type Slots = Vec<(&'static str, String)>;

fn color_token(text: &str) -> Option<String> {
    static TOKEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(rgba?\([^)]*\)|#[0-9a-f]{3,8})").expect("constant"));
    TOKEN.captures(text).map(|c| c[1].to_string())
}

fn on_color_of<'a>(palette: &'a [Json], value: J) -> J<'a> {
    if !truthy(value) {
        return None;
    }
    let same = |a: J, b: J| a.zip(b).is_some_and(|(a, b)| a == b);
    let entry = palette
        .iter()
        .find(|p| same(p.get("color"), value) || same(p.get("normalized"), value))?;
    let on = entry.get("onColor");
    (!nullish(on)).then_some(on).flatten()
}

fn first_input_states(input: J<'_>) -> J<'_> {
    let inputs = at(at(input, "components"), "inputs");
    let groups: Vec<&Json> = match inputs {
        Some(Json::Obj(e)) => e.iter().map(|(_, v)| v).collect(),
        Some(Json::Arr(a)) => a.iter().collect(),
        _ => vec![],
    };
    for group in groups {
        for entry in items(Some(group)) {
            if truthy(at(at(Some(entry), "states"), "default")) {
                return at(Some(entry), "states");
            }
        }
    }
    None
}

/// shadcn's `--radius` is one length, never a multi-corner shorthand.
fn base_radius(input: J) -> Option<String> {
    let values = items(at(at(input, "borderRadius"), "values"));
    let mut usable: Vec<&Json> = values
        .iter()
        .filter(|v| {
            let value = v.get("value");
            !matches!(v.get("confidence"), Some(Json::Leaf(Value::String(s))) if s == "low")
                && truthy(value)
                && !js_trim(&jstr(value)).contains(' ')
        })
        .collect();
    // Values arrive sorted by length, so the first is the smallest, not the one the page uses.
    let count = |v: &Json| match v.get("count") {
        c if nullish(c) => 0.0,
        c => num(c),
    };
    usable.sort_by(|a, b| count(b).partial_cmp(&count(a)).unwrap_or(Ordering::Equal));
    usable
        .first()
        .and_then(|v| v.get("value"))
        .filter(|v| truthy(Some(v)))
        .map(|v| jstr(Some(v)))
}

fn luminance(value: &str) -> Option<f64> {
    relative_luminance(&convert_color(value)?.hex)
}

/// A raised surface sits near the page in lightness; anything else puts white cards on a dark page.
fn card_of<'a>(surfaces: &[&'a Json], background: J) -> Option<&'a Json> {
    let candidates: Vec<&Json> = surfaces
        .iter()
        .copied()
        .filter(|s| truthy(s.get("color")) && s.get("color") != background)
        .collect();
    let page = if truthy(background) {
        luminance(&jstr(background))
    } else {
        None
    };
    let Some(page) = page else {
        return candidates.first().copied();
    };
    let mut scored: Vec<(&Json, f64)> = candidates
        .into_iter()
        .map(|s| {
            (
                s,
                (luminance(&jstr(s.get("color"))).unwrap_or(1.0) - page).abs(),
            )
        })
        .filter(|(_, d)| *d <= 0.25)
        .collect();
    scored.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal));
    scored.first().map(|(s, _)| *s)
}

/// Slots the page supplied a value for.
pub fn collect_shadcn_slots(input: &Json) -> Slots {
    let input = Some(input);
    let colors = at(input, "colors");
    let semantic = at(colors, "semantic");
    let palette = items(at(colors, "palette"));
    let surfaces: Vec<&Json> = palette
        .iter()
        .filter(|p| matches!(p.get("role"), Some(Json::Leaf(Value::String(s))) if s == "surface"))
        .collect();
    let badge = items(at(at(at(input, "components"), "badges"), "all")).first();
    let states = first_input_states(input);
    let border = items(at(at(input, "borders"), "combinations")).first();
    let default = at(states, "default");

    let mut slots = Slots::new();
    let mut set = |slot: &'static str, value: J| {
        // A structured value (an object or array where a color string belongs) is not a color:
        // stringifying it would emit `[object Object]` into the CSS, so the slot stays unset.
        if truthy(value) && !matches!(value, Some(Json::Obj(_) | Json::Arr(_))) {
            slots.push((slot, jstr(value)));
        }
    };
    let role = |name: &str| at(semantic, name);

    set("background", role("background"));
    set("foreground", role("text"));
    set("primary", role("primary"));
    set("primary-foreground", on_color_of(palette, role("primary")));
    set("secondary", role("secondary"));
    set(
        "secondary-foreground",
        on_color_of(palette, role("secondary")),
    );
    set("accent", role("accent"));
    set("accent-foreground", on_color_of(palette, role("accent")));

    let card = card_of(&surfaces, role("background"));
    set("card", card.and_then(|c| c.get("color")));
    set("card-foreground", card.and_then(|c| c.get("onColor")));

    set("muted", badge.and_then(|b| b.get("backgroundColor")));
    set("muted-foreground", badge.and_then(|b| b.get("color")));
    set("border", border.and_then(|b| b.get("color")));
    let border_color = at(default, "borderColor");
    let from_shorthand = at(default, "border")
        .filter(|s| truthy(Some(s)))
        .and_then(|s| color_token(&jstr(Some(s))))
        .map(|s| Json::Leaf(Value::String(s)));
    set(
        "input",
        if nullish(border_color) {
            from_shorthand.as_ref()
        } else {
            border_color
        },
    );
    let ring = at(at(states, "focus"), "boxShadow");
    let ring = if nullish(ring) {
        String::new()
    } else {
        jstr(ring)
    };
    let ring = color_token(&ring).map(|s| Json::Leaf(Value::String(s)));
    set("ring", ring.as_ref());
    slots
}

fn translucent(value: &str) -> bool {
    static ALPHA: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(r"rgba?\([^)]*,[{JS_WS}]*0?\.[0-9]+[{JS_WS}]*\)")).expect("constant")
    });
    static HEX8: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^#[0-9a-f]{8}$").expect("constant"));
    ALPHA.is_match(value) || HEX8.is_match(js_trim(value))
}

/// shadcn/ui theme for an extraction; field order is the struct's (see `generate_tailwind_theme`).
pub fn generate_shadcn_theme(input: &BrandingResult, options: &ShadcnOptions) -> String {
    let json = serde_json::to_string(input)
        .ok()
        .and_then(|text| Json::parse(&text).ok())
        .unwrap_or(Json::Leaf(Value::Null));
    generate_shadcn_theme_json(&json, options)
}

/// As [`generate_shadcn_theme`], over any loose JSON (keys in sorted order).
pub fn generate_shadcn_theme_value(input: &Value, options: &ShadcnOptions) -> String {
    generate_shadcn_theme_json(&Json::from_value(input), options)
}

/// As [`generate_shadcn_theme`], over JSON text, keeping the document's key order.
pub fn generate_shadcn_theme_str(
    text: &str,
    options: &ShadcnOptions,
) -> Result<String, serde_json::Error> {
    Ok(generate_shadcn_theme_json(&Json::parse(text)?, options))
}

pub fn generate_shadcn_theme_json(input: &Json, options: &ShadcnOptions) -> String {
    let root = Some(input);
    let dark = options
        .dark
        .unwrap_or_else(|| truthy(at(at(root, "meta"), "darkMode")));
    let selector = if dark { ".dark" } else { ":root" };
    let slots = collect_shadcn_slots(input);
    let radius = base_radius(root);

    let render = |value: &str| -> String {
        if translucent(value) {
            return value.to_string();
        }
        let converted = convert_color(value);
        match (options.format, &converted) {
            (ShadcnFormat::Oklch, Some(c)) if !c.oklch.is_empty() => c.oklch.clone(),
            (ShadcnFormat::Hex, Some(c)) if !c.hex.is_empty() => c.hex.clone(),
            _ => value.to_string(),
        }
    };

    let get = |slot: &str| slots.iter().find(|(s, _)| *s == slot).map(|(_, v)| v);
    let written: Vec<&str> = SHADCN_SLOTS
        .into_iter()
        .filter(|s| get(s).is_some())
        .collect();
    let missing: Vec<&str> = SHADCN_SLOTS
        .into_iter()
        .filter(|s| get(s).is_none())
        .collect();

    let url = at(root, "url");
    let mut lines = vec![
        format!(
            "/* shadcn/ui theme, measured from {}.",
            if nullish(url) {
                "the page".into()
            } else {
                jstr(url)
            }
        ),
        format!(
            " * Written by designflare{}.",
            options
                .version
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| format!(" {v}"))
                .unwrap_or_default()
        ),
        format!(
            " * {} of {} slots were observed on the page.",
            written.len(),
            SHADCN_SLOTS.len()
        ),
    ];
    if !missing.is_empty() {
        lines.push(format!(
            " * Not observed, so left to shadcn defaults: {}.",
            missing.join(", ")
        ));
    }
    lines.extend([" */".to_string(), String::new(), format!("{selector} {{")]);
    for slot in &written {
        lines.push(format!(
            "  --{slot}: {};",
            render(get(slot).expect("written"))
        ));
    }
    if let Some(r) = &radius {
        lines.push(format!("  --radius: {r};"));
    }
    lines.extend([
        "}".to_string(),
        String::new(),
        "@theme inline {".to_string(),
    ]);
    for slot in &written {
        lines.push(format!("  --color-{slot}: var(--{slot});"));
    }
    if radius.is_some() {
        // max() keeps the ladder valid on a small base: calc(1px - 4px) is a negative radius.
        lines.extend(
            [
                "  --radius-sm: max(0px, calc(var(--radius) - 4px));",
                "  --radius-md: max(0px, calc(var(--radius) - 2px));",
                "  --radius-lg: var(--radius);",
                "  --radius-xl: calc(var(--radius) + 4px);",
            ]
            .map(String::from),
        );
    }
    lines.extend(["}".to_string(), String::new()]);
    lines.join("\n")
}
