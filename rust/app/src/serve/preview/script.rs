//! `preview_evaluate` and `preview_wait_for`.

use super::{Result, engine};
use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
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
        return Err(format!(
            "Evaluation result is {size} bytes; the limit is {MAX_RESULT_BYTES}."
        )
        .into());
    }
    Ok(json!({"value":value}))
}

pub(super) async fn wait_for(cdp: &mut Cdp, id: &str, args: &Value) -> Result<Value> {
    only(
        args,
        &["tabId", "locator", "selector", "text", "urlIncludes", "timeoutMs"],
    )?;
    let condition = |key: &str| match args.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .filter(|text| !text.trim().is_empty() && text.len() <= 4096)
            .map(Some)
            .ok_or_else(|| format!("{key} must be a non-empty string.")),
    };
    let css = match (condition("locator")?, condition("selector")?) {
        (Some(_), Some(_)) => return Err("Provide at most one of selector or locator.".into()),
        (locator, selector) => match locator.or(selector) {
            None => None,
            Some(value) => Some(
                value
                    .trim()
                    .strip_prefix("css=")
                    .filter(|css| !css.trim().is_empty() && !css.contains(">>"))
                    .ok_or("Only css= locators are supported.")?,
            ),
        },
    };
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
                _ => tokio::time::sleep(POLL).await,
            }
        }
    };
    tokio::time::timeout(Duration::from_millis(timeout), held)
        .await
        .map_err(|_| format!("Waited {timeout}ms without every condition holding."))??;
    Ok(json!({"tabId":id}))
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
