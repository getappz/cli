use super::transcripts::{Record, text, tokens};
use serde_json::Value;

pub(super) fn grok(row: &Value) -> Vec<Record> {
    let params = &row["params"];
    let update = &params["update"];
    let usage = &update["usage"];
    if update["sessionUpdate"] != "turn_completed" || !usage.is_object() {
        return Vec::new();
    }
    let Some(timestamp) = params["_meta"]["agentTimestampMs"].as_f64().or_else(|| {
        row["timestamp"]
            .as_f64()
            .map(|time| if time > 1e12 { time } else { time * 1000.0 })
    }) else {
        return Vec::new();
    };
    let session = text(&params["sessionId"]);
    let cost = |value: &Value| {
        value["costUsdTicks"]
            .as_f64()
            .filter(|n| *n >= 0.0)
            .map(|n| n / 1e10)
    };
    let totals = |value: &Value| {
        let input = tokens(&value["inputTokens"]);
        let read = tokens(&value["cachedReadTokens"]);
        let write = tokens(&value["cacheCreationTokens"]);
        let output = tokens(&value["outputTokens"]);
        [
            input.saturating_sub(read + write),
            read,
            write,
            output,
            output.min(tokens(&value["reasoningTokens"])),
        ]
    };
    let top_calls = tokens(&usage["modelCalls"]);
    let mut models: Vec<_> = usage["modelUsage"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(model, value)| !model.is_empty() && value.is_object())
        .map(|(model, value)| (model.as_str(), value, totals(value)))
        .collect();
    if models.is_empty() {
        models.push(("grok", usage, totals(usage)));
    }
    let count = |values: &[u64; 5]| values[..4].iter().sum::<u64>();
    let mut explicit = 0.0;
    let mut unticked = 0.0;
    for (_, value, tokens) in &models {
        if count(tokens) == 0 {
            continue;
        }
        if value["costUsdTicks"].is_number() {
            explicit += cost(value).unwrap_or_default();
        } else {
            unticked += count(tokens) as f64;
        }
    }
    let remaining = cost(usage).map(|top| (top - explicit).max(0.0));
    let single = models.len() == 1;
    models
        .into_iter()
        .filter_map(|(model, value, totals)| {
            let count = count(&totals);
            if count == 0 {
                return None;
            }
            let calls = match tokens(&value["modelCalls"]) {
                0 if single => top_calls,
                calls => calls,
            };
            Some(Record {
                timestamp: timestamp as i64,
                session: session.into(),
                model: model.into(),
                rate_model: None,
                key: update["prompt_id"]
                    .as_str()
                    .map(|prompt| format!("{session}:{prompt}:{timestamp}:{model}")),
                tokens: totals,
                one_hour: 0,
                cost: cost(value).or_else(|| {
                    remaining
                        .filter(|_| unticked > 0.0)
                        .map(|rest| rest * (count as f64 / unticked))
                }),
                fast: false,
                ultrafast: false,
                model_calls: if calls > 1 { calls } else { 0 },
            })
        })
        .collect()
}
