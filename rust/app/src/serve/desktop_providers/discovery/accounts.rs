use super::{Output, Probe, auth, first, run};
use base64::{Engine, engine::general_purpose::STANDARD};
use regex::Regex;
use serde_json::{Value, json};
use std::{env, io::Read, sync::LazyLock, time::Duration};

fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn gh_accounts(data: &Value, settings: &Value) -> Option<Value> {
    let mut accounts = Vec::new();
    for entries in data["hosts"].as_object()?.values() {
        for entry in entries.as_array()? {
            let host = nonempty(&entry["host"])?;
            let login = nonempty(&entry["login"])?;
            let mut account = json!({"host":host.to_lowercase(),"account":login,"active":entry["active"].as_bool()?,"authenticated":entry["state"]=="success"});
            if let Some(s) = nonempty(&entry["error"]) {
                account["error"] = s.into();
            }
            if let Some(
                s @ ("GH_TOKEN"
                | "GITHUB_TOKEN"
                | "GH_ENTERPRISE_TOKEN"
                | "GITHUB_ENTERPRISE_TOKEN"),
            ) = entry["tokenSource"].as_str()
            {
                account["environmentVariable"] = s.into();
            }
            accounts.push(account);
        }
    }
    let fallback = accounts
        .iter()
        .rev()
        .filter(|a| a["authenticated"] == true)
        .max_by_key(|a| a["active"] == true);
    let chosen = fallback.into_iter().chain(accounts.iter()).find_map(|row| {
        let host = row["host"].as_str()?;
        let setting = &settings["hosts"][host];
        if setting["enabled"] == false {
            return None;
        }
        accounts
            .iter()
            .rev()
            .filter(|a| a["host"] == host && a["authenticated"] == true)
            .max_by_key(|a| {
                (
                    a["environmentVariable"].is_string(),
                    setting["account"] == a["account"],
                    a["active"] == true,
                )
            })
    });
    let mut result = if let Some(a) = chosen {
        let detail = a["environmentVariable"]
            .as_str()
            .map(|s| format!("Using {s} from the server environment; it overrides the account chosen in Settings."));
        auth(
            "authenticated",
            a["account"].as_str(),
            a["host"].as_str(),
            detail.as_deref(),
        )
    } else if let Some(a) = fallback {
        auth(
            "unauthenticated",
            None,
            a["host"].as_str(),
            Some(
                "Every GitHub host gh is signed in to is turned off in Settings → Source control & issues.",
            ),
        )
    } else {
        let a = accounts
            .iter()
            .find(|a| a["active"] == true)
            .or(accounts.first());
        auth(
            "unauthenticated",
            None,
            a.and_then(|a| a["host"].as_str()),
            Some(a.and_then(|a| a["error"].as_str()).unwrap_or(
                "Run `gh auth login` to authenticate GitHub CLI with an active account.",
            )),
        )
    };
    result["accounts"] = accounts.into();
    Some(result)
}

static LOGIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)logged in to\s+(\S+)\s+(?:as|account)\s+([^\s(]+)").unwrap());
fn tanstack_accounts(output: &str, settings: &Value) -> Value {
    const HOST: &str = "source.tanstack.com";
    static ACCOUNT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*(?:✓|X)\s+(Logged in|Failed to log in) to (\S+) account (\S+)(?: \(([A-Z][A-Z0-9_]*)\))?").unwrap()
    });
    let mut accounts: Vec<Value> = Vec::new();
    for line in output.lines() {
        if let Some(captures) = ACCOUNT.captures(line) {
            let mut entry = json!({"host":captures[2].to_lowercase(),"account":&captures[3],
                "active":false,"authenticated":&captures[1]=="Logged in"});
            if let Some(variable) = captures.get(4) {
                entry["environmentVariable"] = variable.as_str().into();
            }
            accounts.push(entry);
        } else if let Some(detail) = line.trim().strip_prefix("- ")
            && let Some(entry) = accounts.last_mut()
        {
            if let Some(active) = detail.strip_prefix("Active account: ") {
                entry["active"] = (active == "true").into();
            } else if entry["authenticated"] == false
                && !detail.starts_with("Token:")
                && !detail.starts_with("Git operations protocol:")
            {
                entry["error"] = detail.into();
            }
        }
    }
    let choice = &settings["hosts"][HOST]["account"];
    let chosen = accounts
        .iter()
        .rev()
        .filter(|a| a["host"] == HOST && a["authenticated"] == true)
        .max_by_key(|a| {
            (
                a["environmentVariable"].is_string(),
                a["account"] == *choice,
                a["active"] == true,
            )
        });
    let mut answer = if let Some(entry) = chosen {
        auth("authenticated", entry["account"].as_str(), Some(HOST), None)
    } else {
        let detail = accounts
            .iter()
            .find(|a| a["host"] == HOST)
            .and_then(|a| nonempty(&a["error"]));
        auth(
            "unauthenticated",
            None,
            Some(HOST),
            Some(detail.unwrap_or(
                "Run `src auth login --web --hostname source.tanstack.com` to sign the src CLI in.",
            )),
        )
    };
    if !accounts.is_empty() {
        answer["accounts"] = accounts.into();
    }
    answer
}

pub(super) fn parse(spec: &Probe, o: &Output, settings: &Value) -> Value {
    let data: Value = serde_json::from_str(o.out.trim()).unwrap_or_default();
    let combined = format!("{}\n{}", o.out, o.err);
    match spec.exe {
        "gh" => gh_accounts(&data, settings).unwrap_or_else(|| {
            if combined.contains("unknown flag: --json") {
                auth(
                    "unknown",
                    None,
                    None,
                    Some("GitHub CLI is too old to report sign-in status. Update `gh` to 2.81.0 or newer (for example `brew upgrade gh`) and rescan."),
                )
            } else if !o.ok {
                auth("unauthenticated", None, None, Some("Run `gh auth login` to authenticate GitHub CLI."))
            } else {
                auth("unknown", None, None, Some("GitHub CLI auth status could not be parsed."))
            }
        }),
        "origin" => match data["authenticated"].as_bool() {
            Some(true) if data["tokenValid"] != false => {
                let namespaces = run(spec, &["auth", "token"], settings)
                    .ok()
                    .filter(|o| o.ok)
                    .and_then(|o| viewer("https://api.cursor.com/v1/origin/namespaces", &format!("Bearer {}", o.out.trim())).ok());
                let account = namespaces
                    .as_ref()
                    .and_then(|data| data["namespaces"].as_array())
                    .and_then(|items| items.iter().find(|v| v["namespace"]["type"] == "user"))
                    .and_then(|v| nonempty(&v["namespace"]["slug"]));
                auth("authenticated", account, Some("origin.cursor.com"), None)
            }
            Some(_) => auth("unauthenticated", None, None, Some("Run `origin auth login` to sign in to Cursor Origin.")),
            None => auth("unknown", None, None, None),
        },
        "az" if o.ok && first(&o.out).is_some() => auth("authenticated", first(&o.out), Some("dev.azure.com"), None),
        "az" if o.ok => auth("unknown", None, Some("dev.azure.com"), Some("Azure CLI account status could not be parsed.")),
        "az" => auth("unauthenticated", None, None, Some("Run `az login` to authenticate Azure CLI.")),
        "src" => tanstack_accounts(&combined, settings),
        "glab" => {
            if let Some(c) = LOGIN.captures(&combined) {
                auth("authenticated", c.get(2).map(|m| m.as_str()), c.get(1).map(|m| m.as_str()), None)
            } else {
                auth(if o.ok { "unknown" } else { "unauthenticated" }, None, None, Some("Run `glab auth login` to authenticate GitLab CLI."))
            }
        }
        "cafe" if o.ok && nonempty(&data["data"]["username"]).is_some() => auth("authenticated", nonempty(&data["data"]["username"]), Some("git.cafe"), None),
        "cafe" => {
            let err = serde_json::from_str::<Value>(o.err.trim()).unwrap_or(data);
            let err = &err["error"];
            auth(
                if err["code"] == "AUTHENTICATION_REQUIRED" || err["status"] == 401 {
                    "unauthenticated"
                } else {
                    "unknown"
                },
                None,
                Some("git.cafe"),
                Some(nonempty(&err["message"]).unwrap_or("GitCafe authentication status could not be read. Run `cafe auth login --host https://git.cafe/api`.")),
            )
        }
        "gt" => {
            let chosen = data.as_array().and_then(|a| a.iter().max_by_key(|e| (e["active"] == true, e["verified"] == true)));
            if let Some(a) = chosen {
                let url = a["host"].as_str().and_then(|s| url::Url::parse(s).ok());
                let error = nonempty(&a["error"]);
                auth(
                    if a["verified"] == true {
                        "authenticated"
                    } else if error.is_some_and(|s| s.starts_with("cannot reach")) {
                        "unknown"
                    } else {
                        "unauthenticated"
                    },
                    nonempty(&a["user"]),
                    url.as_ref().and_then(|u| u.host_str()),
                    error,
                )
            } else {
                auth("unauthenticated", None, None, Some("Run `gt auth login` to authenticate a Forgejo or Gitea server."))
            }
        }
        "fj" => {
            // fj lists URLs. Verify the selected server before reporting a working login.
            let host = combined
                .split_whitespace()
                .filter_map(|s| url::Url::parse(s.trim_matches(|c: char| c == ',' || c == '"')).ok())
                .find(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some());
            if let Some(url) = host {
                match run(spec, &["--host", url.as_str(), "whoami"], settings) {
                    Ok(result) if result.ok => auth("authenticated", first(&result.out), url.host_str(), None),
                    Ok(result) if result.err.contains("error sending request for url") => auth("unknown", None, url.host_str(), Some("Could not reach the server to verify the fj login.")),
                    _ => auth("unauthenticated", None, url.host_str(), None),
                }
            } else {
                auth(
                    "unauthenticated",
                    None,
                    None,
                    Some(
                        "Authenticate this server with `fj --host <server-url> auth add-token`. For a server under a URL subpath, such as `https://example.com/forgejo`, use `gt auth login` instead.",
                    ),
                )
            }
        }
        _ => unreachable!(),
    }
}

fn viewer(url: &str, authorization: &str) -> Result<Value, u16> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(3))
        .redirects(0)
        .build();
    let response = agent
        .get(url)
        .set("Authorization", authorization)
        .set("User-Agent", "t3-code")
        .set("Accept", "application/json")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(status, _) => status,
            _ => 0,
        })?;
    let mut text = String::new();
    response
        .into_reader()
        .take(65536)
        .read_to_string(&mut text)
        .map_err(|_| 0u16)?;
    serde_json::from_str(&text).map_err(|_| 0u16)
}

pub(super) fn api_account(spec: &Probe, settings: &Value, item: &mut Value) {
    let (host, url, field, vars) = if spec.exe == "gh" {
        (
            "github.com",
            "https://api.github.com/user",
            "login",
            &["GH_TOKEN", "GITHUB_TOKEN"][..],
        )
    } else {
        (
            "source.tanstack.com",
            "https://source.tanstack.com/api/v1/user",
            "username",
            &["SRC_TOKEN"][..],
        )
    };
    if settings["hosts"][host]["enabled"] == false {
        if spec.exe == "src" {
            item["auth"] = auth(
                "unauthenticated",
                None,
                Some(host),
                Some("source.tanstack.com is turned off in Settings → Source control & issues."),
            );
        }
        return;
    }
    let saved = &settings["tokens"][host];
    if let Some(provider) = saved["provider"].as_str() {
        item["status"] = "available".into();
        item["auth"] = auth(
            "unauthenticated",
            None,
            Some(host),
            Some(&format!(
                "Could not read the credential from the secret provider \"{provider}\". Unlock or fix it in Settings, then try again."
            )),
        );
        return;
    }
    let token = nonempty(saved)
        .map(|t| ("Settings", t.to_owned()))
        .or_else(|| {
            if spec.exe != "gh"
                || super::feature("github_app_client_id").is_none_or(|v| v.is_empty())
            {
                return None;
            }
            let session: Value = serde_json::from_str(settings["signIns"][host].as_str()?).ok()?;
            nonempty(&session["accessToken"]).map(|token| ("Appz Studio for GitHub", token.to_owned()))
        })
        .or_else(|| {
            vars.iter().find_map(|&v| {
                env::var(v)
                    .ok()
                    .filter(|t| !t.trim().is_empty())
                    .map(|t| (v, t))
            })
        });
    let Some((source, token)) = token else { return };
    item["status"] = "available".into();
    let mut answer = match viewer(url, &format!("Bearer {}", token.trim())) {
        Ok(user) if nonempty(&user[field]).is_some() => auth(
            "authenticated",
            nonempty(&user[field]),
            Some(host),
            Some(&if source == "Settings" {
                format!(
                    "Using the token saved in Settings; it overrides {} and the {} login.",
                    vars[0], spec.exe
                )
            } else if source == "Appz Studio for GitHub" {
                "Signed in with Appz Studio for GitHub.".into()
            } else {
                format!(
                    "Using {source} from the server environment; it overrides the account chosen in Settings."
                )
            }),
        ),
        Err(401) => auth(
            "unauthenticated",
            None,
            Some(host),
            Some(&format!("{} refused the token from {source}.", spec.label)),
        ),
        _ => auth(
            "unknown",
            None,
            Some(host),
            Some(&format!("Could not check the token from {source}.")),
        ),
    };
    if let Some(accounts) = item["auth"].get("accounts") {
        answer["accounts"] = accounts.clone();
    }
    item["auth"] = answer;
}

/// The `Authorization` header Bitbucket is called with, and the email when it is an API token:
/// saved settings first, else the environment.
pub(in crate::serve) fn bitbucket_credential(settings: &Value) -> Option<(String, Option<String>)> {
    let select = |access: Option<String>, email: Option<String>, api: Option<String>| {
        if let Some(t) = access.filter(|s| !s.trim().is_empty()) {
            Some((format!("Bearer {t}"), None))
        } else {
            let email = email.filter(|s| !s.trim().is_empty())?;
            let api = api.filter(|s| !s.trim().is_empty())?;
            Some((
                format!("Basic {}", STANDARD.encode(format!("{email}:{api}"))),
                Some(email),
            ))
        }
    };
    let saved = select(
        nonempty(&settings["accessToken"]).map(str::to_owned),
        nonempty(&settings["email"]).map(str::to_owned),
        nonempty(&settings["apiToken"]).map(str::to_owned),
    );
    saved.or_else(|| {
        select(
            env::var("T3CODE_BITBUCKET_ACCESS_TOKEN").ok(),
            env::var("T3CODE_BITBUCKET_EMAIL").ok(),
            env::var("T3CODE_BITBUCKET_API_TOKEN").ok(),
        )
    })
}

pub(super) fn bitbucket(settings: &Value) -> Value {
    let host = Some("bitbucket.org");
    let credential = bitbucket_credential(settings);
    let Some((token, email)) = credential else {
        return auth(
            "unauthenticated",
            None,
            host,
            Some(
                "Add a Bitbucket token in Settings → Source control & issues, or set the T3CODE_BITBUCKET_* environment variables on the server.",
            ),
        );
    };
    let base = env::var("T3CODE_BITBUCKET_API_BASE_URL")
        .unwrap_or_else(|_| "https://api.bitbucket.org/2.0".into());
    match viewer(&format!("{}/user", base.trim_end_matches('/')), &token) {
        Ok(data) => auth(
            "authenticated",
            ["username", "display_name", "account_id"]
                .iter()
                .find_map(|k| nonempty(&data[k])),
            host,
            None,
        ),
        Err(_) => auth(
            "unknown",
            email.as_deref(),
            host,
            Some(if email.is_some() {
                "An API token is configured."
            } else {
                "An access token is configured."
            }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tanstack_selects_configured_login_and_omits_tokens() {
        let output = "✓ Logged in to source.tanstack.com account active\n  - Active account: true\n✓ Logged in to source.tanstack.com account selected\n  - Token: private";
        let result = tanstack_accounts(
            output,
            &json!({"hosts":{"source.tanstack.com":{"account":"selected"}}}),
        );
        assert_eq!(result["account"]["value"], "selected");
        assert_eq!(result["accounts"].as_array().unwrap().len(), 2);
        assert!(!result.to_string().contains("private"));
    }

    #[test]
    fn github_selects_configured_account_and_hides_cli_tokens() {
        let entry = |name: &str, active: bool| json!({"login":name,"host":"example.com","active":active,"state":"success","token":"secret"});
        let data = json!({"hosts":{"example.com":[entry("old",true),entry("chosen",false)]}});
        let result = gh_accounts(
            &data,
            &json!({"hosts":{"example.com":{"account":"chosen"}}}),
        )
        .unwrap();
        assert_eq!(result["account"]["value"], "chosen");
        assert_eq!(result["accounts"].as_array().unwrap().len(), 2);
        assert!(!result.to_string().contains("secret"));
    }

    #[test]
    fn github_selects_host_before_applying_its_account_preferences() {
        let data = json!({"hosts":{
            "github.com":[{"host":"github.com","login":"primary","active":true,"state":"success"}],
            "git.example":[{"host":"git.example","login":"secondary","active":true,"state":"success","tokenSource":"GH_ENTERPRISE_TOKEN"}]
        }});
        assert_eq!(
            gh_accounts(&data, &Value::Null).unwrap()["account"]["value"],
            "primary"
        );
        let mut settings = json!({"hosts":{"github.com":{"enabled":false}}});
        assert_eq!(
            gh_accounts(&data, &settings).unwrap()["account"]["value"],
            "secondary"
        );
        settings["hosts"]["git.example"] = json!({"enabled":false});
        let auth = gh_accounts(&data, &settings).unwrap();
        assert_eq!(auth["status"], "unauthenticated");
        assert!(
            auth["detail"]["value"]
                .as_str()
                .unwrap()
                .contains("turned off")
        );
    }
}
