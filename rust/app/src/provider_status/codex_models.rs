//! The models and skills a Codex probe lists: a port of the catalog half of
//! apps/server/src/provider/CodexProvider.ts (`parseCodexModelListResponse`,
//! `mapCodexModelCapabilities`, `applyPreferredCodexDefaultModel`, `appendCustomCodexModels`,
//! `applyConfiguredCodexServiceTier`, `applyConfiguredCodexCyberAccess` and
//! `parseCodexSkillsListResponse`).
use serde_json::{Value, json};

/// `PREFERRED_DEFAULT_CODEX_MODELS` (packages/contracts/src/model.ts).
const PREFERRED_DEFAULT_MODELS: [&str; 3] = ["gpt-6-astra", "gpt-5.6-sol", "gpt-5.6-terra"];
const DEFAULT_SERVICE_TIER: &str = "default";

/// `COMPACT_SLASH_COMMAND` and the commands Node's Codex snapshot adds.
pub(super) fn slash_commands() -> Value {
    json!([
        {"name":"compact","description":"Summarize the conversation and reduce context usage"},
        {"name":"goal","description":"Set a goal Codex keeps working toward until it is done",
            "input":{"hint":"Objective, or pause, resume, clear"}},
        {"name":"feedback","description":"Send this thread and Codex logs to OpenAI",
            "input":{"hint":"Describe the issue (optional)"}},
    ])
}

/// `codexModelFamily`.
fn family(slug: &str) -> &str {
    match slug.strip_prefix("openai.") {
        Some(rest) if rest.starts_with("gpt-") => rest,
        _ => slug,
    }
}

/// `formatCodexModelName`: a leading `gpt` in any case becomes `GPT`, and a lowercase letter after
/// a dash is capitalized.
fn display_name(name: &str) -> String {
    let name = match name.get(..3) {
        Some(head) if head.eq_ignore_ascii_case("gpt") => format!("GPT{}", &name[3..]),
        _ => name.to_owned(),
    };
    let mut out = String::with_capacity(name.len());
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '-'
            && let Some(next) = chars.peek().filter(|next| next.is_ascii_lowercase())
        {
            out.push(next.to_ascii_uppercase());
            chars.next();
        }
    }
    out
}

fn effort_label(effort: &str) -> &str {
    match effort {
        "none" => "None",
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra High",
        "max" => "Max",
        "ultra" => "Ultra",
        other => other,
    }
}

fn cyber_label(program: &str) -> &str {
    match program {
        "standard" => "Standard",
        "daybreakBlue" => "Daybreak Blue",
        "daybreakRed" => "Daybreak Red",
        other => other,
    }
}

fn texts(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// `mapCodexModelCapabilities`.
fn capabilities(model: &Value) -> Value {
    let slug = model["model"].as_str().unwrap_or_default();
    let default_effort = if family(slug) == "gpt-6-astra" {
        Some("medium")
    } else {
        model["defaultReasoningEffort"].as_str()
    };
    let efforts: Vec<Value> = model["supportedReasoningEfforts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|effort| effort["reasoningEffort"].as_str())
        .map(|effort| {
            let mut option = json!({"id":effort,"label":effort_label(effort)});
            if Some(effort) == default_effort {
                option["isDefault"] = json!(true);
            }
            option
        })
        .collect();
    let tiers: Vec<(String, String, String)> = match model["serviceTiers"].as_array() {
        Some(tiers) if !tiers.is_empty() => tiers
            .iter()
            .map(|tier| {
                let text = |key: &str| tier[key].as_str().unwrap_or_default().to_owned();
                (text("id"), text("name"), text("description"))
            })
            .collect(),
        _ => texts(&model["additionalSpeedTiers"])
            .map(|id| {
                let name = if id == "fast" { "Fast" } else { id };
                (id.to_owned(), name.to_owned(), String::new())
            })
            .collect(),
    };
    let default_tier = model["defaultServiceTier"]
        .as_str()
        .filter(|tier| tiers.iter().any(|(id, ..)| id == tier))
        .unwrap_or(DEFAULT_SERVICE_TIER);
    let mut descriptors = Vec::new();
    if !efforts.is_empty() {
        let current = efforts
            .iter()
            .find(|o| o["isDefault"] == true)
            .map(|o| o["id"].clone());
        let mut descriptor =
            json!({"id":"reasoningEffort","label":"Reasoning","type":"select","options":efforts});
        if let Some(current) = current {
            descriptor["currentValue"] = current;
        }
        descriptors.push(descriptor);
    }
    if !tiers.is_empty() {
        let mut standard = json!({"id":DEFAULT_SERVICE_TIER,"label":"Standard"});
        if default_tier == DEFAULT_SERVICE_TIER {
            standard["isDefault"] = json!(true);
        }
        let mut options = vec![standard];
        for (id, name, description) in &tiers {
            let mut option = json!({"id":id,"label":name});
            let description = if id == "ultrafast" {
                "Even faster, more expensive"
            } else {
                description
            };
            if !description.is_empty() {
                option["description"] = json!(description);
            }
            if default_tier == id {
                option["isDefault"] = json!(true);
            }
            options.push(option);
        }
        descriptors.push(
            json!({"id":"serviceTier","label":"Service Tier","type":"select",
            "options":options,"currentValue":default_tier}),
        );
    }
    let programs: Vec<&str> = texts(&model["availableAccessPrograms"]["cyber"]).collect();
    if let Some(first) = programs.first() {
        let has_standard = programs.contains(&"standard");
        let default = if has_standard { "standard" } else { first };
        let listed = (!has_standard)
            .then_some("standard")
            .into_iter()
            .chain(programs.iter().copied());
        let options: Vec<Value> = listed
            .map(|program| {
                let mut option = json!({"id":program,"label":cyber_label(program)});
                if program == default {
                    option["isDefault"] = json!(true);
                }
                option
            })
            .collect();
        descriptors.push(
            json!({"id":"cyberAccessProgram","label":"Cyber Access","type":"select",
            "options":options,"currentValue":default}),
        );
    }
    json!({"optionDescriptors":descriptors})
}

/// `parseCodexModelListResponse` for one page of `model/list`.
pub(super) fn parse_models(response: &Value) -> Vec<Value> {
    response["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|model| {
            let mut entry = json!({"slug":model["model"],
                "name":display_name(model["displayName"].as_str().unwrap_or_default()),
                "isCustom":false});
            if model["isDefault"] == true {
                entry["isDefault"] = json!(true);
            }
            entry["capabilities"] = capabilities(model);
            entry
        })
        .collect()
}

/// `parseCodexSkillsListResponse`: the skills of `cwd`, or of every entry when none is for it.
pub(super) fn parse_skills(response: &Value, cwd: &str) -> Vec<Value> {
    let entries = response["data"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let skills: Vec<&Value> = match entries.iter().find(|entry| entry["cwd"] == cwd) {
        Some(entry) => entry["skills"].as_array().into_iter().flatten().collect(),
        None => entries
            .iter()
            .flat_map(|entry| entry["skills"].as_array().into_iter().flatten())
            .collect(),
    };
    skills
        .into_iter()
        .map(|skill| {
            let mut parsed =
                json!({"name":skill["name"],"path":skill["path"],"enabled":skill["enabled"]});
            let truthy = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
            let short = [
                &skill["shortDescription"],
                &skill["interface"]["shortDescription"],
            ]
            .into_iter()
            .find(|value| !value.is_null());
            for (key, value) in [
                ("description", &skill["description"]),
                ("scope", &skill["scope"]),
                ("displayName", &skill["interface"]["displayName"]),
                ("shortDescription", short.unwrap_or(&Value::Null)),
            ] {
                if truthy(value) {
                    parsed[key] = value.clone();
                }
            }
            parsed
        })
        .collect()
}

/// What the probe read from `config/read` that shapes the model options.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Options {
    pub service_tier: Option<String>,
    /// `None` when the config was not read, so Codex's default program is unknown.
    pub daybreak: Option<bool>,
    pub cyber_unavailable: bool,
}

/// `decodeCodexCyberAccessConfig`: `daybreak` and `features.api_key_cyber_access_programs`, or
/// `None` for a config that does not have that shape.
pub(super) fn cyber_access(config: &Value) -> Option<(Option<bool>, Option<bool>)> {
    fn flag(value: Option<&Value>) -> Option<Option<bool>> {
        match value {
            None | Some(Value::Null) => Some(None),
            Some(Value::Bool(flag)) => Some(Some(*flag)),
            Some(_) => None,
        }
    }
    let config = config.as_object()?;
    let daybreak = flag(config.get("daybreak"))?;
    let programs = match config.get("features") {
        None | Some(Value::Null) => None,
        Some(Value::Object(features)) => flag(features.get("api_key_cyber_access_programs"))?,
        Some(_) => return None,
    };
    Some((daybreak, programs))
}

/// The models an instance lists: Codex's, then the custom rows of its pending entry (Node's
/// `appendCustomCodexModels`), with the preferred default, the configured service tier and the
/// cyber access programs applied.
pub(super) fn listed(built_in: &[Value], custom_rows: &Value, options: &Options) -> Vec<Value> {
    let fallback = built_in
        .iter()
        .map(|model| &model["capabilities"])
        .find(|capabilities| !capabilities.is_null())
        .cloned()
        .unwrap_or(Value::Null);
    let mut models = built_in.to_vec();
    // A pending entry lists each custom model once, with its own capabilities or none.
    for row in custom_rows.as_array().into_iter().flatten() {
        let (Some(slug), Some(name)) = (row["slug"].as_str(), row["name"].as_str()) else {
            continue;
        };
        if let Some(model) = models.iter_mut().find(|model| model["slug"] == slug) {
            if name != slug {
                if let Some(model) = model.as_object_mut() {
                    model.remove("shortName");
                }
                model["name"] = json!(name);
            }
            continue;
        }
        let capabilities = if row["capabilities"].is_null() {
            fallback.clone()
        } else {
            row["capabilities"].clone()
        };
        models.push(json!({"slug":slug,"name":name,"isCustom":true,"capabilities":capabilities}));
    }
    preferred_default(&mut models);
    if let Some(tier) = options
        .service_tier
        .as_deref()
        .filter(|tier| !tier.is_empty())
    {
        select_default(&mut models, "serviceTier", |ids| {
            ids.iter()
                .find(|id| **id == tier || (tier == "fast" && **id == "priority"))
                .map(|id| (*id).to_owned())
        });
    }
    cyber_programs(&mut models, options);
    mark_legacy(&mut models);
    models
}

/// The Codex entries of the bundled model manifest (Node's `ModelCatalog.bundled("codex")`).
fn manifest_models() -> Vec<Value> {
    let manifest: Value =
        serde_json::from_str(crate::provider_jobs::MODEL_MANIFEST).unwrap_or(Value::Null);
    manifest["providers"]["codex"]["models"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// `classifyCatalogModels` with Codex's family matching: the manifest's legacy models say so.
fn mark_legacy(models: &mut [Value]) {
    let manifest = manifest_models();
    for model in models.iter_mut().filter(|model| model["isCustom"] != true) {
        let Some(slug) = model["slug"].as_str() else {
            continue;
        };
        let entry = manifest
            .iter()
            .find(|entry| entry["slug"] == slug)
            .or_else(|| manifest.iter().find(|entry| entry["slug"] == family(slug)));
        if entry.is_some_and(|entry| entry["status"] == "legacy") {
            model["isLegacy"] = json!(true);
        }
    }
}

/// `codexUpdateRequiredModels`: the manifest's current models Codex did not list because the
/// installed CLI is older than they need.
pub(super) fn update_required(version: Option<&str>, models: &Value) -> Vec<Value> {
    let Some(version) = version
        .map(|v| v.strip_prefix('v').unwrap_or(v))
        .and_then(semver)
    else {
        return Vec::new();
    };
    let listed: Vec<&str> = models
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| model["slug"].as_str())
        .map(family)
        .collect();
    manifest_models()
        .iter()
        .filter(|entry| entry["status"] == "current")
        .filter(|entry| {
            !entry["slug"]
                .as_str()
                .is_some_and(|slug| listed.contains(&family(slug)))
        })
        .filter_map(|entry| {
            let min_version = entry["adapter"]["codex"]["minVersion"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())?;
            (version < semver(min_version)?).then(|| {
                let mut model =
                    json!({"slug":entry["slug"],"name":entry["name"],"minVersion":min_version});
                if entry["badge"] == "new" {
                    model["badge"] = json!("new");
                }
                model
            })
        })
        .collect()
}

/// A prerelease identifier, ordered as `comparePrereleaseIdentifier` orders them: numbers before
/// text.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Identifier {
    Number(u128),
    Text(String),
}

/// `parseSemver` and `compareSemverVersions`: build metadata is dropped, a short version is padded
/// with zeros, and a prerelease sorts before its release.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Semver {
    core: (u64, u64, u64),
    /// A release sorts after every prerelease of its version.
    release: bool,
    prerelease: Vec<Identifier>,
}

fn semver(text: &str) -> Option<Semver> {
    let text = text.trim().split('+').next().unwrap_or_default();
    let (main, prerelease) = text.split_once('-').unwrap_or((text, ""));
    let mut segments: Vec<&str> = main
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    while !segments.is_empty() && segments.len() < 3 {
        segments.push("0");
    }
    let first = segments.first_mut()?;
    *first = first.strip_prefix('v').unwrap_or(first);
    let [major, minor, patch] = segments[..] else {
        return None;
    };
    let number = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<u64>().ok())?
    };
    let identifiers: Vec<Identifier> = prerelease
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| match s.bytes().all(|b| b.is_ascii_digit()) {
            true => s
                .parse()
                .map_or_else(|_| Identifier::Text(s.into()), Identifier::Number),
            false => Identifier::Text(s.into()),
        })
        .collect();
    Some(Semver {
        core: (number(major)?, number(minor)?, number(patch)?),
        release: identifiers.is_empty(),
        prerelease: identifiers,
    })
}

/// `applyPreferredCodexDefaultModel`.
fn preferred_default(models: &mut [Value]) {
    let Some(preferred) = PREFERRED_DEFAULT_MODELS.iter().find_map(|wanted| {
        models
            .iter()
            .find(|model| {
                model["isCustom"] != true
                    && model["slug"]
                        .as_str()
                        .is_some_and(|slug| family(slug) == *wanted)
            })
            .map(|model| model["slug"].clone())
    }) else {
        return;
    };
    for model in models {
        if model["slug"] == preferred {
            model["isDefault"] = json!(true);
        } else if let Some(model) = model.as_object_mut() {
            model.remove("isDefault");
        }
    }
}

fn descriptors(model: &mut Value) -> Option<&mut Vec<Value>> {
    model["capabilities"]["optionDescriptors"].as_array_mut()
}

/// `withConfiguredSelectDefault`: `pick` chooses among the option ids of select `id`.
fn select_default(models: &mut [Value], id: &str, pick: impl Fn(&[&str]) -> Option<String>) {
    for descriptor in models
        .iter_mut()
        .filter_map(descriptors)
        .flatten()
        .filter(|d| d["id"] == id && d["type"] == "select")
    {
        let ids: Vec<&str> = descriptor["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| option["id"].as_str())
            .collect();
        let Some(value) = pick(&ids) else { continue };
        descriptor["currentValue"] = json!(value);
        for option in descriptor["options"].as_array_mut().into_iter().flatten() {
            if option["id"] == value.as_str() {
                option["isDefault"] = json!(true);
            } else if let Some(option) = option.as_object_mut() {
                option.remove("isDefault");
            }
        }
    }
}

/// `applyConfiguredCodexCyberAccess`: `daybreak = true` prefers a Daybreak program, Blue before
/// Red. Without a descriptor no turn sends a program; without a default only an explicit choice.
fn cyber_programs(models: &mut [Value], options: &Options) {
    for model in models.iter_mut() {
        let custom = model["isCustom"] == true;
        let Some(list) = descriptors(model) else {
            continue;
        };
        let is_cyber = |d: &Value| d["id"] == "cyberAccessProgram" && d["type"] == "select";
        if custom || options.cyber_unavailable {
            list.retain(|d| !is_cyber(d));
        } else if options.daybreak.is_none() {
            for descriptor in list.iter_mut().filter(|d| is_cyber(d)) {
                if let Some(descriptor) = descriptor.as_object_mut() {
                    descriptor.remove("currentValue");
                }
                for option in descriptor["options"].as_array_mut().into_iter().flatten() {
                    if let Some(option) = option.as_object_mut() {
                        option.remove("isDefault");
                    }
                }
            }
        }
    }
    if options.daybreak == Some(true) {
        select_default(models, "cyberAccessProgram", |ids| {
            ["daybreakBlue", "daybreakRed"]
                .into_iter()
                .find(|program| ids.contains(program))
                .map(str::to_owned)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(slug: &str) -> Value {
        json!({"model":slug,"displayName":slug,"isDefault":false,
            "supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"medium"},{"reasoningEffort":"xhigh"}],
            "defaultReasoningEffort":"xhigh"})
    }

    #[test]
    fn names_follow_format_codex_model_name() {
        assert_eq!(display_name("gpt-5.6-sol"), "GPT-5.6-Sol");
        assert_eq!(display_name("Gpt-6-astra-mini"), "GPT-6-Astra-Mini");
        assert_eq!(display_name("o4-mini"), "o4-Mini");
        assert_eq!(display_name("codex-1-Pro"), "codex-1-Pro");
        assert_eq!(display_name("gp"), "gp");
    }

    #[test]
    fn capabilities_map_efforts_tiers_and_cyber_programs() {
        let mut entry = model("gpt-5.6-sol");
        entry["serviceTiers"] = json!([{"id":"priority","name":"Fast","description":"Faster"},
            {"id":"ultrafast","name":"Ultrafast","description":""}]);
        entry["defaultServiceTier"] = json!("priority");
        entry["availableAccessPrograms"] = json!({"cyber":["daybreakBlue"]});
        assert_eq!(
            capabilities(&entry),
            json!({"optionDescriptors":[
                {"id":"reasoningEffort","label":"Reasoning","type":"select","currentValue":"xhigh","options":[
                    {"id":"low","label":"Low"},{"id":"medium","label":"Medium"},
                    {"id":"xhigh","label":"Extra High","isDefault":true}]},
                {"id":"serviceTier","label":"Service Tier","type":"select","currentValue":"priority","options":[
                    {"id":"default","label":"Standard"},
                    {"id":"priority","label":"Fast","description":"Faster","isDefault":true},
                    {"id":"ultrafast","label":"Ultrafast","description":"Even faster, more expensive"}]},
                // Standard stays offered as an opt-out; Codex's first program is the default.
                {"id":"cyberAccessProgram","label":"Cyber Access","type":"select","currentValue":"daybreakBlue","options":[
                    {"id":"standard","label":"Standard"},
                    {"id":"daybreakBlue","label":"Daybreak Blue","isDefault":true}]}]})
        );
        // Astra defaults to medium whatever Codex says; speed tiers stand in for service tiers.
        let mut astra = model("openai.gpt-6-astra");
        astra["additionalSpeedTiers"] = json!(["fast"]);
        astra["defaultServiceTier"] = json!("missing");
        let caps = capabilities(&astra);
        assert_eq!(caps["optionDescriptors"][0]["currentValue"], "medium");
        assert_eq!(
            caps["optionDescriptors"][1]["options"],
            json!([{"id":"default","label":"Standard","isDefault":true},{"id":"fast","label":"Fast"}])
        );
        assert_eq!(
            capabilities(&json!({"model":"bare"})),
            json!({"optionDescriptors":[]})
        );
    }

    #[test]
    fn listed_models_merge_custom_rows_and_prefer_the_default() {
        let mut first = model("gpt-5.6-terra");
        first["isDefault"] = json!(true);
        let mut built_in = parse_models(&json!({"data":[first, model("gpt-5.6-sol")]}));
        built_in[1]["shortName"] = json!("Sol");
        let rows = json!([{"slug":"gpt-5.6-sol","name":"Renamed","isCustom":true,"capabilities":null},
            {"slug":"mine","name":"mine","isCustom":true,"capabilities":null},
            {"slug":"own","name":"Own","isCustom":true,"capabilities":{"optionDescriptors":[]}}]);
        let models = listed(&built_in, &rows, &Options::default());
        let slugs: Vec<_> = models.iter().map(|m| m["slug"].as_str().unwrap()).collect();
        assert_eq!(slugs, ["gpt-5.6-terra", "gpt-5.6-sol", "mine", "own"]);
        // Sol outranks Terra, so it becomes the default.
        assert!(models[0].get("isDefault").is_none());
        assert_eq!(models[1]["isDefault"], true);
        assert_eq!(models[1]["name"], "Renamed");
        assert!(models[1].get("shortName").is_none());
        assert_eq!(models[2]["capabilities"], built_in[0]["capabilities"]);
        assert_eq!(models[3]["capabilities"], json!({"optionDescriptors":[]}));
    }

    #[test]
    fn configured_tier_and_daybreak_pick_the_defaults() {
        let mut entry = model("gpt-5.6-sol");
        entry["serviceTiers"] = json!([{"id":"priority","name":"Fast","description":""}]);
        entry["availableAccessPrograms"] =
            json!({"cyber":["standard","daybreakRed","daybreakBlue"]});
        let built_in = parse_models(&json!({"data":[entry]}));
        let options = Options {
            service_tier: Some("fast".into()),
            daybreak: Some(true),
            cyber_unavailable: false,
        };
        let models = listed(&built_in, &json!([]), &options);
        let descriptors = &models[0]["capabilities"]["optionDescriptors"];
        assert_eq!(descriptors[1]["currentValue"], "priority");
        assert_eq!(descriptors[1]["options"][1]["isDefault"], true);
        assert!(descriptors[1]["options"][0].get("isDefault").is_none());
        assert_eq!(descriptors[2]["currentValue"], "daybreakBlue");
        // An unread config leaves the programs offered without a default.
        let unknown = listed(&built_in, &json!([]), &Options::default());
        let cyber = &unknown[0]["capabilities"]["optionDescriptors"][2];
        assert!(cyber.get("currentValue").is_none());
        assert!(
            cyber["options"]
                .as_array()
                .unwrap()
                .iter()
                .all(|o| o.get("isDefault").is_none())
        );
        // An API key with the programs turned off, and custom models, offer none.
        let off = Options {
            cyber_unavailable: true,
            ..Options::default()
        };
        let models = listed(
            &built_in,
            &json!([{"slug":"c","name":"c","capabilities":null}]),
            &off,
        );
        assert_eq!(
            models[0]["capabilities"]["optionDescriptors"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let options = Options {
            daybreak: Some(false),
            ..Options::default()
        };
        let models = listed(
            &built_in,
            &json!([{"slug":"c","name":"c","capabilities":null}]),
            &options,
        );
        assert_eq!(
            models[0]["capabilities"]["optionDescriptors"][2]["currentValue"],
            "standard"
        );
        assert_eq!(
            models[1]["capabilities"]["optionDescriptors"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn semver_orders_like_compare_semver_versions() {
        let v = |text| semver(text).unwrap();
        assert!(v("0.152.9") < v("0.153.0"));
        assert!(v("0.153.0-alpha.1") < v("0.153.0"));
        assert!(v("0.153.0-alpha.1") < v("0.153.0-alpha.2"));
        assert!(v("0.153.0-alpha") < v("0.153.0-alpha.1"));
        assert!(v("0.153.0-1") < v("0.153.0-alpha"));
        assert!(v("1.2") == v("1.2.0+build"));
        assert!(v("v1.2.3") == v("1.2.3"));
        assert!(semver("1.2.3.4").is_none());
        assert!(semver("x.1.2").is_none());
    }

    #[test]
    fn the_manifest_marks_legacy_models_and_those_the_cli_is_too_old_for() {
        let built_in =
            parse_models(&json!({"data":[model("gpt-5.6-sol"), model("openai.gpt-6-astra")]}));
        let models = listed(
            &built_in,
            &json!([{"slug":"gpt-5.5","name":"x","capabilities":null}]),
            &Options::default(),
        );
        assert_eq!(models[0]["isLegacy"], true);
        assert!(models[1].get("isLegacy").is_none());
        // A custom slug is never classified, even when the manifest knows it.
        assert!(models[2].get("isLegacy").is_none());
        let required = update_required(Some("0.150.0"), &json!(models));
        let slugs: Vec<_> = required
            .iter()
            .map(|m| m["slug"].as_str().unwrap())
            .collect();
        assert_eq!(slugs, ["gpt-6.1-sol", "gpt-6-luna"]);
        assert_eq!(required[1]["minVersion"], "0.155.0");
        assert_eq!(update_required(Some("0.155.0"), &json!(models)).len(), 0);
        assert_eq!(update_required(None, &json!(models)).len(), 0);
        assert_eq!(update_required(Some("unknown"), &json!(models)).len(), 0);
    }

    #[test]
    fn cyber_access_config_decodes_like_node() {
        assert_eq!(cyber_access(&json!({})), Some((None, None)));
        assert_eq!(
            cyber_access(
                &json!({"daybreak":true,"features":{"api_key_cyber_access_programs":false}})
            ),
            Some((Some(true), Some(false)))
        );
        assert_eq!(cyber_access(&json!({"features":null})), Some((None, None)));
        assert_eq!(cyber_access(&json!({"daybreak":"yes"})), None);
        assert_eq!(cyber_access(&json!({"features":[]})), None);
        assert_eq!(cyber_access(&json!(null)), None);
    }

    #[test]
    fn skills_prefer_the_cwd_entry() {
        let response = json!({"data":[
            {"cwd":"/a","skills":[{"name":"one","path":"/a/one","enabled":true,"description":"",
                "scope":"repo","interface":{"displayName":"One","shortDescription":"Short"}}]},
            {"cwd":"/b","skills":[{"name":"two","path":"/b/two","enabled":false,"shortDescription":"Own"}]}]});
        assert_eq!(
            parse_skills(&response, "/a"),
            json!([{"name":"one","path":"/a/one","enabled":true,"scope":"repo","displayName":"One",
                "shortDescription":"Short"}])
            .as_array()
            .unwrap()
            .clone()
        );
        let all = parse_skills(&response, "/elsewhere");
        assert_eq!(all.len(), 2);
        assert_eq!(all[1]["shortDescription"], "Own");
    }
}
