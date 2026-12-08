use super::{Url, Value, agent, json, nonempty, read_json, rpc_config};
use sha1::{Digest, Sha1};
use std::collections::BTreeSet;

fn redeem_id(account: &str, credit: &str) -> uuid::Uuid {
    const NAMESPACE: [u8; 16] = [
        0x6f, 0x1c, 0x2a, 0x9e, 0x2d, 0x4b, 0x4c, 0x1e, 0x9a, 0x7f, 0x3b, 0x8d, 0x5e, 0x0c, 0x1a,
        0x42,
    ];
    let mut sha1 = Sha1::new();
    sha1.update(NAMESPACE);
    sha1.update(format!("{account}:{credit}"));
    let mut bytes: [u8; 16] = sha1.finalize()[..16].try_into().unwrap();
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes)
}

pub(super) fn consume(
    url: Url,
    key: &str,
    account_id: &str,
    credit_id: &str,
    active: impl Fn() -> bool,
) -> Result<Value, String> {
    let hub = Hub { url, key };
    let account = hub
        .files()?
        .into_iter()
        .find(|account| account["id"] == account_id)
        .filter(|account| account["disabled"] != true && account["provider"] == "codex")
        .ok_or("The Codex hub account is missing or disabled.")?;
    if !active() {
        return Err("The request is no longer authorized.".into());
    }
    let account_key = account["id_token"]["chatgpt_account_id"]
        .as_str()
        .unwrap_or(account_id);
    let body = json!({"redeem_request_id":redeem_id(account_key, credit_id).to_string(),"credit_id":credit_id});
    let result = hub.provider_call(
        &account,
        &format!("{CODEX_CREDITS}/consume"),
        Some(body),
        15,
    )?;
    let outcome = match result["code"].as_str() {
        Some("reset") => "reset",
        Some("already_redeemed") => "alreadyRedeemed",
        Some("nothing_to_reset") => "nothingToReset",
        Some("no_credit") => "noCredit",
        _ => return Err("The hub returned an unexpected reset-credit response.".into()),
    };
    let mut reply = json!({"outcome":outcome});
    if matches!(outcome, "reset" | "alreadyRedeemed")
        && hub
            .management(
                "reset-quota",
                None,
                Some(&json!({"auth_index":account["auth_index"]})),
                15,
            )
            .is_err()
    {
        reply["warning"] = "Credit redeemed, but the hub cooldown could not be cleared. Routing may resume after its cooldown expires.".into();
    }
    Ok(reply)
}

const CODEX_USAGE: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_CREDITS: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
const CLAUDE_USAGE: &str = "https://api.anthropic.com/api/oauth/usage";
const GROK_USAGE: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
const INVALID_USAGE: &str = "The hub could not read this account's usage.";

fn optional(value: &Value, key: &str, valid: impl FnOnce(&Value) -> bool) -> bool {
    value.get(key).is_none_or(valid)
}

fn nullable(value: &Value, valid: impl FnOnce(&Value) -> bool) -> bool {
    value.is_null() || valid(value)
}

fn valid_codex_usage(usage: &Value) -> bool {
    let window = |value: &Value| {
        nullable(value, |value| {
            value["used_percent"].is_number()
                && optional(value, "reset_at", |value| nullable(value, Value::is_number))
                && optional(value, "limit_window_seconds", Value::is_number)
        })
    };
    optional(usage, "plan_type", Value::is_string)
        && usage.get("rate_limit").is_some_and(|rate_limit| {
            nullable(rate_limit, |rate_limit| {
                rate_limit.is_object()
                    && optional(rate_limit, "primary_window", window)
                    && optional(rate_limit, "secondary_window", window)
            })
        })
}

fn valid_claude_usage(usage: &Value) -> bool {
    let window = |value: &Value| {
        nullable(value, |value| {
            value
                .get("utilization")
                .is_some_and(|value| nullable(value, Value::is_number))
                && value
                    .get("resets_at")
                    .is_some_and(|value| nullable(value, Value::is_string))
        })
    };
    usage.is_object()
        && optional(usage, "five_hour", window)
        && optional(usage, "seven_day", window)
        && optional(usage, "extra_usage", |value| {
            nullable(value, |extra| {
                extra["is_enabled"].is_boolean()
                    && ["monthly_limit", "used_credits", "utilization"]
                        .into_iter()
                        .all(|field| {
                            extra
                                .get(field)
                                .is_some_and(|value| nullable(value, Value::is_number))
                        })
            })
        })
        && optional(usage, "limits", |value| {
            value.as_array().is_some_and(|limits| {
                limits.iter().all(|limit| {
                    limit["kind"].is_string()
                        && optional(limit, "percent", |value| nullable(value, Value::is_number))
                        && optional(limit, "resets_at", |value| {
                            nullable(value, Value::is_string)
                        })
                        && optional(limit, "scope", |value| {
                            nullable(value, |scope| {
                                scope.is_object()
                                    && optional(scope, "model", |value| {
                                        nullable(value, |model| model["display_name"].is_string())
                                    })
                            })
                        })
                })
            })
        })
}

fn valid_grok_usage(usage: &Value) -> bool {
    usage.is_object()
        && optional(usage, "config", |config| {
            config.is_object()
                && optional(config, "creditUsagePercent", Value::is_number)
                && optional(config, "currentPeriod", |period| {
                    period.is_object()
                        && optional(period, "type", Value::is_string)
                        && optional(period, "end", Value::is_string)
                })
        })
}

pub(super) fn base_path(url: &Url) -> &str {
    let path = url.path().trim_end_matches('/');
    let segment = "/management.html";
    if path.len() >= segment.len() {
        let split = path.len() - segment.len();
        if path
            .get(split..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(segment))
        {
            return &path[..split];
        }
    }
    path
}

struct Hub<'a> {
    url: Url,
    key: &'a str,
}

impl Hub<'_> {
    fn management(
        &self,
        path: &str,
        name: Option<&str>,
        body: Option<&Value>,
        timeout: u64,
    ) -> Result<Value, String> {
        let mut url = self.url.clone();
        url.set_path(&format!("{}/v0/management/{path}", base_path(&self.url)));
        url.set_query(None);
        url.set_fragment(None);
        if let Some(name) = name {
            url.query_pairs_mut().append_pair("name", name);
        }
        let agent = agent(timeout);
        let request = agent
            .request(if body.is_some() { "POST" } else { "GET" }, url.as_str())
            .set("Authorization", &format!("Bearer {}", self.key));
        let result = match body {
            Some(body) => request
                .set("Content-Type", "application/json")
                .send_string(&body.to_string()),
            None => request.call(),
        };
        match result {
            Ok(response) => {
                read_json(response).ok_or_else(|| "The hub management request failed.".into())
            }
            Err(ureq::Error::Status(status, _)) => {
                Err(format!("The hub answered with HTTP {status}."))
            }
            Err(_) => Err("The hub management request failed.".into()),
        }
    }

    fn files(&self) -> Result<Vec<Value>, String> {
        let mut response = self.management("auth-files", None, None, 15)?;
        let files = response["files"].take();
        let valid = |file: &Value| {
            file["id"].is_string()
                && file["auth_index"].is_string()
                && file["provider"].is_string()
                && file.get("email").is_none_or(Value::is_string)
                && file.get("disabled").is_none_or(Value::is_boolean)
                && optional(file, "id_token", |token| {
                    token.is_object()
                        && ["chatgpt_account_id", "chatgpt_plan_type", "plan_type"]
                            .into_iter()
                            .all(|field| optional(token, field, Value::is_string))
                })
        };
        files
            .as_array()
            .filter(|items| items.iter().all(valid))
            .cloned()
            .ok_or_else(|| "The hub could not list accounts.".into())
    }

    fn provider_call(
        &self,
        account: &Value,
        url: &str,
        body: Option<Value>,
        timeout: u64,
    ) -> Result<Value, String> {
        let mut header = match account["provider"].as_str() {
            Some("codex") => {
                json!({"Content-Type":"application/json","OpenAI-Beta":"codex-1","Originator":"Codex Desktop"})
            }
            Some("claude") => {
                json!({"anthropic-beta":"oauth-2025-04-20","User-Agent":"claude-code/2.1.273"})
            }
            _ => {
                json!({"x-xai-token-auth":"xai-grok-cli","x-grok-client-version":"1.0.77","User-Agent":"grok-cli/1.0.77"})
            }
        };
        header["Authorization"] = "Bearer $TOKEN$".into();
        if account["provider"] == "codex"
            && let Some(workspace) = account["id_token"]["chatgpt_account_id"]
                .as_str()
                .filter(|workspace| !workspace.is_empty())
        {
            header["Chatgpt-Account-Id"] = workspace.into();
        }
        let mut request = json!({"auth_index":account["auth_index"],"method":if body.is_some() { "POST" } else { "GET" },
            "url":url,"header":header});
        if let Some(body) = body {
            request["data"] = body.to_string().into();
        }
        let response = self.management("api-call", None, Some(&request), timeout)?;
        let invalid = || "The hub could not read this account's usage.".to_owned();
        let status = response["status_code"].as_u64().ok_or_else(invalid)?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "The provider refused the hub request (HTTP {status})."
            ));
        }
        serde_json::from_str(response["body"].as_str().ok_or_else(invalid)?).map_err(|_| invalid())
    }

    fn account(&self, account: &Value, driver: &str) -> Value {
        let checked = rpc_config::server_time();
        let mut reading = json!({"id":account["id"],"driver":driver});
        if let Some(email) = nonempty(&account["email"]) {
            reading["email"] = email.into();
        }
        if let Some(workspace) = nonempty(&account["id_token"]["chatgpt_account_id"]) {
            reading["workspaceId"] = workspace.into();
        }
        let result = (|| {
            let limits = match driver {
                "codex" => {
                    let usage = self.provider_call(account, CODEX_USAGE, None, 15)?;
                    if !valid_codex_usage(&usage) {
                        return Err(INVALID_USAGE.into());
                    }
                    codex_limits(self, account, &usage, &mut reading, &checked)
                }
                "claudeAgent" => {
                    let usage = self.provider_call(account, CLAUDE_USAGE, None, 15)?;
                    if !valid_claude_usage(&usage) {
                        return Err(INVALID_USAGE.into());
                    }
                    reading["plan"] = "Claude Subscription".into();
                    claude_limits(usage, &checked)
                }
                _ => {
                    let usage = self.provider_call(account, GROK_USAGE, None, 15)?;
                    if !valid_grok_usage(&usage) {
                        return Err(INVALID_USAGE.into());
                    }
                    grok_limits(&usage, &checked)
                }
            };
            Ok::<_, String>(limits)
        })();
        reading["usageLimits"] = match result {
            Ok(limits) => limits,
            Err(message) => {
                json!({"checkedAt":checked,"windows":[],"unavailable":{"reason":"probeFailed","message":message}})
            }
        };
        let models = self
            .management("auth-files/models", account["id"].as_str(), None, 2)
            .ok()
            .and_then(|response| {
                response["models"]
                    .as_array()?
                    .iter()
                    .map(|model| model["id"].as_str())
                    .collect::<Option<Vec<_>>>()
                    .map(|models| {
                        json!(
                            models
                                .into_iter()
                                .map(str::trim)
                                .filter(|name| !name.is_empty())
                                .collect::<Vec<_>>()
                        )
                    })
            });
        if let Some(models) = models {
            reading["models"] = models;
        }
        reading
    }
}

fn codex_limits(
    hub: &Hub<'_>,
    account: &Value,
    usage: &Value,
    reading: &mut Value,
    checked: &str,
) -> Value {
    let plan = [
        &usage["plan_type"],
        &account["id_token"]["plan_type"],
        &account["id_token"]["chatgpt_plan_type"],
    ]
    .into_iter()
    .find_map(Value::as_str);
    let label = match plan {
        Some("free") => Some("ChatGPT Free Subscription"),
        Some("go") => Some("ChatGPT Go Subscription"),
        Some("plus") => Some("ChatGPT Plus Subscription"),
        Some("pro") => Some("ChatGPT Pro 200 Subscription"),
        Some("prolite") => Some("ChatGPT Pro 100 Subscription"),
        Some("promax") => Some("ChatGPT Pro 500 Subscription"),
        Some("self_serve_business_prolite") => Some("ChatGPT Business Premium Subscription"),
        Some("team" | "business" | "self_serve_business_usage_based") => {
            Some("ChatGPT Business Subscription")
        }
        Some("edu" | "edu_plus" | "edu_pro") => Some("ChatGPT Edu Subscription"),
        Some(
            "enterprise" | "ent26" | "enterprise_cbp_automation" | "enterprise_cbp_usage_based",
        ) => Some("ChatGPT Enterprise Subscription"),
        Some("unknown") => Some("ChatGPT Subscription"),
        _ => None,
    };
    if let Some(label) = label {
        reading["plan"] = label.into();
    }
    let window = |source: &Value| {
        let mut output =
            json!({"usedPercent":source["used_percent"],"resetsAt":source["reset_at"]});
        if let Some(seconds) = source["limit_window_seconds"]
            .as_f64()
            .filter(|seconds| *seconds >= 0.0)
        {
            output["windowDurationMins"] = ((seconds / 60.0).round() as u64).into();
        }
        output
    };
    let response = json!({"rateLimits":{"planType":plan,"primary":window(&usage["rate_limit"]["primary_window"]),
        "secondary":window(&usage["rate_limit"]["secondary_window"])}});
    let mut limits =
        json!({"checkedAt":checked,"windows":crate::serve::usage::codex_windows(&response)});
    if let Ok(credits) = hub.provider_call(account, CODEX_CREDITS, None, 2)
        && let Some(credits) = credits["credits"].as_array().filter(|credits| {
            credits.iter().all(|credit| {
                ["id", "status", "reset_type", "expires_at"]
                    .into_iter()
                    .all(|field| credit[field].is_string())
            })
        })
    {
        let now = chrono::DateTime::parse_from_rfc3339(checked).ok();
        let mut available = credits
            .iter()
            .filter_map(|credit| {
                let expires =
                    chrono::DateTime::parse_from_rfc3339(credit["expires_at"].as_str()?).ok()?;
                (credit["reset_type"] == "codex_rate_limits"
                    && credit["status"] == "available"
                    && now.is_some_and(|now| expires > now))
                .then_some((expires, nonempty(&credit["id"])?))
            })
            .collect::<Vec<_>>();
        available.sort_by_key(|credit| credit.0);
        let mut reset = json!({"availableCount":available.len()});
        if let Some((expires, id)) = available.first() {
            reset["nextCreditId"] = (*id).into();
            reset["nextExpiresAt"] = iso(*expires).into();
        }
        limits["resetCredits"] = reset;
    }
    limits
}

fn claude_limits(mut usage: Value, checked: &str) -> Value {
    usage["model_scoped"] = json!(
        usage["limits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|limit| {
                (limit["kind"] == "weekly_scoped" && limit["percent"].is_number()).then(|| {
            Some(json!({"display_name":nonempty(&limit["scope"]["model"]["display_name"])?,
                "utilization":limit["percent"],"resets_at":limit["resets_at"]}))
        }).flatten()
            })
            .collect::<Vec<_>>()
    );
    let mut limits = crate::serve::usage::claude_usage(
        &json!({"rate_limits_available":true,"rate_limits":usage}),
    );
    limits["checkedAt"] = checked.into();
    limits
}

fn iso(time: chrono::DateTime<chrono::FixedOffset>) -> String {
    time.with_timezone(&chrono::Utc)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn grok_limits(usage: &Value, checked: &str) -> Value {
    let parse = |value: &Value| chrono::DateTime::parse_from_rfc3339(value.as_str()?).ok();
    let config = &usage["config"];
    let period = &config["currentPeriod"];
    let (kind, label) = match period["type"]
        .as_str()
        .map(|value| value.trim_start_matches("USAGE_PERIOD_TYPE_"))
    {
        Some("WEEKLY") => ("weekly", "Weekly"),
        Some("MONTHLY") => ("monthly", "Monthly"),
        _ => ("other", "Subscription"),
    };
    let end = parse(&period["end"]);
    let duration = end
        .zip(parse(&period["start"]))
        .map(|(end, start)| ((end - start).num_seconds() as f64 / 60.0).round() as i64);
    let used = config["creditUsagePercent"].as_f64().or_else(|| {
        (kind != "other" && duration.is_some_and(|duration| duration > 0)).then_some(0.0)
    });
    let mut limits = json!({"checkedAt":checked,"windows":[]});
    if let Some(used) = used {
        let mut window = json!({"id":"subscription","kind":kind,"label":label,"usedPercent":used.clamp(0.0,100.0)});
        if let Some(end) = end {
            window["resetsAt"] = iso(end).into();
        }
        if let Some(duration) = duration.filter(|duration| *duration > 0) {
            window["windowDurationMins"] = duration.into();
        }
        limits["windows"] = json!([window]);
    }
    limits
}

pub(super) fn read(snapshot: &mut Value, url: Url, key: &str) -> Result<(), String> {
    let hub = Hub { url, key };
    let accounts = hub.files()?;
    let mut unread = BTreeSet::new();
    let mut readings = Vec::new();
    for account in accounts
        .iter()
        .filter(|account| account["disabled"] != true)
    {
        match account["provider"].as_str() {
            Some("codex") => readings.push(hub.account(account, "codex")),
            Some("claude") => readings.push(hub.account(account, "claudeAgent")),
            Some("xai") => readings.push(hub.account(account, "grok")),
            Some(name) if !name.trim().is_empty() => {
                unread.insert(name.trim());
            }
            _ => (),
        }
    }
    snapshot["accounts"] = readings.into();
    if !unread.is_empty() {
        snapshot["unreadProviders"] = json!(unread);
    }
    Ok(())
}
