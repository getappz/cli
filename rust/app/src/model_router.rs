use crate::provider_run::Provider;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io::Read, sync::LazyLock, time::Duration};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Tier {
    Fast,
    Balanced,
    Deep,
}

impl Tier {
    pub(crate) fn selection(self, provider: Provider, instance: &str) -> Option<Value> {
        let (model, effort) = match (provider, self) {
            (Provider::Codex, Self::Fast) => ("gpt-6-luna", "low"),
            (Provider::Codex, Self::Balanced) => ("gpt-6.1-sol", "medium"),
            (Provider::Codex, Self::Deep) => ("gpt-6-astra", "high"),
            (Provider::Claude, Self::Fast) => ("haiku", "low"),
            (Provider::Claude, Self::Balanced) => ("sonnet", "medium"),
            (Provider::Claude, Self::Deep) => ("opus", "high"),
            (
                Provider::Kiro
                | Provider::Fx
                | Provider::Antigravity
                | Provider::LocalAcp
                | Provider::Cursor
                | Provider::OpenCode
                | Provider::Pi
                | Provider::Muse,
                _,
            ) => return None,
        };
        let option = match provider {
            Provider::Codex => "reasoningEffort",
            Provider::Claude => "effort",
            Provider::Kiro
            | Provider::Fx
            | Provider::Antigravity
            | Provider::LocalAcp
            | Provider::Cursor
            | Provider::OpenCode
            | Provider::Pi
            | Provider::Muse => return None,
        };
        Some(json!({"instanceId":instance,"model":model,"options":[{"id":option,"value":effort}]}))
    }
}

pub(crate) fn route(prompt: &str, design: bool, allow_jev: bool) -> Tier {
    route_with(prompt, design, |prompt| {
        if !allow_jev {
            return None;
        }
        let key = std::env::var("TYPESAFE_API_KEY").ok()?;
        if key.trim().is_empty() {
            return None;
        }
        query_jev("https://api.typesafe.ai/v1/systemone", key.trim(), prompt)
    })
}

fn route_with(prompt: &str, design: bool, jev: impl FnOnce(&str) -> Option<Tier>) -> Tier {
    static DEEP: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(architect(?:ure)?|migrat(?:e|ion)|security|incident|outage|deadlock|race condition|data loss)\b").unwrap()
    });
    static FAST: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(summari[sz]e|alphabeti[sz]e|sort|reformat|extract) (?:this|these|the following)\b").unwrap()
    });
    let prompt = prompt.trim();
    if prompt.starts_with('/') {
        return Tier::Balanced;
    }
    if design || DEEP.is_match(prompt) {
        return Tier::Deep;
    }
    // shortcut: recognize a narrow set of low-risk tasks locally, expand after replaying real prompts.
    if prompt.len() <= 256
        && !prompt.contains(['\r', '\n', ';'])
        && FAST.is_match(prompt)
        && !prompt.to_ascii_lowercase().contains(" and ")
    {
        return Tier::Fast;
    }
    if prompt.len() <= 8192
        && let Some(tier) = jev(&jev_excerpt(prompt))
    {
        return tier;
    }
    Tier::Balanced
}

fn jev_excerpt(prompt: &str) -> String {
    static SECRETS: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
        [
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
            r"(?i)\b(?:bearer|authorization\s*:\s*basic)\s+[A-Za-z0-9._~+/=-]+",
            r#"(?i)\b(?:[A-Z0-9]+_)*(?:password|passwd|secret|token|api[_-]?key|access_key)["']?\s*[:=]\s*(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\S+)"#,
            r"[A-Za-z][A-Za-z0-9+.-]*://[^\s/:@]+:[^\s/@]+@",
            r"sk-(?:live|test)-[A-Za-z0-9]{10,}|sk-[A-Za-z0-9_-]{20,}|gh[opsur]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|xox[bpas]-[A-Za-z0-9-]+|AIza[0-9A-Za-z_-]{35}|eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
        ]
        .into_iter()
        .map(|pattern| regex::Regex::new(pattern).unwrap())
        .collect()
    });
    let redacted = SECRETS.iter().fold(prompt.to_owned(), |text, pattern| {
        pattern.replace_all(&text, "[REDACTED]").into_owned()
    });
    redacted.chars().take(2000).collect()
}

fn query_jev(endpoint: &str, key: &str, prompt: &str) -> Option<Tier> {
    let body = json!({
        "state":prompt,
        "model":"jev-latest",
        "questions":{"route":{
            "type":"choice",
            "instructions":"Classify the task by the least model capability needed to complete it reliably.",
            "criteria":{
                "fast":"Simple, bounded, low-risk work such as extraction, formatting, or summarization",
                "balanced":"Routine coding, testing, planning, or debugging",
                "deep":"Complex or high-impact work such as architecture, migrations, or production incidents",
                "abstain":"Ambiguous or insufficient information"
            }
        }}
    });
    let response = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(2))
        .redirects(0)
        .build()
        .post(endpoint)
        .set("Authorization", &format!("Bearer {key}"))
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
        .ok()?;
    if response.status() != 200 {
        return None;
    }
    let response: Value = serde_json::from_reader(response.into_reader().take(64 * 1024)).ok()?;
    jev_tier(&response)
}

fn jev_tier(response: &Value) -> Option<Tier> {
    let answer = &response["answers"]["route"];
    let choice = answer["choice"].as_str()?;
    let probability = answer["probabilities"][choice].as_f64()?;
    if answer["type"] != "choice" || !(0.85..=1.0).contains(&probability) {
        return None;
    }
    serde_json::from_value(answer["choice"].clone()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jev_receives_a_redacted_excerpt() {
        let fixture_token = format!("ghp_{}", "a".repeat(36));
        let prompt = format!(
            "Improve {} {fixture_token} and password=\"two words\"",
            "é".repeat(1988)
        );
        assert_eq!(
            route_with(&prompt, false, |excerpt| {
                assert_eq!(excerpt.chars().count(), 2000);
                assert!(excerpt.ends_with("[RE"), "{excerpt}");
                Some(Tier::Deep)
            }),
            Tier::Deep
        );
        let key_kind = "PRIVATE KEY";
        let prompt = format!(
            "Improve auth using password=\"two words\", TYPESAFE_API_KEY=opaque-value, Authorization: Basic dXNlcjpwYXNz, and -----BEGIN {key_kind}-----\nkey body"
        );
        route_with(&prompt, false, |excerpt| {
            assert_eq!(
                excerpt,
                "Improve auth using [REDACTED], [REDACTED] [REDACTED], and [REDACTED]"
            );
            None
        });
    }

    #[test]
    fn local_rules_only_consult_jev_for_ambiguous_prompts() {
        let unexpected = |_: &str| panic!("unexpected Jev call");
        assert_eq!(
            route_with("Summarize this note", false, unexpected),
            Tier::Fast
        );
        assert_eq!(
            route_with("Summarize this security incident", false, unexpected),
            Tier::Deep
        );
        assert_eq!(route_with("Sketch a layout", true, unexpected), Tier::Deep);
        assert_eq!(
            route_with("/architecture", false, unexpected),
            Tier::Balanced
        );
        assert_eq!(
            route_with(&"x".repeat(8193), false, unexpected),
            Tier::Balanced
        );
        assert_eq!(
            route_with("Improve the parser", false, |_| Some(Tier::Deep)),
            Tier::Deep
        );
        assert_eq!(
            route_with("Summarize this and rewrite it", false, |_| None),
            Tier::Balanced
        );
    }

    #[test]
    fn tiers_select_a_model_and_valid_provider_effort() {
        for (tier, codex, claude, effort) in [
            (Tier::Fast, "gpt-6-luna", "haiku", "low"),
            (Tier::Balanced, "gpt-6.1-sol", "sonnet", "medium"),
            (Tier::Deep, "gpt-6-astra", "opus", "high"),
        ] {
            for (provider, model, option) in [
                (Provider::Codex, codex, "reasoningEffort"),
                (Provider::Claude, claude, "effort"),
            ] {
                let selection = tier.selection(provider, "configured-instance").unwrap();
                assert_eq!(selection["instanceId"], "configured-instance");
                assert_eq!(selection["model"], model);
                assert_eq!(selection["options"], json!([{"id":option,"value":effort}]));
            }
            assert!(tier.selection(Provider::Kiro, "kiro").is_none());
            assert!(tier.selection(Provider::Fx, "fx").is_none());
            assert!(
                tier.selection(Provider::Antigravity, "antigravity")
                    .is_none()
            );
        }
    }

    #[test]
    fn jev_requires_a_known_choice_with_sufficient_probability() {
        for (choice, probability, expected) in [
            ("fast", 0.85, Some(Tier::Fast)),
            ("deep", 0.84, None),
            ("deep", 1.1, None),
            ("abstain", 1.0, None),
            ("unknown", 1.0, None),
        ] {
            assert_eq!(
                jev_tier(&json!({"answers":{"route":{
                    "type":"choice","choice":choice,"confidence":1.0,"probabilities":{(choice):probability}
                }}})),
                expected
            );
        }
        assert_eq!(
            jev_tier(&json!({"answers":{"route":{
                "type":"choice","choice":"fast","confidence":1.0
            }}})),
            None
        );
    }
}
