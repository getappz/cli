use super::*;
use serde::Deserialize;
use std::io::Read;

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    kind: Kind,
    base_url: String,
    #[serde(default)]
    api_key: Value,
}
#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Kind {
    OpenaiCompatible,
    Anthropic,
}

#[derive(Deserialize)]
struct Input {
    id: String,
    config: Option<Config>,
    #[serde(default)]
    test: bool,
    model: Option<String>,
}
#[derive(Deserialize)]
struct Entry {
    id: String,
    name: Option<String>,
    display_name: Option<String>,
}
#[derive(Deserialize)]
struct Page {
    data: Vec<Entry>,
    #[serde(default)]
    has_more: bool,
    last_id: Option<String>,
}

fn model_url(base: &str, suffix: &str) -> Result<url::Url> {
    if base.len() > 2048 {
        return Err("Invalid model API address".into());
    }
    let mut url = url::Url::parse(base)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some_and(|s| !s.is_empty())
        || url.fragment().is_some_and(|s| !s.is_empty())
    {
        return Err("Invalid model API address".into());
    }
    url.set_query(None);
    url.set_fragment(None);
    url.set_path(&format!("{}{suffix}", url.path().trim_end_matches('/')));
    Ok(url)
}

fn send(
    agent: &ureq::Agent,
    url: &url::Url,
    kind: Kind,
    key: &str,
    body: Option<Value>,
    deadline: std::time::Instant,
) -> Result<Value> {
    let remaining = deadline
        .checked_duration_since(std::time::Instant::now())
        .ok_or("Model API timed out")?;
    let mut request = agent
        .request(if body.is_some() { "POST" } else { "GET" }, url.as_str())
        .timeout(remaining);
    if kind == Kind::Anthropic {
        request = request.set("anthropic-version", "2023-06-01");
    }
    if !key.is_empty() {
        request = if kind == Kind::Anthropic {
            request.set("x-api-key", key)
        } else {
            request.set("Authorization", &format!("Bearer {key}"))
        };
    }
    let response = if let Some(body) = body {
        request
            .set("Content-Type", "application/json")
            .send_string(&body.to_string())
    } else {
        request.call()
    };
    let response = response.map_err(|_| "Model provider request failed")?;
    if !(200..300).contains(&response.status()) {
        return Err("Model provider request failed".into());
    }
    let mut bytes = vec![];
    response
        .into_reader()
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err("Model provider response too large".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) fn list(
    dir: &Path,
    payload: Value,
    mut authorized: impl FnMut() -> bool,
) -> Result<Value> {
    if !authorized() {
        return Err("Access denied".into());
    }
    let input: Input = serde_json::from_value(payload)?;
    if input.id.trim().is_empty() {
        return Err("Missing generator id".into());
    }
    let settings = match fs::read(dir.join("settings.json")) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Value::Null,
        Err(e) => return Err(e.into()),
    };
    let saved = settings["textGenerators"]
        .get(&input.id)
        .map(|v| serde_json::from_value::<Config>(v.clone()))
        .transpose()?;
    let mut config = input
        .config
        .or_else(|| saved.clone())
        .ok_or("Text generator no longer exists")?;
    if config.api_key == "••••••" {
        config.api_key = saved
            .filter(|s| s.base_url == config.base_url)
            .map(|s| s.api_key)
            .unwrap_or(Value::Null);
    }
    let key = match &config.api_key {
        Value::String(key) => key.as_str(),
        Value::Null => "",
        _ => return Err("Secret-reference resolution unavailable".into()),
    };
    if key.chars().any(char::is_control) {
        return Err("Invalid API key".into());
    }
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let deadline = std::time::Instant::now() + Duration::from_secs(25);
    let mut models: Vec<(String, String)> = vec![];
    let mut anthropic_models = std::collections::HashMap::new();
    let mut after: Option<String> = None;
    for _ in 0..10 {
        if !authorized() {
            return Err("Access denied".into());
        }
        let mut url = model_url(&config.base_url, "/models")?;
        if config.kind == Kind::Anthropic {
            url.query_pairs_mut().append_pair("limit", "1000");
            if let Some(cursor) = &after {
                url.query_pairs_mut().append_pair("after_id", cursor);
            }
        }
        let page: Page =
            serde_json::from_value(send(&agent, &url, config.kind, key, None, deadline)?)?;
        for row in page.data {
            let id = row.id.trim();
            if id.is_empty() {
                continue;
            }
            let name = if config.kind == Kind::Anthropic {
                row.display_name
            } else {
                row.name
            };
            let name = name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            if config.kind == Kind::Anthropic {
                anthropic_models.insert(id.to_owned(), name.to_owned());
            } else {
                models.push((id.into(), name.into()));
            }
        }
        if config.kind != Kind::Anthropic
            || !page.has_more
            || page.last_id.as_deref().is_none_or(str::is_empty)
            || page.last_id == after
        {
            break;
        }
        after = page.last_id;
    }
    models.extend(anthropic_models);
    let collator = icu_collator::Collator::try_new(Default::default(), Default::default())
        .map_err(|_| "Cannot sort models")?;
    models.sort_by(|a, b| collator.compare(&a.0, &b.0));
    if input.test {
        if !authorized() {
            return Err("Access denied".into());
        }
        let model = input
            .model
            .as_deref()
            .or_else(|| {
                models
                    .iter()
                    .find(|(id, _)| {
                        ["haiku", "mini", "flash", "nano"]
                            .iter()
                            .any(|x| id.to_ascii_lowercase().contains(x))
                    })
                    .or(models.first())
                    .map(|m| m.0.as_str())
            })
            .ok_or("No models to test")?;
        let anthropic = config.kind == Kind::Anthropic;
        let url = model_url(
            &config.base_url,
            if anthropic {
                "/messages"
            } else {
                "/chat/completions"
            },
        )?;
        let mut request =
            json!({"model":model,"messages":[{"role":"user","content":"Reply with OK."}]});
        if anthropic {
            request["max_tokens"] = 8192.into();
        }
        let reply = send(
            &agent,
            &url,
            config.kind,
            key,
            Some(request),
            std::time::Instant::now() + Duration::from_secs(120),
        )?;
        let valid = if anthropic {
            reply["stop_reason"] != "max_tokens"
                && reply["content"].as_array().is_some_and(|v| {
                    v.iter().any(|item| {
                        item["type"] == "text"
                            && item["text"].as_str().is_some_and(|s| !s.trim().is_empty())
                    })
                })
        } else {
            let choice = &reply["choices"][0];
            choice["finish_reason"] != "length"
                && choice["message"]["content"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty())
        };
        if !valid {
            return Err("Model returned no complete text".into());
        }
    }
    Ok(
        json!({"models":models.into_iter().map(|(id,name)|json!({"id":id,"name":name})).collect::<Vec<_>>() }),
    )
}
