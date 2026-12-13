//! Grok Build's live catalog, as Node's `checkCursorProviderStatus` reads it: `/v1/me` and
//! `/v1/models` over HTTP, so a signed-in startup does not start the SDK worker.
use serde_json::{Value, json};
use std::{collections::BTreeSet, io::Read, path::Path, sync::mpsc, thread, time::Duration};

const TIMEOUT_MS: u64 = 15_000;
const MAX_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct Status {
    fields: Value,
    /// The models the catalog lists, when it answered.
    models: Option<Vec<Value>>,
}

impl Status {
    pub(super) fn fields(&self) -> Value {
        self.fields.clone()
    }

    /// The listed models then the custom ones, or `None` to keep the pending list.
    pub(super) fn models(&self, custom: &Value) -> Option<Vec<Value>> {
        let models = self.models.clone()?;
        Some(crate::provider_jobs::with_custom_models(models, custom, &json!({"optionDescriptors":[]})))
    }
}

#[derive(Debug)]
struct Failure {
    status: Option<u16>,
    code: Option<String>,
}

impl Failure {
    const OTHER: Self = Self { status: None, code: None };

    fn authentication(&self) -> bool {
        self.status == Some(401)
    }

    fn plan_required(&self) -> bool {
        self.code.as_deref() == Some("plan_required")
    }

    /// Enterprise teams can block account labels while model discovery still works.
    fn account_blocked(&self) -> bool {
        self.status == Some(403) && !self.plan_required()
    }
}

fn get(base: &str, key: &str, path: &str, timeout: Duration) -> Result<Value, Failure> {
    let read = |response: ureq::Response| -> Option<Value> {
        let mut body = Vec::new();
        response.into_reader().take(MAX_BYTES + 1).read_to_end(&mut body).ok()?;
        (body.len() as u64 <= MAX_BYTES).then(|| serde_json::from_slice(&body).ok()).flatten()
    };
    match ureq::AgentBuilder::new()
        .redirects(0)
        .build()
        .get(&format!("{base}{path}"))
        .timeout(timeout)
        .set("Authorization", &format!("Bearer {key}"))
        .call()
    {
        Ok(response) => read(response).ok_or(Failure::OTHER),
        Err(ureq::Error::Status(status, response)) => {
            let body = read(response).unwrap_or_default();
            let error = if body["error"].is_object() { &body["error"] } else { &body };
            Err(Failure { status: Some(status), code: error["code"].as_str().map(str::to_owned) })
        }
        Err(_) => Err(Failure::OTHER),
    }
}

/// The signed-in user, if the team shows it, and the listed models.
fn read(base: &str, key: &str, timeout: Duration) -> Result<(Value, Vec<Value>), Failure> {
    let (user, models) = thread::scope(|scope| {
        let user = scope.spawn(|| get(base, key, "/v1/me", timeout));
        let models = get(base, key, "/v1/models", timeout);
        (user.join().unwrap_or(Err(Failure::OTHER)), models)
    });
    let user = match user {
        Ok(user) if user["apiKeyName"].is_string() && user["createdAt"].is_string() => user,
        Ok(_) => return Err(Failure::OTHER),
        Err(failure) if failure.account_blocked() => Value::Null,
        Err(failure) => return Err(failure),
    };
    let items = models?["items"].as_array().cloned().ok_or(Failure::OTHER)?;
    if !items.iter().all(|model| model["id"].is_string() && model["displayName"].is_string()) {
        return Err(Failure::OTHER);
    }
    Ok((user, items))
}

/// [`read`] within `timeout`, tried once more when it runs out: api.cursor.com is
/// intermittently slow, and one slow read should not flip the provider to error.
fn read_in_time(base: &str, key: &str, timeout: Duration) -> Option<Result<(Value, Vec<Value>), Failure>> {
    (0..2).find_map(|_| {
        let (sender, receiver) = mpsc::channel();
        let (base, key) = (base.to_owned(), key.to_owned());
        // Detached: its own, slightly longer request timeout ends it once nobody waits.
        thread::spawn(move || sender.send(read(&base, &key, timeout + Duration::from_secs(1))));
        receiver.recv_timeout(timeout).ok()
    })
}

pub(super) fn probe(dir: &Path, instance: &str, environment: &[(String, String)]) -> Status {
    let base = super::environment_value(environment, "CURSOR_BACKEND_URL")
        .unwrap_or_else(|| "https://api.cursor.com".into());
    let timeout = super::probe_timeout("CURSOR", TIMEOUT_MS);
    let key = environment
        .iter()
        .rev()
        .find(|(name, _)| name == "CURSOR_API_KEY" || (cfg!(windows) && name.eq_ignore_ascii_case("CURSOR_API_KEY")))
        .map(|(_, value)| value.trim().to_owned())
        .filter(|key| !key.is_empty());
    let browser = key.is_none();
    let Some(key) = key.or_else(|| crate::serve::usage::stored_cursor_key(dir, instance)) else {
        return failed("unauthenticated", "Sign in with Grok Build or add CURSOR_API_KEY in provider settings.");
    };
    from_read(read_in_time(base.trim_end_matches('/'), &key, timeout), browser, timeout)
}

fn failed(auth: &str, message: &str) -> Status {
    Status {
        fields: json!({"installed":true,"version":null,"status":"error","auth":{"status":auth},"message":message}),
        models: None,
    }
}

fn from_read(read: Option<Result<(Value, Vec<Value>), Failure>>, browser: bool, timeout: Duration) -> Status {
    let (user, items) = match read {
        None => {
            let message = format!("Cursor SDK catalog request timed out after {}ms.", timeout.as_millis());
            return failed("unknown", &message);
        }
        Some(Err(failure)) => {
            let message = if failure.authentication() {
                if browser {
                    "Grok Build sign-in expired or was rejected. Sign in again in provider settings."
                } else {
                    "Cursor SDK authentication failed. Check CURSOR_API_KEY."
                }
            } else if failure.plan_required() {
                if browser {
                    "Grok Build needs a paid plan to run in T3 Code. Upgrade this account or sign in with a different one."
                } else {
                    "Grok Build needs a paid plan to run in T3 Code. Upgrade the account that owns CURSOR_API_KEY or use a key from a paid account."
                }
            } else {
                "Cursor SDK catalog request failed. Check server logs for details."
            };
            return failed(if failure.authentication() { "unauthenticated" } else { "unknown" }, message);
        }
        Some(Ok(read)) => read,
    };
    let models = discovered(&items);
    let text = |field: &str| user[field].as_str().map(str::trim).filter(|s| !s.is_empty());
    let mut auth = json!({"status":"authenticated","type":if browser {"browser"} else {"api-key"},
        "label":match (browser, text("apiKeyName")) {
            (true, _) => "Grok Build account".to_owned(),
            (false, Some(name)) => format!("Grok Build API key ({name})"),
            (false, None) => "Grok Build API key".to_owned(),
        }});
    if let Some(email) = text("userEmail") {
        auth["email"] = email.into();
    }
    let mut fields = json!({"installed":true,"version":null,"status":"ready","auth":auth});
    if models.is_empty() {
        fields["status"] = "warning".into();
        fields["message"] = "Cursor SDK model discovery returned no built-in models.".into();
    }
    Status { fields, models: Some(models) }
}

/// Node's `buildCursorDiscoveredModelsFromSdk`.
fn discovered(items: &[Value]) -> Vec<Value> {
    let mut seen = BTreeSet::new();
    items
        .iter()
        .filter_map(|model| {
            let slug = model["id"].as_str()?.trim();
            let name = model["displayName"].as_str()?.trim();
            if slug.is_empty() || name.is_empty() || !seen.insert(slug.to_owned()) {
                return None;
            }
            let aliases: Vec<&str> = model["aliases"].as_array().into_iter().flatten()
                .filter_map(Value::as_str).map(str::trim).filter(|alias| !alias.is_empty()).collect();
            let mut entry = json!({"slug":slug,"name":name,"isCustom":false,"capabilities":capabilities(model)});
            if !aliases.is_empty() {
                entry["aliases"] = json!(aliases);
            }
            Some(entry)
        })
        .collect()
}

fn option_id(parameter: &str) -> &str {
    match parameter {
        "context" => "contextWindow",
        "fast" => "fastMode",
        other => other,
    }
}

fn priority(parameter: &str) -> u8 {
    match parameter {
        "effort" | "reasoning" => 0,
        "context" => 1,
        "fast" => 2,
        "thinking" => 3,
        _ => 4,
    }
}

fn title_case(value: &str) -> String {
    value
        .split(|c: char| c.is_whitespace() || c == '_' || c == '-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Node's `buildCursorCapabilitiesFromSdkModel`: each catalog parameter becomes a control, its
/// default the one the model's default variant sets.
fn capabilities(model: &Value) -> Value {
    let mut parameters: Vec<&Value> = model["parameters"].as_array().into_iter().flatten().collect();
    // Stable: parameters of equal priority keep the catalog's order.
    parameters.sort_by_key(|parameter| priority(parameter["id"].as_str().unwrap_or_default()));
    let default_variant = model["variants"].as_array().into_iter().flatten().find(|v| v["isDefault"] == true);
    let mut seen = BTreeSet::new();
    let mut descriptors = Vec::new();
    for parameter in parameters {
        let native = parameter["id"].as_str().unwrap_or_default().trim();
        let id = option_id(native);
        if native.is_empty() || !seen.insert(id.to_owned()) {
            continue;
        }
        let values: Vec<(&str, &str)> = parameter["values"].as_array().into_iter().flatten()
            .filter_map(|entry| {
                let value = entry["value"].as_str()?.trim();
                let label = entry["displayName"].as_str().map(str::trim).filter(|l| !l.is_empty());
                (!value.is_empty()).then(|| (value, label.unwrap_or(value)))
            })
            .collect();
        if values.is_empty() {
            continue;
        }
        let label = parameter["displayName"].as_str().map(str::trim).filter(|l| !l.is_empty())
            .map_or_else(|| title_case(id), str::to_owned);
        let default = default_variant.and_then(|variant| {
            variant["params"].as_array()?.iter().find(|p| p["id"] == native)?["value"].as_str()
        });
        let lowered: BTreeSet<String> = values.iter().map(|(value, _)| value.to_lowercase()).collect();
        if values.len() == 2 && lowered.contains("true") && lowered.contains("false") {
            let mut descriptor = json!({"id":id,"label":label,"type":"boolean"});
            if let Some(default @ ("true" | "false")) = default {
                descriptor["currentValue"] = (default == "true").into();
            }
            descriptors.push(descriptor);
            continue;
        }
        let options: Vec<Value> = values.iter().map(|(value, label)| {
            let mut option = json!({"id":value,"label":label});
            if Some(*value) == default {
                option["isDefault"] = true.into();
            }
            option
        }).collect();
        let mut descriptor = json!({"id":id,"label":label,"type":"select","options":options});
        if let Some(current) = default.filter(|d| values.iter().any(|(value, _)| value == d)) {
            descriptor["currentValue"] = current.into();
        }
        descriptors.push(descriptor);
    }
    json!({"optionDescriptors":descriptors})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    /// Answers each path with its response, in whatever order the requests arrive.
    fn serve(responses: &[(&str, &str, &str)]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let responses: Vec<(String, String)> = responses
            .iter()
            .map(|(path, status, body)| {
                (format!("GET {path} HTTP/1.1"), format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ))
            })
            .collect();
        thread::spawn(move || {
            for _ in 0..responses.len() {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines().map(Result::unwrap);
                let request = lines.next().unwrap();
                assert!(lines.take_while(|l| !l.is_empty()).any(|l| l.eq_ignore_ascii_case("authorization: Bearer key-1")));
                let (_, response) = responses.iter().find(|(line, _)| *line == request).unwrap();
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        base
    }

    const USER: &str = r#"{"apiKeyName":"laptop","createdAt":"2026-01-01","userEmail":" dev@example.com "}"#;
    const MODELS: &str = r#"{"items":[
        {"id":"composer-2","displayName":"Composer 2","aliases":[" c2 ",""],
         "parameters":[
            {"id":"thinking","values":[{"value":"false"},{"value":"true"}]},
            {"id":"fast","displayName":"Fast","values":[{"value":"true"},{"value":"false"}]},
            {"id":"context","values":[{"value":"200k","displayName":"200K"},{"value":"1m","displayName":"1M"}]},
            {"id":"reasoning_effort","values":[{"value":" "}]}],
         "variants":[{"params":[{"id":"context","value":"200k"},{"id":"fast","value":"true"}],"displayName":"Default","isDefault":true}]},
        {"id":"composer-2","displayName":"Duplicate"},
        {"id":"grok-4","displayName":"Grok 4"}]}"#;

    #[test]
    fn a_signed_in_key_lists_the_catalog_with_its_controls() {
        let base = serve(&[("/v1/me", "200 OK", USER), ("/v1/models", "200 OK", MODELS)]);
        let read = read_in_time(&base, "key-1", Duration::from_secs(5));
        let status = from_read(read, false, Duration::from_secs(5));
        assert_eq!(status.fields, json!({"installed":true,"version":null,"status":"ready",
            "auth":{"status":"authenticated","type":"api-key","label":"Grok Build API key (laptop)","email":"dev@example.com"}}));
        let models = status.models(&json!(["my-model"])).unwrap();
        assert_eq!(models.iter().map(|m| m["slug"].as_str().unwrap()).collect::<Vec<_>>(), ["composer-2", "grok-4", "my-model"]);
        assert_eq!(models[0]["aliases"], json!(["c2"]));
        assert_eq!(models[0]["capabilities"]["optionDescriptors"], json!([
            // Node title-cases the option id without splitting camelCase.
            {"id":"contextWindow","label":"Contextwindow","type":"select","currentValue":"200k",
             "options":[{"id":"200k","label":"200K","isDefault":true},{"id":"1m","label":"1M"}]},
            {"id":"fastMode","label":"Fast","type":"boolean","currentValue":true},
            {"id":"thinking","label":"Thinking","type":"boolean"},
        ]));
        assert_eq!(models[1]["capabilities"], json!({"optionDescriptors":[]}));
        assert_eq!(models[2]["isCustom"], true);
    }

    #[test]
    fn a_blocked_account_label_still_lists_models_and_an_empty_catalog_warns() {
        let base = serve(&[("/v1/me", "403 Forbidden", r#"{"error":{"code":"forbidden"}}"#), ("/v1/models", "200 OK", r#"{"items":[]}"#)]);
        let status = from_read(read_in_time(&base, "key-1", Duration::from_secs(5)), true, Duration::from_secs(5));
        assert_eq!(status.fields, json!({"installed":true,"version":null,"status":"warning",
            "auth":{"status":"authenticated","type":"browser","label":"Grok Build account"},
            "message":"Cursor SDK model discovery returned no built-in models."}));
    }

    #[test]
    fn rejected_keys_and_unpaid_plans_say_what_to_do() {
        let base = serve(&[("/v1/me", "401 Unauthorized", "{}"), ("/v1/models", "401 Unauthorized", "{}")]);
        let status = from_read(read_in_time(&base, "key-1", Duration::from_secs(5)), false, Duration::from_secs(5));
        assert_eq!(status.fields["auth"], json!({"status":"unauthenticated"}));
        assert_eq!(status.fields["message"], "Cursor SDK authentication failed. Check CURSOR_API_KEY.");
        assert!(status.models(&json!([])).is_none());

        let plan = r#"{"error":{"code":"plan_required","message":"upgrade"}}"#;
        let base = serve(&[("/v1/me", "403 Forbidden", plan), ("/v1/models", "403 Forbidden", plan)]);
        let status = from_read(read_in_time(&base, "key-1", Duration::from_secs(5)), true, Duration::from_secs(5));
        assert_eq!(status.fields["auth"], json!({"status":"unknown"}));
        assert!(status.fields["message"].as_str().unwrap().starts_with("Grok Build needs a paid plan"));
    }

    #[test]
    fn a_catalog_that_never_answers_times_out_after_one_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let status = from_read(read_in_time(&base, "key-1", Duration::from_millis(200)), false, Duration::from_millis(200));
        drop(listener);
        assert_eq!(status.fields["message"], "Cursor SDK catalog request timed out after 200ms.");
        assert_eq!(status.fields["status"], "error");
    }
}
