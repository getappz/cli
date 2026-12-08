use super::{iso, now};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

const SOURCE: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const ALTERNATE: &str = "https://api.github.com/repos/BerriAI/litellm/contents/model_prices_and_context_window.json?ref=main";
static FETCH: Mutex<Option<Instant>> = Mutex::new(None);

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Rate {
    pub input: f64,
    pub output: f64,
    pub read: f64,
    pub write: f64,
    pub write_one_hour: f64,
}

impl Rate {
    fn entry(value: &Value) -> Option<Self> {
        let input = value["input_cost_per_token"].as_f64()?;
        let write = value["cache_creation_input_token_cost"]
            .as_f64()
            .unwrap_or(input);
        Some(Self {
            input,
            output: value["output_cost_per_token"].as_f64()?,
            read: value["cache_read_input_token_cost"]
                .as_f64()
                .unwrap_or(input),
            write,
            write_one_hour: value["cache_creation_input_token_cost_above_1hr"]
                .as_f64()
                .unwrap_or(write),
        })
    }

    pub(super) fn override_for(value: &Value) -> Option<Self> {
        let input = value["inputCostPerMillionTokens"].as_f64()? / 1e6;
        let write = value["cacheWriteCostPerMillionTokens"]
            .as_f64()
            .map_or(input, |n| n / 1e6);
        Some(Self {
            input,
            output: value["outputCostPerMillionTokens"].as_f64()? / 1e6,
            read: value["cacheReadCostPerMillionTokens"]
                .as_f64()
                .map_or(input, |n| n / 1e6),
            write,
            write_one_hour: write,
        })
    }
}

#[derive(Default)]
pub(super) struct Rates {
    models: BTreeMap<String, Rate>,
    fetched_at: Option<i64>,
    fresh: bool,
}

impl Rates {
    fn parse(document: &Value, fetched_at: i64) -> Self {
        let mut models: BTreeMap<_, _> = document
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, entry)| {
                let name = name.trim().to_lowercase();
                (!name.is_empty())
                    .then(|| Rate::entry(entry).map(|rate| (name, rate)))
                    .flatten()
            })
            .collect();
        let mut aliases: BTreeMap<&str, (Option<Rate>, bool)> = BTreeMap::new();
        for (name, rate) in &models {
            let Some((provider, _)) = name.split_once('/') else {
                continue;
            };
            let alias = name.rsplit('/').next().unwrap_or_default();
            if alias.is_empty() || models.contains_key(alias) {
                continue;
            }
            let first_party = matches!(
                provider,
                "anthropic" | "deepseek" | "gemini" | "meta" | "mistral" | "openai" | "xai"
            );
            let (held, priority) = aliases.entry(alias).or_insert((Some(*rate), first_party));
            if first_party && !*priority {
                (*held, *priority) = (Some(*rate), true);
            } else if first_party == *priority && *held != Some(*rate) {
                *held = None;
            }
        }
        let additions: Vec<_> = aliases
            .into_iter()
            .filter_map(|(name, (rate, _))| Some((name.to_owned(), rate?)))
            .collect();
        models.extend(additions);
        Self {
            fetched_at: (!models.is_empty()).then_some(fetched_at),
            models,
            fresh: false,
        }
    }

    pub(super) fn rate(&self, model: &str) -> Option<Rate> {
        self.models.get(&model.trim().to_lowercase()).copied()
    }

    pub(super) fn value(&self) -> Value {
        let status = if self.fresh {
            "fresh"
        } else if self.fetched_at.is_some() {
            "cached"
        } else {
            "unavailable"
        };
        json!({"status":status,"source":SOURCE,"fetchedAt":self.fetched_at.and_then(iso),"knownModels":self.models.len()})
    }
}

pub(super) fn read(dir: &Path, max_age: Duration) -> Rates {
    let mut last_attempt = FETCH.lock().unwrap_or_else(|error| error.into_inner());
    let path = dir.join("usage-model-rates.json");
    // Parse from memory: `from_reader` on an unbuffered file or socket reads a byte per call.
    let saved: Option<Value> = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let previous = saved
        .as_ref()
        .and_then(|value| {
            Some(Rates::parse(
                &value["document"],
                value["fetchedAtMs"].as_i64()?,
            ))
        })
        .unwrap_or_default();
    let started = now();
    if previous
        .fetched_at
        .is_some_and(|time| started.saturating_sub(time) < max_age.as_millis() as i64)
        || last_attempt.is_some_and(|time| time.elapsed() < Duration::from_secs(60))
    {
        return previous;
    }
    *last_attempt = Some(Instant::now());
    // A short connect timeout moves on quickly from an unreachable address, such as broken IPv6.
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(3))
        .timeout(Duration::from_secs(10))
        .build();
    for (url, accept) in [
        (SOURCE, "application/json"),
        (ALTERNATE, "application/vnd.github.raw+json"),
    ] {
        let Ok(response) = agent.get(url).set("accept", accept).call() else {
            continue;
        };
        let mut body = Vec::new();
        if response
            .into_reader()
            .take(16 * 1024 * 1024)
            .read_to_end(&mut body)
            .is_err()
        {
            continue;
        }
        let Ok(document) = serde_json::from_slice::<Value>(&body) else {
            continue;
        };
        let mut rates = Rates::parse(&document, started);
        if rates.fetched_at.is_none() {
            continue;
        }
        rates.fresh = true;
        if let Ok(mut file) = tempfile::NamedTempFile::new_in(dir) {
            let cache = json!({"fetchedAtMs":started,"document":document});
            if serde_json::to_writer(&mut file, &cache).is_ok() && file.flush().is_ok() {
                let _ = file.persist(&path);
            }
        }
        return rates;
    }
    previous
}
