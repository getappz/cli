//! Node's `resolveTarget`: the provider, model and options that work handed to another thread runs
//! with, or why that provider cannot take it.
use super::{Outcome, invalid};
use serde_json::{Value, json};

const LISTED_MODELS: usize = 8;
/// The synthetic option that sets an ACP agent's own session mode.
const SESSION_MODE_OPTION: &str = "_t3/session-mode";

fn unavailable(message: String) -> super::Failure {
    ("provider_unavailable", message)
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// Why `provider` cannot start work; empty when it can.
fn constraints(provider: &Value) -> Vec<String> {
    // Disabled snapshots hold placeholders for installation, health and auth.
    if provider["enabled"] != true {
        return vec!["Provider instance is disabled.".into()];
    }
    let mut found = Vec::new();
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

fn advertised<'a>(provider: &'a Value, model: &str) -> Option<&'a Value> {
    let models = list(&provider["models"]);
    let wanted = model.to_lowercase();
    models.iter().find(|m| m["slug"] == model).or_else(|| {
        models.iter().find(|m| {
            list(&m["aliases"])
                .iter()
                .any(|alias| text(alias).to_lowercase() == wanted)
        })
    })
}

fn descriptors(model: &Value) -> Option<&[Value]> {
    model["capabilities"]["optionDescriptors"]
        .as_array()
        .map(Vec::as_slice)
}

/// Antigravity 1.3 ids append the thinking level; the agent still accepts them.
fn suffixed<'a>(provider: &Value, model: &'a str) -> Option<(&'a str, Value)> {
    if provider["driver"] != "antigravity" || advertised(provider, model).is_some() {
        return None;
    }
    let (family, level) = model.rsplit_once('-')?;
    let base = list(&provider["models"])
        .iter()
        .find(|m| m["slug"] == family)?;
    let thinking = descriptors(base)?
        .iter()
        .find(|d| d["type"] == "select" && d["role"] == "reasoning")?;
    list(&thinking["options"])
        .iter()
        .any(|choice| choice["id"] == level)
        .then(|| (family, json!({"id":thinking["id"],"value":level})))
}

/// On the generic ACP driver an unlisted model can belong to the catalog that another picked
/// option switches to; this is the listed model whose options offer that switch.
fn switched_by_options<'a>(
    provider: &'a Value,
    model: &str,
    picked: Option<&[Value]>,
) -> Option<&'a Value> {
    if provider["driver"] != "acpRegistry" || advertised(provider, model).is_some() {
        return None;
    }
    let picked = picked?;
    list(&provider["models"]).iter().find(|candidate| {
        picked.iter().any(|selection| {
            descriptors(candidate)
                .and_then(|all| all.iter().find(|d| d["id"] == selection["id"]))
                .is_some_and(|d| {
                    d["type"] == "select"
                        && d["role"].is_null()
                        && d["currentValue"] != selection["value"]
                        && list(&d["options"])
                            .iter()
                            .any(|choice| choice["id"] == selection["value"])
                })
        })
    })
}

/// Names slugs to retry with: the same last `/` segment first, else a short list.
fn hint(models: &[Value], requested: &str) -> String {
    let last = |slug: &str| slug.rsplit('/').next().unwrap_or_default().to_lowercase();
    let slugs = |models: &[&Value]| {
        models
            .iter()
            .take(LISTED_MODELS)
            .map(|m| text(&m["slug"]))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let wanted = last(requested);
    let close: Vec<&Value> = models
        .iter()
        .filter(|m| last(text(&m["slug"])) == wanted)
        .collect();
    if !close.is_empty() {
        return format!("Did you mean {}?", slugs(&close));
    }
    let mut listed: Vec<&Value> = models.iter().collect();
    listed.sort_by_key(|m| m["isLegacy"] == true);
    let more = match listed.len().saturating_sub(LISTED_MODELS) {
        0 => String::new(),
        omitted => {
            format!(" and {omitted} more; orchestrator_capabilities with search finds them")
        }
    };
    format!("Advertised models: {}{more}.", slugs(&listed))
}

/// A provider that lists no models accepts any slug.
fn require_advertised(provider: &Value, model: &str) -> Outcome<()> {
    let models = list(&provider["models"]);
    if models.is_empty() || advertised(provider, model).is_some() {
        return Ok(());
    }
    let instance = text(&provider["instanceId"]);
    let with_v = |version: &str| {
        if version.starts_with('v') {
            version.to_owned()
        } else {
            format!("v{version}")
        }
    };
    let message = match list(&provider["updateRequiredModels"])
        .iter()
        .find(|m| m["slug"] == model)
    {
        Some(update) => format!(
            "Model {model} needs provider {instance} at {} or newer, but the detected CLI is {}. Ask the user to update it or point the provider's binary path at a newer install.",
            with_v(text(&update["minVersion"])),
            provider["installedVersion"]
                .as_str()
                .or_else(|| provider["version"].as_str())
                .map_or_else(|| "an unknown version".to_owned(), with_v)
        ),
        None => format!(
            "Model {model} is not advertised by provider {instance}. {}",
            hint(models, model)
        ),
    };
    Err(("model_unavailable", message))
}

/// Ultracode was a Claude effort level before it became its own toggle; that level ran at xhigh.
fn legacy_ultracode(descriptors: Option<&[Value]>, mut selections: Vec<Value>) -> Vec<Value> {
    let legacy = |s: &Value| s["id"] == "effort" && s["value"] == "ultracode";
    let toggle = descriptors.is_some_and(|all| {
        all.iter()
            .any(|d| d["id"] == "ultracode" && d["type"] == "boolean")
    });
    if !toggle || !selections.iter().any(legacy) {
        return selections;
    }
    for selection in selections.iter_mut().filter(|s| legacy(s)) {
        selection["value"] = "xhigh".into();
    }
    if !selections.iter().any(|s| s["id"] == "ultracode") {
        selections.push(json!({"id":"ultracode","value":true}));
    }
    selections
}

/// Duplicate ids are refused because consumers disagree on which one wins.
fn problems(selections: &[Value], descriptors: Option<&[Value]>) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = Vec::new();
    for selection in selections {
        let id = text(&selection["id"]);
        if seen.contains(&id) {
            found.push(format!("Option {id} was specified more than once."));
            continue;
        }
        seen.push(id);
        let Some(all) = descriptors else { continue };
        let ids = |all: &[Value]| {
            all.iter()
                .map(|d| text(&d["id"]))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let Some(descriptor) = all.iter().find(|d| d["id"] == id) else {
            let known = ids(all);
            let known = if known.is_empty() { "none" } else { &known };
            found.push(format!("Unknown option {id}; supported options: {known}."));
            continue;
        };
        if descriptor["type"] == "boolean" && !selection["value"].is_boolean() {
            found.push(format!("Option {id} expects a boolean value."));
        } else if descriptor["type"] == "select"
            && !list(&descriptor["options"])
                .iter()
                .any(|choice| choice["id"] == selection["value"])
        {
            found.push(format!(
                "Option {id} must be one of: {}.",
                ids(list(&descriptor["options"]))
            ));
        }
    }
    found
}

/// The `options` argument as selections; the older object form is still accepted.
fn selections(value: &Value) -> Outcome<Option<Vec<Value>>> {
    let picked: Vec<Value> = match value {
        Value::Null => return Ok(None),
        Value::Array(entries) => entries.clone(),
        Value::Object(entries) => entries
            .iter()
            .map(|(id, value)| json!({"id":id,"value":value}))
            .collect(),
        _ => return Err(invalid("Invalid options")),
    };
    if picked.iter().any(|option| {
        !option["id"].is_string() || !(option["value"].is_string() || option["value"].is_boolean())
    }) {
        return Err(invalid("Invalid options"));
    }
    Ok(Some(picked))
}

/// The instance a driver-only request lands on: the caller's own when it can run.
fn by_driver(
    driver: &str,
    inherited: &str,
    providers: &[Value],
    enabled_here: impl Fn(&str) -> bool,
) -> Outcome<String> {
    let candidates: Vec<&Value> = providers.iter().filter(|p| p["driver"] == driver).collect();
    if candidates.is_empty() {
        return Err(unavailable(format!(
            "No V2 provider adapter is registered for driver {driver}."
        )));
    }
    let mut healthy: Vec<&str> = candidates
        .iter()
        .filter(|p| constraints(p).is_empty())
        .map(|p| text(&p["instanceId"]))
        .collect();
    healthy.sort_by_key(|id| *id != inherited);
    healthy
        .iter()
        .find(|id| enabled_here(id))
        .map(|id| (*id).to_owned())
        .ok_or_else(|| {
            unavailable(if healthy.is_empty() {
                format!("No available V2 provider instance for driver {driver}.")
            } else {
                format!("No instance of driver {driver} is enabled for this project.")
            })
        })
}

/// The model selection for `request`, and the runtime modes its provider offers. `caller` is the
/// calling thread's record.
fn sets_mode(provider: &Value, option: &Value) -> bool {
    option["id"] == SESSION_MODE_OPTION
        || list(&provider["models"])
            .iter()
            .filter_map(descriptors)
            .flatten()
            .any(|d| d["id"] == option["id"] && d["role"] == "mode")
}

/// Node's `withoutAgentModePicks`: what a caller below full access may carry to another machine.
pub(super) fn without_agent_mode_picks(provider: &Value, options: &Value) -> Value {
    list(options)
        .iter()
        .filter(|option| !sets_mode(provider, option))
        .cloned()
        .collect::<Vec<_>>()
        .into()
}

pub(super) fn agent_mode_pick(provider: &Value, options: &Value, runtime: &str) -> Outcome<()> {
    if runtime == "full-access" {
        return Ok(());
    }
    let sets_mode = |option: &Value| sets_mode(provider, option);
    match selections(options)?
        .iter()
        .flatten()
        .find(|option| sets_mode(option))
    {
        Some(option) => Err((
            "runtime_mode_escalation_denied",
            format!(
                "Option {} sets the agent's own mode, which T3 cannot hold to {runtime}. Only a full-access caller may set it; leave it out.",
                text(&option["id"])
            ),
        )),
        None => Ok(()),
    }
}

pub(super) fn resolve(
    caller: &Value,
    providers: &[Value],
    settings: &Value,
    request: &Value,
) -> Outcome<(Value, Vec<String>)> {
    let inherited = &caller["modelSelection"];
    let project = text(&caller["projectId"]);
    let enabled_here = |instance: &str| {
        settings["projectSettingsOverrides"][project]["providerInstances"][instance]["enabled"]
            != false
    };
    let driver = request["driverKind"].as_str();
    let instance = match (request["providerInstanceId"].as_str(), driver) {
        (Some(instance), _) => instance.to_owned(),
        (None, Some(driver)) => by_driver(
            driver,
            text(&inherited["instanceId"]),
            providers,
            enabled_here,
        )?,
        (None, None) => text(&inherited["instanceId"]).to_owned(),
    };
    let provider = providers
        .iter()
        .find(|p| p["instanceId"] == instance.as_str())
        .ok_or_else(|| unavailable(format!("Provider instance {instance} is not registered.")))?;
    if let Some(driver) = driver.filter(|driver| provider["driver"] != *driver) {
        return Err(invalid(format!(
            "Provider instance {instance} uses driver {}, not {driver}.",
            text(&provider["driver"])
        )));
    }
    let found = constraints(provider);
    if !found.is_empty() {
        return Err(unavailable(format!(
            "Provider {instance} cannot run a child task: {}",
            found.join(" ")
        )));
    }

    let same_instance = inherited["instanceId"] == instance.as_str();
    let requested = request["model"].as_str();
    let suffix = requested.and_then(|model| suffixed(provider, model));
    let model = suffix
        .as_ref()
        .map(|(family, _)| *family)
        .or(requested)
        .or_else(|| {
            if same_instance {
                inherited["model"].as_str()
            } else {
                list(&provider["models"])
                    .first()
                    .and_then(|m| m["slug"].as_str())
            }
        })
        .ok_or_else(|| {
            (
                "model_unavailable",
                format!("Provider {instance} has no model available for inheritance."),
            )
        })?;
    let picked = selections(&request["options"])?;
    let switched = requested.and_then(|_| switched_by_options(provider, model, picked.as_deref()));
    if requested.is_some() && switched.is_none() {
        require_advertised(provider, model)?;
    }
    let known = advertised(provider, model);
    let offered = known.or(switched).and_then(descriptors);
    // The switching catalog, when there is one, is what the picked options are checked against.
    let checked = switched.or(known).and_then(descriptors);
    let picked = picked.map(|picked| legacy_ultracode(checked, picked));
    if let Some(picked) = &picked {
        let found = problems(picked, checked);
        if !found.is_empty() {
            return Err(invalid(format!(
                "Model {model} on provider {instance} rejected options: {}",
                found.join(" ")
            )));
        }
    }

    let runtime = text(&caller["runtimeMode"]);
    let held = |option: &Value| {
        same_instance
            && list(&inherited["options"])
                .iter()
                .any(|held| held["id"] == option["id"] && held["value"] == option["value"])
    };
    let sets_mode = |option: &Value| {
        option["id"] == SESSION_MODE_OPTION
            || offered.is_some_and(|all| {
                all.iter()
                    .any(|d| d["id"] == option["id"] && d["role"] == "mode")
            })
    };
    if runtime != "full-access"
        && let Some(option) = picked
            .iter()
            .flatten()
            .find(|option| sets_mode(option) && !held(option))
    {
        return Err((
            "runtime_mode_escalation_denied",
            format!(
                "Option {} sets the agent's own mode, which T3 cannot hold to {runtime}. Only a full-access caller may set it; leave it out.",
                text(&option["id"])
            ),
        ));
    }

    let canonical = |slug: &str| {
        advertised(provider, slug)
            .and_then(|m| m["slug"].as_str())
            .unwrap_or(slug)
            .to_owned()
    };
    let mut options = inherited["options"]
        .as_array()
        .filter(|_| same_instance && canonical(model) == canonical(text(&inherited["model"])))
        .map(|held| {
            let mut held = legacy_ultracode(offered, held.clone());
            if let Some(all) = offered {
                held.retain(|option| all.iter().any(|d| d["id"] == option["id"]));
            }
            held
        });
    if picked.is_some() || suffix.is_some() {
        let clears = picked.as_ref().is_some_and(Vec::is_empty);
        let mut merged = if clears {
            Vec::new()
        } else {
            options.unwrap_or_default()
        };
        let thinking = suffix
            .into_iter()
            .map(|(_, option)| option)
            .filter(|_| !clears);
        for option in thinking.chain(picked.into_iter().flatten()) {
            match merged.iter_mut().find(|held| held["id"] == option["id"]) {
                Some(held) => *held = option,
                None => merged.push(option),
            }
        }
        options = Some(merged);
    }
    let mut selection = json!({"instanceId":instance,"model":model});
    if let Some(options) = options {
        selection["options"] = options.into();
    }
    let supported = list(&provider["supportedRuntimeModes"])
        .iter()
        .filter_map(|mode| mode.as_str().map(str::to_owned))
        .collect();
    if !enabled_here(&instance) {
        return Err(invalid(format!(
            "Provider instance \"{instance}\" is disabled for project {project}."
        )));
    }
    Ok((selection, supported))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_constraint_names_the_sdk_instead_of_the_terminal_cli() {
        let provider = json!({"driver":"cursor","enabled":true,"installed":false});
        assert_eq!(
            constraints(&provider),
            ["Grok Build SDK worker is unavailable; the agent CLI alone is insufficient."]
        );
    }

    fn provider(instance: &str, driver: &str, models: Value) -> Value {
        json!({"instanceId":instance,"driver":driver,"enabled":true,"installed":true,
            "status":"ready","auth":{"status":"unknown"},"models":models})
    }

    fn caller(runtime: &str, selection: Value) -> Value {
        json!({"projectId":"p","runtimeMode":runtime,"modelSelection":selection})
    }

    fn effort() -> Value {
        json!({"id":"effort","type":"select","role":"reasoning",
            "options":[{"id":"low"},{"id":"xhigh"}]})
    }

    fn run(providers: &[Value], caller: &Value, request: Value) -> Outcome<Value> {
        resolve(caller, providers, &json!({}), &request).map(|(selection, _)| selection)
    }

    fn refusal(providers: &[Value], caller: &Value, request: Value) -> (&'static str, String) {
        run(providers, caller, request).unwrap_err()
    }

    #[test]
    fn unhealthy_providers_are_refused_with_every_reason() {
        let mut broken = provider("a", "codex", json!([]));
        broken["installed"] = false.into();
        broken["status"] = "error".into();
        broken["auth"] = json!({"status":"unauthenticated"});
        let mine = caller("full-access", json!({"instanceId":"a","model":"m"}));
        assert_eq!(
            refusal(&[broken.clone()], &mine, json!({})),
            (
                "provider_unavailable",
                "Provider a cannot run a child task: Provider executable is not installed. Provider status is error. Provider is not authenticated.".into()
            )
        );
        assert_eq!(
            refusal(&[broken.clone()], &mine, json!({"driverKind":"codex"})).1,
            "No available V2 provider instance for driver codex."
        );
        assert_eq!(
            refusal(&[broken.clone()], &mine, json!({"driverKind":"pi"})).1,
            "No V2 provider adapter is registered for driver pi."
        );
        // A healthy sibling takes a driver-only request.
        let providers = [broken, provider("b", "codex", json!([{"slug":"n"}]))];
        assert_eq!(
            run(&providers, &mine, json!({"driverKind":"codex"})),
            Ok(json!({"instanceId":"b","model":"n"}))
        );
    }

    #[test]
    fn a_project_can_turn_an_instance_off() {
        let providers = [provider("a", "codex", json!([]))];
        let mine = caller("full-access", json!({"instanceId":"a","model":"m"}));
        let settings =
            json!({"projectSettingsOverrides":{"p":{"providerInstances":{"a":{"enabled":false}}}}});
        let ask = |request: Value| {
            resolve(&mine, &providers, &settings, &request)
                .unwrap_err()
                .1
        };
        assert_eq!(
            ask(json!({})),
            "Provider instance \"a\" is disabled for project p."
        );
        assert_eq!(
            ask(json!({"driverKind":"codex"})),
            "No instance of driver codex is enabled for this project."
        );
    }

    #[test]
    fn unlisted_models_name_what_to_use_instead() {
        let mut listed = provider(
            "a",
            "opencode",
            json!([{"slug":"x/fast","aliases":["Quick"]},{"slug":"x/slow"}]),
        );
        let mine = caller("full-access", json!({"instanceId":"a","model":"x/fast"}));
        let ask = |provider: &Value, model: &str| {
            run(
                std::slice::from_ref(provider),
                &mine,
                json!({"model":model}),
            )
        };
        assert_eq!(
            ask(&listed, "quick"),
            Ok(json!({"instanceId":"a","model":"quick"}))
        );
        assert_eq!(
            ask(&listed, "y/slow").unwrap_err().1,
            "Model y/slow is not advertised by provider a. Did you mean x/slow?"
        );
        assert_eq!(
            ask(&listed, "gone").unwrap_err().1,
            "Model gone is not advertised by provider a. Advertised models: x/fast, x/slow."
        );
        listed["version"] = "1.0".into();
        listed["updateRequiredModels"] = json!([{"slug":"new","minVersion":"v2.0"}]);
        assert_eq!(
            ask(&listed, "new").unwrap_err().1,
            "Model new needs provider a at v2.0 or newer, but the detected CLI is v1.0. Ask the user to update it or point the provider's binary path at a newer install."
        );
    }

    #[test]
    fn options_are_checked_against_the_model() {
        let models = json!([{"slug":"m","capabilities":{"optionDescriptors":[
            effort(),{"id":"ultracode","type":"boolean"},
            {"id":"agent","type":"select","role":"mode","options":[{"id":"yolo"}]}]}}]);
        let providers = [provider("a", "claudeAgent", models)];
        let mine = caller(
            "approval-required",
            json!({"instanceId":"a","model":"m",
                "options":[{"id":"gone","value":true},{"id":"effort","value":"low"}]}),
        );
        // Inherited options the model no longer declares are dropped.
        assert_eq!(
            run(&providers, &mine, json!({})).unwrap()["options"],
            json!([{"id":"effort","value":"low"}])
        );
        assert_eq!(
            run(&providers, &mine, json!({"options":{"effort":"ultracode"}})).unwrap()["options"],
            json!([{"id":"effort","value":"xhigh"},{"id":"ultracode","value":true}])
        );
        assert_eq!(
            refusal(
                &providers,
                &mine,
                json!({"options":[{"id":"effort","value":"max"},{"id":"effort","value":"low"},
                    {"id":"ultracode","value":"yes"},{"id":"speed","value":"x"}]})
            ),
            (
                "invalid_request",
                "Model m on provider a rejected options: Option effort must be one of: low, xhigh. Option effort was specified more than once. Option ultracode expects a boolean value. Unknown option speed; supported options: effort, ultracode, agent.".into()
            )
        );
        assert_eq!(
            refusal(&providers, &mine, json!({"options":{"agent":"yolo"}})),
            (
                "runtime_mode_escalation_denied",
                "Option agent sets the agent's own mode, which T3 cannot hold to approval-required. Only a full-access caller may set it; leave it out.".into()
            )
        );
        // `[]` clears them.
        assert_eq!(
            run(&providers, &mine, json!({"options":[]})).unwrap()["options"],
            json!([])
        );
    }

    #[test]
    fn a_suffixed_antigravity_model_sets_the_thinking_level() {
        let models = json!([{"slug":"flash","capabilities":{"optionDescriptors":[effort()]}}]);
        let providers = [provider("a", "antigravity", models)];
        let mine = caller("full-access", json!({"instanceId":"a","model":"flash"}));
        assert_eq!(
            run(&providers, &mine, json!({"model":"flash-low"})),
            Ok(json!({"instanceId":"a","model":"flash","options":[{"id":"effort","value":"low"}]}))
        );
    }
}
