//! `server.checkOtlpEndpoint`: a port of the Node server's
//! apps/server/src/observability/OtlpEndpointCheck.ts. This server exports no OTLP itself, so
//! there is no running endpoint whose headers a check would reuse.
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);

/// Posts an empty export. `Err(Value::Null)` is a payload Node would not decode.
pub(super) fn check(payload: &Value) -> Result<Value, Value> {
    let field = match payload["signal"].as_str() {
        Some("traces") => "resourceSpans",
        Some("metrics") => "resourceMetrics",
        Some("logs") => "resourceLogs",
        _ => return Err(Value::Null),
    };
    let url = payload["url"].as_str().map(str::trim).filter(|url| {
        let lower = url.to_ascii_lowercase();
        ["http://", "https://"]
            .iter()
            .any(|scheme| lower.len() > scheme.len() && lower.starts_with(scheme))
    });
    let url = url.ok_or(Value::Null)?;
    // An empty protobuf export is an empty body.
    let (content_type, body) =
        if std::env::var("T3CODE_OTLP_PROTOCOL").is_ok_and(|value| value == "http/protobuf") {
            ("application/x-protobuf", String::new())
        } else {
            ("application/json", json!({field: []}).to_string())
        };
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(TIMEOUT)
        .build();
    let started = Instant::now();
    let status = match agent
        .post(url)
        .set("content-type", content_type)
        .send_string(&body)
    {
        Ok(response) => response.status(),
        Err(ureq::Error::Status(status, _)) => status,
        Err(ureq::Error::Transport(_)) => {
            return Ok(json!({"_tag": "Unreachable", "timedOut": started.elapsed() >= TIMEOUT}));
        }
    };
    Ok(if (200..300).contains(&status) {
        json!({"_tag": "Accepted", "latencyMs": started.elapsed().as_millis() as u64})
    } else {
        json!({"_tag": "Rejected", "status": status})
    })
}
