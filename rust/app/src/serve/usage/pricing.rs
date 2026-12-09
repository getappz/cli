use super::{iso, now};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SOURCE: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const ALTERNATE: &str = "https://api.github.com/repos/BerriAI/litellm/contents/model_prices_and_context_window.json?ref=main";
static FETCH: Mutex<BTreeMap<std::path::PathBuf, RateState>> = Mutex::new(BTreeMap::new());
static SAVED: Mutex<Option<(Vec<u8>, Rates)>> = Mutex::new(None);

#[derive(Default)]
struct RateState {
    last_failure: Option<Instant>,
    fresh_at: Option<i64>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Rate {
    pub input: f64,
    pub output: f64,
    pub read: f64,
    pub write: f64,
    pub write_one_hour: f64,
}

impl Rate {
    fn entry(
        value: &Value,
        suffix: &str,
        standard: Option<Self>,
        output: Option<f64>,
    ) -> Option<Self> {
        let read = |key: &str| value[format!("{key}{suffix}")].as_f64();
        let input = read("input_cost_per_token")?;
        let cache = |key, rate: fn(Self) -> f64, fallback| {
            read(key)
                .or_else(|| {
                    standard
                        .filter(|s| s.input > 0.0)
                        .map(|s| rate(s) / s.input * input)
                })
                .unwrap_or(fallback)
        };
        let write = cache("cache_creation_input_token_cost", |rate| rate.write, input);
        Some(Self {
            input,
            output: read("output_cost_per_token").or(output)?,
            read: cache("cache_read_input_token_cost", |rate| rate.read, input),
            write,
            write_one_hour: cache(
                "cache_creation_input_token_cost_above_1hr",
                |rate| rate.write_one_hour,
                write,
            ),
        })
    }

    fn scale(self, factor: f64) -> Self {
        Self {
            input: self.input * factor,
            output: self.output * factor,
            read: self.read * factor,
            write: self.write * factor,
            write_one_hour: self.write_one_hour * factor,
        }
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

#[derive(Clone, Copy)]
struct SpeedRates {
    standard: Rate,
    fast: Option<Rate>,
    ultrafast: Option<Rate>,
}

impl SpeedRates {
    fn read(value: &Value, suffix: &str, standard: Rate) -> Self {
        let multiplier = value["provider_specific_entry"]["fast"]
            .as_f64()
            .filter(|n| *n > 0.0);
        Self {
            standard,
            fast: multiplier.map(|n| standard.scale(n)).or_else(|| {
                Rate::entry(value, &format!("{suffix}_priority"), Some(standard), None)
            }),
            ultrafast: Rate::entry(value, &format!("{suffix}_ultrafast"), Some(standard), None),
        }
    }

    fn merge(self, other: Self) -> Option<Self> {
        let conflict = |a: Option<Rate>, b: Option<Rate>| a.is_some() && b.is_some() && a != b;
        if self.standard != other.standard
            || conflict(self.fast, other.fast)
            || conflict(self.ultrafast, other.ultrafast)
        {
            return None;
        }
        Some(Self {
            standard: self.standard,
            fast: self.fast.or(other.fast),
            ultrafast: self.ultrafast.or(other.ultrafast),
        })
    }
}

#[derive(Clone)]
pub(super) struct ModelRate {
    base: SpeedRates,
    tiers: Vec<(u64, SpeedRates)>,
}

impl ModelRate {
    fn entry(value: &Value) -> Option<Self> {
        let standard = Rate::entry(value, "", None, None)?;
        let mut thresholds = BTreeMap::new();
        for key in value.as_object()?.keys() {
            let Some((text, suffix)) = key
                .strip_prefix("input_cost_per_token_above_")
                .and_then(|key| key.split_once("k_tokens"))
            else {
                continue;
            };
            if !matches!(suffix, "" | "_priority" | "_ultrafast")
                || text.is_empty()
                || text.len() > 7
                || !text.bytes().all(|b| b.is_ascii_digit())
            {
                continue;
            }
            if let Ok(count) = text.parse::<u64>() {
                thresholds.insert(count * 1000, text);
            }
        }
        let tiers = thresholds
            .into_iter()
            .rev()
            .map(|(threshold, text)| {
                let suffix = format!("_above_{text}k_tokens");
                let tier = Rate::entry(value, &suffix, Some(standard), Some(standard.output))
                    .unwrap_or(standard);
                (threshold, SpeedRates::read(value, &suffix, tier))
            })
            .collect();
        Some(Self {
            base: SpeedRates::read(value, "", standard),
            tiers,
        })
    }

    fn merge(&self, other: &Self) -> Option<Self> {
        let base = self.base.merge(other.base)?;
        let tiers = if self.tiers.is_empty() {
            other.tiers.clone()
        } else if other.tiers.is_empty() {
            self.tiers.clone()
        } else {
            if self.tiers.len() != other.tiers.len() {
                return None;
            }
            self.tiers
                .iter()
                .zip(&other.tiers)
                .map(|(&(threshold, rate), &(other_threshold, other_rate))| {
                    (threshold == other_threshold)
                        .then(|| rate.merge(other_rate))
                        .flatten()
                        .map(|rate| (threshold, rate))
                })
                .collect::<Option<Vec<_>>>()?
        };
        Some(Self { base, tiers })
    }

    pub(super) fn rates_at(&self, prompt: f64, fast: bool, ultrafast: bool) -> (Rate, Rate) {
        let tier = self
            .tiers
            .iter()
            .find(|(threshold, _)| prompt > *threshold as f64)
            .map(|(_, rate)| *rate);
        let standard = tier.unwrap_or(self.base).standard;
        let selected = if ultrafast {
            tier.and_then(|rate| rate.ultrafast).or(self.base.ultrafast)
        } else if fast {
            tier.and_then(|rate| rate.fast).or(self.base.fast)
        } else {
            None
        };
        (selected.unwrap_or(standard), standard)
    }
}

#[derive(Clone, Default)]
pub(super) struct Rates {
    models: Arc<BTreeMap<String, ModelRate>>,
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
                    .then(|| ModelRate::entry(entry).map(|rate| (name, rate)))
                    .flatten()
            })
            .collect();
        let mut aliases: BTreeMap<&str, (Option<ModelRate>, bool)> = BTreeMap::new();
        for (name, rate) in &models {
            let provider = name.split_once('/').map(|(provider, _)| provider);
            let alias = if provider.is_some() {
                name.rsplit('/').next().unwrap_or_default()
            } else {
                name.strip_prefix("anthropic.").unwrap_or(name)
            };
            if alias.is_empty() || alias == name || models.contains_key(alias) {
                continue;
            }
            let first_party = matches!(
                provider,
                Some("anthropic" | "deepseek" | "gemini" | "meta" | "mistral" | "openai" | "xai")
            );
            let (held, priority) = aliases
                .entry(alias)
                .or_insert_with(|| (Some(rate.clone()), first_party));
            if first_party && !*priority {
                (*held, *priority) = (Some(rate.clone()), true);
            } else if first_party == *priority {
                *held = held.as_ref().and_then(|existing| existing.merge(rate));
            }
        }
        let additions: Vec<_> = aliases
            .into_iter()
            .filter_map(|(name, (rate, _))| Some((name.to_owned(), rate?)))
            .collect();
        models.extend(additions);
        Self {
            fetched_at: (!models.is_empty()).then_some(fetched_at),
            models: Arc::new(models),
            fresh: false,
        }
    }

    pub(super) fn rate(&self, model: &str) -> Option<&ModelRate> {
        let key = model.trim().split('[').next()?.to_lowercase();
        priceable(&key).then(|| self.models.get(&key)).flatten()
    }

    pub(super) fn is_unlisted(&self, model: &str) -> bool {
        let key = model
            .trim()
            .split('[')
            .next()
            .unwrap_or_default()
            .to_lowercase();
        priceable(&key) && !self.models.contains_key(&key)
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

fn priceable(key: &str) -> bool {
    !matches!(
        key.rsplit('/').next().unwrap_or_default(),
        "" | "<synthetic>" | "synthetic" | "opus" | "sonnet" | "haiku" | "fable"
    )
}

pub(super) fn saved(dir: &Path) -> Rates {
    let Ok(bytes) = fs::read(dir.join("usage-model-rates.json")) else {
        return Rates::default();
    };
    let mut cached = SAVED.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((previous, rates)) = &*cached
        && *previous == bytes
    {
        return rates.clone();
    }
    let snapshot: Option<Value> = serde_json::from_slice(&bytes).ok();
    let rates = snapshot
        .as_ref()
        .and_then(|value| {
            Some(Rates::parse(
                &value["document"],
                value["fetchedAtMs"].as_i64()?,
            ))
        })
        .unwrap_or_default();
    *cached = Some((bytes, rates.clone()));
    rates
}

pub(super) fn read(dir: &Path, max_age: Duration) -> Rates {
    let mut states = FETCH.lock().unwrap_or_else(|error| error.into_inner());
    let state = states.entry(dir.to_owned()).or_default();
    let path = dir.join("usage-model-rates.json");
    let mut previous = saved(dir);
    let started = now();
    if previous
        .fetched_at
        .is_some_and(|time| started.saturating_sub(time) < max_age.as_millis() as i64)
    {
        previous.fresh = state.fresh_at.is_some() && state.fresh_at == previous.fetched_at;
        return previous;
    }
    if state
        .last_failure
        .is_some_and(|time| time.elapsed() < Duration::from_secs(60))
    {
        return previous;
    }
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
        state.fresh_at = rates.fetched_at;
        state.last_failure = None;
        if let Ok(mut file) = tempfile::NamedTempFile::new_in(dir) {
            let cache = json!({"fetchedAtMs":started,"document":document});
            if serde_json::to_writer(&mut file, &cache).is_ok() && file.flush().is_ok() {
                let _ = file.persist(&path);
            }
        }
        return rates;
    }
    state.fresh_at = None;
    state.last_failure = Some(Instant::now());
    previous
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_rates_are_reused_until_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage-model-rates.json");
        let write = |input: u32| {
            fs::write(
                &path,
                json!({"fetchedAtMs": 1, "document": {
                    "test-model": {"input_cost_per_token": input, "output_cost_per_token": 1}
                }})
                .to_string(),
            )
            .unwrap();
        };
        write(1);
        assert!(saved(dir.path()).rate("test-model").is_some());
        assert!(saved(dir.path()).rate("test-model").is_some());
        write(2);
        assert_eq!(
            saved(dir.path())
                .rate("test-model")
                .unwrap()
                .base
                .standard
                .input,
            2.0,
        );
        fs::remove_file(path).unwrap();
        assert!(saved(dir.path()).rate("test-model").is_none());
    }
}
