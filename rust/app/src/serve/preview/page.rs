//! Page tools beyond navigate, click and snapshot.

use super::{Result, engine};
use chromiumoxide::cdp::{
    browser_protocol::{
        emulation::{
            ClearDeviceMetricsOverrideParams, MediaFeature, SetDeviceMetricsOverrideParams,
            SetEmulatedMediaParams,
        },
        input::{
            DispatchKeyEventParams, DispatchKeyEventType, DispatchMouseEventParams,
            DispatchMouseEventType, InsertTextParams,
        },
    },
    js_protocol::runtime::EvaluateParams,
};
use engine::{BUDGET, Cdp};
use serde_json::{Value, json};
use std::time::Duration;

/// Node's `MAX_EVALUATION_BYTES`.
const MAX_RESULT_BYTES: usize = 64_000;
const MAX_EXPRESSION_CHARS: usize = 64_000;
const DEFAULT_WAIT_MS: u64 = 15_000;
/// Stays under the 35s tool timeout the Codex registration sets.
pub(super) const MAX_WAIT_MS: u64 = 30_000;
const POLL: Duration = Duration::from_millis(100);
/// Node's `PREVIEW_VIEWPORT_PRESETS`, as id, width and height.
const PRESETS: &[(&str, u32, u32)] = &[
    ("iphone-se", 375, 667),
    ("iphone-xr", 414, 896),
    ("iphone-12-pro", 390, 844),
    ("iphone-14-pro-max", 430, 932),
    ("pixel-7", 412, 915),
    ("samsung-galaxy-s8-plus", 360, 740),
    ("samsung-galaxy-s20-ultra", 412, 915),
    ("ipad-mini", 768, 1024),
    ("ipad-air", 820, 1180),
    ("ipad-pro", 1024, 1366),
    ("surface-pro-7", 912, 1368),
    ("surface-duo", 540, 720),
    ("galaxy-z-fold-5", 344, 882),
    ("asus-zenbook-fold", 853, 1280),
    ("samsung-galaxy-a51-71", 412, 914),
    ("nest-hub", 1024, 600),
    ("nest-hub-max", 1280, 800),
];

/// Callers allow this for headless tabs only: in a visible window a script would
/// get around the snapshot refusal for password fields and frames.
pub(super) async fn evaluate(cdp: &mut Cdp, args: &Value) -> Result<Value> {
    only(args, &["tabId", "expression", "awaitPromise"])?;
    let expression = args["expression"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.chars().count() <= MAX_EXPRESSION_CHARS)
        .ok_or("Supply an expression of 1 to 64000 characters.")?;
    let await_promise = match args.get("awaitPromise") {
        None => true,
        Some(value) => value.as_bool().ok_or("awaitPromise must be a boolean.")?,
    };
    let request = EvaluateParams::builder()
        .expression(expression)
        .return_by_value(true)
        .await_promise(await_promise)
        .build()?;
    let reply = tokio::time::timeout(BUDGET, engine::execute(cdp, request))
        .await
        .map_err(|_| "Evaluation did not finish within 8 seconds.")??;
    if let Some(failure) = reply.exception_details {
        let message = failure
            .exception
            .and_then(|exception| exception.description)
            .unwrap_or(failure.text);
        return Err(message.into());
    }
    let value = match reply.result.value {
        // Obscura writes a bare integer result as `2.0`; Node answers `2`.
        Some(value) => match value.as_f64() {
            Some(number) if number.fract() == 0.0 && number.abs() < 9e15 => json!(number as i64),
            _ => value,
        },
        None => json!(reply.result.description),
    };
    let size = serde_json::to_vec(&value)?.len();
    if size > MAX_RESULT_BYTES {
        return Err(
            format!("Evaluation result is {size} bytes; the limit is {MAX_RESULT_BYTES}.").into(),
        );
    }
    Ok(json!({"value":value}))
}

pub(super) async fn wait_for(cdp: &mut Cdp, id: &str, args: &Value) -> Result<Value> {
    only(
        args,
        &[
            "tabId",
            "locator",
            "selector",
            "text",
            "urlIncludes",
            "timeoutMs",
        ],
    )?;
    let condition = |key: &str| match args.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .filter(|text| !text.trim().is_empty() && text.len() <= 4096)
            .map(Some)
            .ok_or_else(|| format!("{key} must be a non-empty string.")),
    };
    let css = css_locator(args)?;
    let text = condition("text")?;
    let url = condition("urlIncludes")?.map(str::trim);
    if css.is_none() && text.is_none() && url.is_none() {
        return Err("Provide at least one wait condition.".into());
    }
    let timeout = match args.get("timeoutMs") {
        None => DEFAULT_WAIT_MS,
        Some(value) => value
            .as_u64()
            .filter(|ms| (1..=MAX_WAIT_MS).contains(ms))
            .ok_or("timeoutMs must be between 1 and 30000.")?,
    };
    // One script checks every condition, so they hold at the same instant.
    let script = format!(
        r#"(() => {{
            const css = {}, text = {}, url = {};
            let found = true;
            if (css !== null) {{
                try {{ found = document.querySelector(css) !== null; }} catch {{ return 'invalid'; }}
            }}
            return found && (text === null || (document.body?.innerText ?? '').includes(text))
                && (url === null || location.href.includes(url));
        }})()"#,
        json!(css),
        json!(text),
        json!(url),
    );
    let held = async {
        loop {
            // A navigation can destroy the context mid-check; that counts as not yet.
            match engine::evaluate(cdp, script.as_str()).await {
                Ok(Value::Bool(true)) => return Ok(()),
                Ok(Value::String(_)) => return Err("Invalid CSS selector."),
                _ if cdp.has_dialog() => return Err(engine::DIALOG_PENDING),
                _ => tokio::time::sleep(POLL).await,
            }
        }
    };
    tokio::time::timeout(Duration::from_millis(timeout), held)
        .await
        .map_err(|_| format!("Waited {timeout}ms without every condition holding."))??;
    Ok(json!({"tabId":id}))
}

pub(super) async fn resize(cdp: &mut Cdp, id: &str, args: &Value) -> Result<Value> {
    only(
        args,
        &[
            "tabId",
            "mode",
            "preset",
            "width",
            "height",
            "orientation",
            "timeoutMs",
        ],
    )?;
    let setting = viewport_setting(args)?;
    match setting["width"].as_i64().zip(setting["height"].as_i64()) {
        Some((width, height)) => {
            let request = SetDeviceMetricsOverrideParams::new(width, height, 1.0, false);
            engine::execute(cdp, request).await?;
        }
        None => {
            engine::execute(cdp, ClearDeviceMetricsOverrideParams::default()).await?;
        }
    }
    let size = engine::evaluate(cdp, "[innerWidth, innerHeight]").await?;
    Ok(json!({"tabId":id,"setting":setting,"viewport":{"width":size[0],"height":size[1]}}))
}

/// Node's `resolvePreviewViewport` and its input checks.
fn viewport_setting(args: &Value) -> Result<Value> {
    let given = |key: &str| args.get(key).is_some();
    let (preset, size) = (given("preset"), given("width") || given("height"));
    let turned = given("orientation");
    match args["mode"].as_str() {
        Some("fill") if !preset && !size && !turned => Ok(json!({"_tag":"fill"})),
        Some("freeform") if !preset && !turned => {
            let dimension = |key: &str| {
                args[key]
                    .as_u64()
                    .filter(|value| (240..=3840).contains(value))
                    .ok_or("width and height must both be integers from 240 to 3840.")
            };
            let (width, height) = (dimension("width")?, dimension("height")?);
            if width * height > 3840 * 2160 {
                return Err("Viewport area must not exceed 8294400 pixels.".into());
            }
            Ok(json!({"_tag":"freeform","width":width,"height":height}))
        }
        Some("preset") if !size => {
            let &(name, width, height) = PRESETS
                .iter()
                .find(|(name, ..)| args["preset"] == *name)
                .ok_or("Preset mode requires a known preset.")?;
            let swap = match args.get("orientation").map(Value::as_str) {
                None => false,
                Some(Some("landscape")) => height >= width,
                Some(Some("portrait")) => height < width,
                Some(_) => return Err("orientation must be portrait or landscape.".into()),
            };
            let (width, height) = if swap {
                (height, width)
            } else {
                (width, height)
            };
            Ok(json!({"_tag":"preset","width":width,"height":height,"presetId":name}))
        }
        _ => Err(
            "Use mode fill alone, freeform with width and height, or preset with preset.".into(),
        ),
    }
}

pub(super) async fn set_appearance(cdp: &mut Cdp, id: &str, args: &Value) -> Result<Value> {
    only(args, &["tabId", "colorScheme"])?;
    let features = match args["colorScheme"].as_str() {
        Some("system") => Vec::new(),
        Some(scheme @ ("light" | "dark")) => {
            vec![MediaFeature::new("prefers-color-scheme", scheme)]
        }
        _ => return Err("colorScheme must be system, light or dark.".into()),
    };
    let request = SetEmulatedMediaParams::builder().features(features).build();
    engine::execute(cdp, request).await?;
    Ok(json!({"tabId":id,"colorScheme":args["colorScheme"]}))
}

/// `preview_act` beyond click, which the engine handles.
pub(super) async fn act(cdp: &mut Cdp, args: &Value) -> Result<Value> {
    let action = args["action"].as_str().unwrap_or("");
    let fields: &[&str] = match action {
        "type" => &["text", "clear", "locator", "selector", "timeoutMs"],
        "press" => &["key", "modifiers"],
        "hover" => &["locator", "selector", "x", "y", "timeoutMs"],
        "select" => &["values", "locator", "selector", "timeoutMs"],
        "scroll" => &["deltaX", "deltaY", "locator", "selector"],
        _ => return Err("action must be click, type, press, hover, select or scroll.".into()),
    };
    only(args, &[&["tabId", "action"], fields].concat())?;
    match action {
        "type" => type_text(cdp, args).await,
        "press" => press(cdp, args).await,
        "hover" => hover(cdp, args).await,
        "select" => select(cdp, args).await,
        _ => scroll(cdp, args).await,
    }
}

async fn type_text(cdp: &mut Cdp, args: &Value) -> Result<Value> {
    let text = args["text"].as_str().ok_or("type requires text.")?;
    let clear = match args.get("clear") {
        None => false,
        Some(value) => value.as_bool().ok_or("clear must be a boolean.")?,
    };
    // Node's `focusTextTarget`: an enabled, focused text field, so input is not lost or sent to
    // the previous field.
    let script = format!(
        r#"((css, clear, text) => {{
            const changed = (e, ...names) =>
                names.forEach(name => e.dispatchEvent(new Event(name, {{ bubbles: true }})));
            let e = document.activeElement;
            if (css !== null) {{
                const all = document.querySelectorAll(css);
                if (all.length !== 1) return 'missing';
                e = all[0].closest('label')?.control ?? all[0];
            }} else {{
                while (e?.shadowRoot?.activeElement) e = e.shadowRoot.activeElement;
                if (['IFRAME','FRAME','FENCEDFRAME','OBJECT','EMBED'].includes(e?.tagName)) return 'refused';
            }}
            if (!e || e.disabled || e.readOnly) return 'refused';
            // Pickers and sliders take a value such as 2026-01-31 only whole.
            if (clear && e.tagName === 'INPUT'
                && ['color','date','datetime-local','month','range','time','week'].includes(e.type)) {{
                e.value = text;
                changed(e, 'input', 'change');
                return 'filled';
            }}
            const control = e.tagName === 'TEXTAREA' || (e.tagName === 'INPUT'
                && !['button','checkbox','color','file','hidden','image','radio','range','reset','submit'].includes(e.type));
            if (!control && !e.isContentEditable) return 'refused';
            e.focus();
            const active = e.getRootNode().activeElement;
            if (!active || (active !== e && !e.contains(active))) return 'refused';
            if (clear) {{
                if (control) e.value = ''; else e.textContent = '';
                changed(e, 'input');
            }}
            return 'focused';
        }})({}, {clear}, {})"#,
        json!(css_locator(args)?),
        json!(text),
    );
    match engine::evaluate(cdp, script).await?.as_str() {
        Some("filled") => {}
        Some("focused") => {
            if !text.is_empty() {
                engine::execute(cdp, InsertTextParams::new(text)).await?;
            }
        }
        Some("missing") => return Err("The CSS locator did not resolve to one element.".into()),
        _ => return Err("The target is not an enabled text field, so no text was typed.".into()),
    }
    Ok(json!({}))
}

async fn press(cdp: &mut Cdp, args: &Value) -> Result<Value> {
    let key = args["key"].as_str().ok_or("press requires key.")?;
    let mut modifiers = 0;
    if let Some(value) = args.get("modifiers") {
        for name in value.as_array().ok_or("modifiers must be an array.")? {
            modifiers |= match name.as_str() {
                Some("Alt") => 1,
                Some("Control") => 2,
                Some("Meta") => 4,
                Some("Shift") => 8,
                _ => return Err("modifiers are Alt, Control, Meta or Shift.".into()),
            };
        }
    }
    let mut characters = key.chars();
    let (code, number, text) = match key {
        "Enter" => (key.to_owned(), 13, Some("\r")),
        "Tab" => (key.to_owned(), 9, None),
        "Escape" => (key.to_owned(), 27, None),
        "Backspace" => (key.to_owned(), 8, None),
        "Delete" => (key.to_owned(), 46, None),
        "PageUp" => (key.to_owned(), 33, None),
        "PageDown" => (key.to_owned(), 34, None),
        "End" => (key.to_owned(), 35, None),
        "Home" => (key.to_owned(), 36, None),
        "ArrowLeft" => (key.to_owned(), 37, None),
        "ArrowUp" => (key.to_owned(), 38, None),
        "ArrowRight" => (key.to_owned(), 39, None),
        "ArrowDown" => (key.to_owned(), 40, None),
        " " => ("Space".to_owned(), 32, Some(key)),
        _ => match (characters.next(), characters.next()) {
            (Some(one), None) if one.is_ascii_alphabetic() => (
                format!("Key{}", one.to_ascii_uppercase()),
                i64::from(u32::from(one.to_ascii_uppercase())),
                Some(key),
            ),
            (Some(one), None) if one.is_ascii_digit() => {
                (format!("Digit{one}"), i64::from(u32::from(one)), Some(key))
            }
            (Some(_), None) => (String::new(), 0, Some(key)),
            _ => return Err("Unsupported key.".into()),
        },
    };
    for kind in [DispatchKeyEventType::KeyDown, DispatchKeyEventType::KeyUp] {
        let down = kind == DispatchKeyEventType::KeyDown;
        let mut event = DispatchKeyEventParams::new(kind);
        event.key = Some(key.to_owned());
        event.code = (!code.is_empty()).then(|| code.clone());
        event.windows_virtual_key_code = (number != 0).then_some(number);
        event.modifiers = Some(modifiers);
        // A shortcut types nothing.
        event.text = text
            .filter(|_| down && modifiers & 7 == 0)
            .map(str::to_owned);
        engine::execute(cdp, event).await?;
    }
    Ok(json!({}))
}

async fn hover(cdp: &mut Cdp, args: &Value) -> Result<Value> {
    css_locator(args)?;
    let (x, y) = engine::point(cdp, args).await?;
    let event = DispatchMouseEventParams::new(DispatchMouseEventType::MouseMoved, x, y);
    engine::execute(cdp, event).await?;
    Ok(json!({}))
}

async fn select(cdp: &mut Cdp, args: &Value) -> Result<Value> {
    let css = css_locator(args)?.ok_or("select requires a css= locator.")?;
    let values = args["values"]
        .as_array()
        .filter(|values| values.len() <= 100 && values.iter().all(Value::is_string))
        .ok_or("select requires values, a list of up to 100 strings.")?;
    let script = format!(
        r#"((css, values) => {{
            const all = document.querySelectorAll(css);
            if (all.length !== 1) return 'missing';
            const e = all[0];
            if (e.tagName !== 'SELECT' || e.disabled) return 'refused';
            const options = Array.from(e.options);
            const wanted = values.map(v => options.find(o => o.value === v)
                ?? options.find(o => o.label.trim() === v.trim()));
            if (wanted.includes(undefined)) return 'unknown';
            const chosen = e.multiple ? wanted : wanted.slice(0, 1);
            options.forEach(o => {{ o.selected = chosen.includes(o); }});
            if (!chosen.length) e.selectedIndex = -1;
            ['input', 'change'].forEach(name => e.dispatchEvent(new Event(name, {{ bubbles: true }})));
            return chosen.map(o => o.value);
        }})({}, {})"#,
        json!(css),
        json!(values),
    );
    match engine::evaluate(cdp, script).await? {
        Value::Array(selected) => Ok(json!({"selected":selected})),
        value => Err(match value.as_str() {
            Some("missing") => "The CSS locator did not resolve to one element.",
            Some("unknown") => "No option has that value or label.",
            _ => {
                "This element is not an enabled <select>. Click a custom dropdown, then its option."
            }
        }
        .into()),
    }
}

async fn scroll(cdp: &mut Cdp, args: &Value) -> Result<Value> {
    let delta = |key: &str| match args.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_f64()
            .map(Some)
            .ok_or("deltaX and deltaY must be numbers."),
    };
    let (x, y) = (delta("deltaX")?, delta("deltaY")?);
    if x.is_none() && y.is_none() {
        return Err("Provide deltaX or deltaY.".into());
    }
    let script = format!(
        r#"((css, x, y) => {{
            if (css === null) {{ scrollBy(x, y); return true; }}
            const all = document.querySelectorAll(css);
            if (all.length !== 1) return false;
            all[0].scrollBy(x, y);
            return true;
        }})({}, {}, {})"#,
        json!(css_locator(args)?),
        x.unwrap_or(0.0),
        y.unwrap_or(0.0),
    );
    if engine::evaluate(cdp, script).await? != true {
        return Err("The CSS locator did not resolve to one element.".into());
    }
    Ok(json!({}))
}

/// The CSS of a `locator` or `selector` argument.
fn css_locator(args: &Value) -> Result<Option<&str>> {
    let value = match (args.get("locator"), args.get("selector")) {
        (Some(_), Some(_)) => return Err("Provide at most one of selector or locator.".into()),
        (locator, selector) => match locator.or(selector) {
            Some(value) => value,
            None => return Ok(None),
        },
    };
    value
        .as_str()
        .and_then(|value| value.trim().strip_prefix("css="))
        .filter(|css| !css.trim().is_empty() && !css.contains(">>") && css.len() <= 2048)
        .map(Some)
        .ok_or_else(|| "Only css= locators are supported.".into())
}

fn only(args: &Value, allowed: &[&str]) -> Result<()> {
    if args
        .as_object()
        .is_some_and(|args| args.keys().all(|key| allowed.contains(&key.as_str())))
    {
        Ok(())
    } else {
        Err("Unsupported Preview arguments.".into())
    }
}
