//! Node's `orchestrator_capabilities`: the providers, models, options and modes `delegate_task`
//! can use, with a short model list per large catalog that `search` replaces.
use super::create_threads::{Outcome, broken, invalid};
use super::*;

const LISTED_MODEL_LIMIT: usize = 8;
/// Small official catalogs list every current model.
const FULL_CATALOG_DRIVERS: &[&str] = &["codex", "claudeAgent", "muse"];

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// Node's `providerConstraints`; every Rust provider has a runner, so none lacks an adapter.
fn constraints(provider: &Value, enabled_for_caller: bool) -> Vec<String> {
    let mut found = Vec::new();
    if provider["availability"] == "unavailable" {
        found.push(
            provider["unavailableReason"]
                .as_str()
                .unwrap_or("Provider driver is unavailable.")
                .to_owned(),
        );
    }
    if provider["enabled"] != true || !enabled_for_caller {
        found.push("Provider instance is disabled.".into());
        return found;
    }
    if provider["installed"] != true {
        found.push(
            if provider["driver"] == "cursor" {
                "Grok Build SDK worker is unavailable; the agent CLI alone is insufficient."
            } else {
                "Provider executable is not installed."
            }
            .into(),
        );
    }
    let status = text(&provider["status"]);
    if status == "error" || status == "disabled" {
        found.push(
            provider["message"]
                .as_str()
                .map_or_else(|| format!("Provider status is {status}."), str::to_owned),
        );
    }
    if provider["auth"]["status"] == "unauthenticated" {
        found.push("Provider is not authenticated.".into());
    }
    found
}

/// Node's `getProviderOptionCurrentValue` without a selection.
fn option_default(descriptor: &Value) -> Option<Value> {
    let current = &descriptor["currentValue"];
    if descriptor["type"] == "boolean" {
        return current.is_boolean().then(|| current.clone());
    }
    if current.as_str().is_some_and(|value| !value.is_empty()) {
        return Some(current.clone());
    }
    list(&descriptor["options"])
        .iter()
        .find(|option| option["isDefault"] == true)
        .map(|option| option["id"].clone())
}

fn model_option(descriptor: &Value) -> Value {
    let values = if descriptor["type"] == "boolean" {
        json!([false, true])
    } else {
        list(&descriptor["options"])
            .iter()
            .map(|o| o["id"].clone())
            .collect()
    };
    let mut option = json!({"id":descriptor["id"],"values":values});
    if let Some(default) = option_default(descriptor) {
        option["default"] = default;
    }
    option
}

/// Node's `listCapabilityModels`: whole provider words select the provider; other words
/// filter models when any match.
fn listed_models<'a>(
    provider: &'a Value,
    preferences: &Value,
    terms: &[String],
    pinned: impl Fn(&Value) -> bool,
) -> (Vec<&'a Value>, usize) {
    let hidden = list(&preferences["hiddenModels"]);
    let order = list(&preferences["modelOrder"]);
    let rank = |model: &Value| {
        order
            .iter()
            .position(|slug| *slug == model["slug"])
            .unwrap_or(order.len())
    };
    let mut visible: Vec<&Value> = list(&provider["models"])
        .iter()
        .filter(|m| m["isCustom"] == true || !hidden.contains(&m["slug"]))
        .collect();
    visible.sort_by_key(|m| rank(m));
    let provider_text = format!(
        "{} {} {}",
        text(&provider["instanceId"]),
        text(&provider["driver"]),
        text(&provider["displayName"])
    )
    .to_lowercase();
    let words: std::collections::HashSet<&str> = provider_text
        .split_whitespace()
        .chain(provider_text.split(|c: char| !c.is_alphanumeric()))
        .collect();
    let model_text = |m: &Value| {
        format!(
            "{} {} {}",
            text(&m["slug"]),
            text(&m["name"]),
            text(&m["subProvider"])
        )
        .to_lowercase()
    };
    let model_terms: Vec<&String> = terms
        .iter()
        .filter(|term| {
            !words.contains(term.as_str())
                && (!provider_text.contains(term.as_str())
                    || visible
                        .iter()
                        .any(|m| model_text(m).contains(term.as_str())))
        })
        .collect();
    if !model_terms.is_empty() {
        let matches: Vec<&Value> = visible
            .into_iter()
            .filter(|m| {
                let text = model_text(m);
                model_terms.iter().all(|term| text.contains(term.as_str()))
            })
            .collect();
        let omitted = matches.len().saturating_sub(LISTED_MODEL_LIMIT);
        return (
            matches.into_iter().take(LISTED_MODEL_LIMIT).collect(),
            omitted,
        );
    }
    let current: Vec<&Value> = visible
        .iter()
        .copied()
        .filter(|m| m["isLegacy"] != true)
        .collect();
    let full = FULL_CATALOG_DRIVERS.contains(&text(&provider["driver"]));
    let shown = if full {
        &current[..]
    } else {
        &current[..current.len().min(LISTED_MODEL_LIMIT)]
    };
    let total = visible.len();
    let listed: Vec<&Value> = visible
        .into_iter()
        .filter(|m| pinned(m) || shown.iter().any(|s| std::ptr::eq(*s, *m)))
        .collect();
    let omitted = total - listed.len();
    (listed, omitted)
}

/// The capabilities answer for `parent` (the caller's thread record, if any) under `modes`.
pub(super) fn answer(
    parent: Option<&Value>,
    modes: (&str, &str),
    providers: &[Value],
    settings: &Value,
    search: Option<&str>,
) -> Value {
    let inherited = parent.map_or(&Value::Null, |p| &p["modelSelection"]);
    let terms: Vec<String> = search
        .map(|s| {
            s.to_lowercase()
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let inherited_model = providers
        .iter()
        .find(|p| p["instanceId"] == inherited["instanceId"] && !inherited["instanceId"].is_null())
        .and_then(|p| {
            list(&p["models"])
                .iter()
                .find(|m| m["slug"] == inherited["model"])
        });
    let inherited_options: Vec<Value> = match (
        inherited["options"].as_array(),
        inherited_model.and_then(|m| m["capabilities"]["optionDescriptors"].as_array()),
    ) {
        (None, _) => vec![],
        (Some(options), None) => options.clone(),
        (Some(options), Some(descriptors)) => options
            .iter()
            .filter(|o| descriptors.iter().any(|d| d["id"] == o["id"]))
            .cloned()
            .collect(),
    };
    let favorites = list(&settings["favorites"]);
    let entries = providers.iter().map(|provider| {
        let instance = &provider["instanceId"];
        let enabled_for_caller = parent.is_none_or(|p| {
            settings["projectSettingsOverrides"][text(&p["projectId"])]["providerInstances"]
                [text(instance)]["enabled"]
                != false
        });
        let found = constraints(provider, enabled_for_caller);
        let favorite = |m: &Value| {
            favorites
                .iter()
                .any(|f| f["provider"] == *instance && f["model"] == m["slug"])
        };
        let (listed, omitted) = listed_models(
            provider,
            &settings["providerModelPreferences"][text(instance)],
            &terms,
            |m| {
                m["isCustom"] == true
                    || (inherited["instanceId"] == *instance && inherited["model"] == m["slug"])
                    || favorite(m)
            },
        );
        let models: Vec<Value> = listed
            .into_iter()
            .map(|m| {
                let mut entry = json!({"id":m["slug"]});
                if text(&m["name"]).to_lowercase() != text(&m["slug"]).to_lowercase() {
                    entry["label"] = m["name"].clone();
                }
                let options = list(&m["capabilities"]["optionDescriptors"]);
                if !options.is_empty() {
                    entry["options"] = options.iter().map(model_option).collect();
                }
                if favorite(m) {
                    entry["favorite"] = json!(true);
                }
                entry
            })
            .collect();
        let mut entry = json!({
            "providerInstanceId":instance,
            "driverKind":provider["driver"],
            "displayName":provider.get("displayName").cloned().unwrap_or(Value::Null),
            "models":models,
        });
        if omitted > 0 {
            entry["omittedModels"] = json!(omitted);
        }
        if !list(&provider["supportedRuntimeModes"]).is_empty() {
            entry["runtimeModes"] = provider["supportedRuntimeModes"].clone();
        }
        entry["canRunChildTask"] = json!(found.is_empty());
        entry["canRunCrossProviderChildTask"] = json!(found.is_empty());
        entry["constraints"] = json!(found);
        entry
    });
    json!({
        "parentThreadId":parent.map_or(Value::Null, |p| p["id"].clone()),
        "inheritedProviderInstanceId":inherited.get("instanceId").cloned().unwrap_or(Value::Null),
        "inheritedModel":inherited.get("model").cloned().unwrap_or(Value::Null),
        "inheritedOptions":inherited_options,
        "runtimeMode":modes.0,
        "interactionMode":modes.1,
        "providers":entries.collect::<Vec<_>>(),
        "features":{"appOwnedSubagents":true,"asyncPolling":true,"cancellation":true,
            "batchThreadCreation":true,"threadManagement":true,"incrementalThreadRead":true,
            "scheduledTasks":true,"maxBatchThreads":20},
    })
}

pub(crate) fn orchestrator_capabilities(
    dir: &Path,
    principal: &McpPrincipal,
    args: &Value,
) -> Outcome<Value> {
    let search = match &args["search"] {
        Value::Null => None,
        Value::String(s) if !s.trim().is_empty() && s.trim().chars().count() <= 200 => {
            Some(s.trim())
        }
        _ => return Err(invalid("search must be 1 to 200 characters.")),
    };
    let parent = match principal.thread_id.as_deref() {
        Some(thread) => {
            let mut record = super::create_threads::record(&open(dir).map_err(broken)?, thread)
                .map_err(broken)?
                .ok_or((
                    "thread_not_found",
                    "The calling thread was not found.".to_owned(),
                ))?;
            record["id"] = json!(thread);
            Some(record)
        }
        None => None,
    };
    let modes = match &parent {
        Some(p) => (
            text(&p["runtimeMode"]).to_owned(),
            p["interactionMode"]
                .as_str()
                .unwrap_or("default")
                .to_owned(),
        ),
        None => (
            principal.runtime_mode_ceiling.clone(),
            if principal.plan_only {
                "plan"
            } else {
                "default"
            }
            .to_owned(),
        ),
    };
    let settings = settings(dir).map_err(broken)?;
    let providers = super::create_threads::snapshot(dir);
    Ok(answer(
        parent.as_ref(),
        (&modes.0, &modes.1),
        &providers,
        &settings,
        search,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_constraint_names_the_sdk_instead_of_the_terminal_cli() {
        let provider = json!({"driver":"cursor","enabled":true,"installed":false});
        assert_eq!(
            constraints(&provider, true),
            ["Grok Build SDK worker is unavailable; the agent CLI alone is insufficient."]
        );
    }

    fn model(slug: &str, name: &str) -> Value {
        json!({"slug":slug,"name":name})
    }

    #[test]
    fn large_catalogs_list_eight_and_search_replaces_the_list() {
        let models: Vec<Value> = (0..12)
            .map(|i| model(&format!("m-{i}"), &format!("M {i}")))
            .collect();
        let provider = json!({"instanceId":"opencode","driver":"opencode","enabled":true,"installed":true,
            "status":"ready","auth":{"status":"authenticated"},"models":models});
        let settings = json!({"favorites":[{"provider":"opencode","model":"m-11"}]});
        let out = answer(
            None,
            ("full-access", "default"),
            &[provider.clone()],
            &settings,
            None,
        );
        let entry = &out["providers"][0];
        // Favorites stay listed past the cap, as Node pins them.
        assert_eq!(entry["models"].as_array().unwrap().len(), 9);
        assert_eq!(
            entry["models"][8],
            json!({"id":"m-11","label":"M 11","favorite":true})
        );
        assert_eq!(entry["omittedModels"], 3);
        assert_eq!(entry["canRunChildTask"], true);
        assert_eq!(out["inheritedOptions"], json!([]));
        assert_eq!(out["parentThreadId"], Value::Null);
        let searched = answer(
            None,
            ("full-access", "default"),
            &[provider],
            &settings,
            Some("opencode M-1"),
        );
        let ids: Vec<&str> = searched["providers"][0]["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| text(&m["id"]))
            .collect();
        assert_eq!(ids, ["m-1", "m-10", "m-11"]);
        assert!(searched["providers"][0].get("omittedModels").is_none());
    }

    #[test]
    fn parent_inherits_known_options_and_project_disable_constrains() {
        let descriptors = json!([{"id":"effort","type":"select","options":[{"id":"low"},{"id":"high","isDefault":true}]},
            {"id":"fast","type":"boolean","currentValue":false}]);
        let provider = json!({"instanceId":"codex","driver":"codex","displayName":"Codex","enabled":true,
            "installed":true,"status":"ready","auth":{"status":"authenticated"},"supportedRuntimeModes":["full-access"],
            "models":[{"slug":"gpt-5","name":"GPT-5","capabilities":{"optionDescriptors":descriptors}}]});
        let parent = json!({"id":"t-1","projectId":"p-1","modelSelection":{"instanceId":"codex","model":"gpt-5",
            "options":[{"id":"effort","value":"low"},{"id":"gone","value":1}]}});
        let settings = json!({"projectSettingsOverrides":{"p-1":{"providerInstances":{"codex":{"enabled":false}}}}});
        let out = answer(
            Some(&parent),
            ("approval-required", "plan"),
            &[provider],
            &settings,
            None,
        );
        assert_eq!(
            out["inheritedOptions"],
            json!([{"id":"effort","value":"low"}])
        );
        assert_eq!(out["runtimeMode"], "approval-required");
        let entry = &out["providers"][0];
        assert_eq!(
            entry["models"][0]["options"],
            json!([
            {"id":"effort","values":["low","high"],"default":"high"},
            {"id":"fast","values":[false,true],"default":false}])
        );
        assert_eq!(
            entry["constraints"],
            json!(["Provider instance is disabled."])
        );
        assert_eq!(entry["runtimeModes"], json!(["full-access"]));
    }
}
