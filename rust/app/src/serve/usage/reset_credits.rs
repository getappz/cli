use super::{Path, Value, fs, iso, json, timestamp};
use regex::Regex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::Read,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1";
const REQUEST_FAILED: &str = "Claude could not redeem the reset.";
pub(super) const SIGNED_OUT: &str = "Sign in to Claude again to redeem resets.";
static COMPLETE_TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?(?:Z|[+-][0-9]{2}:[0-9]{2})$").unwrap()
});

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Credentials {
    claude_ai_oauth: Option<OAuth>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OAuth {
    access_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    oauth_account: Option<Account>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    organization_uuid: Option<String>,
}

#[derive(Deserialize)]
struct Program {
    eligible: bool,
    #[serde(default)]
    grants: Vec<Value>,
    next_grant_id: Option<String>,
}

#[derive(Deserialize)]
struct Grant {
    id: String,
    resets_left: u64,
    ends_at: Option<String>,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    usable_now: bool,
    #[serde(default)]
    clears: Vec<Value>,
    #[serde(default, rename = "type")]
    kind: Value,
    #[serde(default)]
    gives_back_weekly: bool,
}

fn grant_id(id: &str) -> bool {
    (1..=40).contains(&id.len())
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

pub(super) fn claude_credits(block: &Value, now: i64) -> Option<Value> {
    let program = serde_json::from_value::<Program>(block.clone()).ok()?;
    if !program.eligible {
        return None;
    }
    let live: Vec<_> = program
        .grants
        .into_iter()
        .filter_map(|raw| serde_json::from_value::<Grant>(raw).ok())
        .filter(|grant| {
            grant_id(&grant.id)
                && !grant.paused
                && grant.usable_now
                && grant.ends_at.as_ref().is_none_or(|value| {
                    COMPLETE_TIMESTAMP.is_match(value)
                        && timestamp(&json!(value)).is_some_and(|end| end > now)
                })
        })
        .collect();
    let Some(next) = live
        .iter()
        .find(|grant| Some(&grant.id) == program.next_grant_id.as_ref())
    else {
        return Some(json!({"availableCount":0}));
    };
    let kinds = [
        ("5-hour reset", "Refills your 5-hour limit."),
        ("Weekly reset", "Refills your weekly limit."),
        (
            "Fable reset",
            "Refills your Fable allowance and gives back what Fable used on your weekly limit. It doesn't reset your whole week.",
        ),
        ("Full reset", "Refills your 5-hour and weekly limits."),
    ];
    let mut options = [None, None, None, None];
    let mut available = 0u64;
    let expiry = |grant: &Grant| timestamp(&json!(grant.ends_at)).and_then(iso);
    for grant in &live {
        available = available.saturating_add(grant.resets_left);
        if grant.resets_left == 0 {
            continue;
        }
        let kind = if grant.gives_back_weekly {
            2
        } else {
            match grant.kind.as_str() {
                Some("session") => 0,
                Some("weekly") => 1,
                Some("full") => 3,
                _ => {
                    let session = grant.clears.iter().any(|limit| limit == "five_hour");
                    let other = grant.clears.iter().any(|limit| limit != "five_hour");
                    match (session, other) {
                        (true, false) => 0,
                        (false, true) => 1,
                        _ => 3,
                    }
                }
            }
        };
        let (option, count) = options[kind].get_or_insert_with(|| {
            let (label, description) = kinds[kind];
            let mut option = json!({"creditId":grant.id,"label":label,"description":description});
            if let Some(expires) = expiry(grant) {
                option["expiresAt"] = expires.into();
            }
            (option, 0u64)
        });
        *count = count.saturating_add(grant.resets_left);
        option["availableCount"] = (*count).into();
    }
    let options: Vec<_> = options
        .into_iter()
        .flatten()
        .map(|(option, _)| option)
        .collect();
    let mut credits = json!({"availableCount":available,"nextCreditId":next.id,"options":options});
    if let Some(expires) = expiry(next) {
        credits["nextExpiresAt"] = expires.into();
    }
    Some(credits)
}

pub(super) fn codex_credits(summary: &Value) -> Option<Value> {
    let mut credits = json!({"availableCount":summary["availableCount"].as_i64()?.max(0)});
    let expiry = summary["credits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|credit| credit["status"] == "available")
        .filter_map(|credit| credit["expiresAt"].as_i64().filter(|seconds| *seconds > 0))
        .min()
        .and_then(|seconds| seconds.checked_mul(1000))
        .and_then(iso);
    if let Some(expires) = expiry {
        credits["nextExpiresAt"] = expires.into();
    }
    Some(credits)
}

fn file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, ()> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|_| ()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

pub(super) fn token(home: &Path) -> Result<Option<String>, &'static str> {
    if cfg!(target_os = "macos") {
        return Ok(None);
    }
    Ok(file::<Credentials>(&home.join(".credentials.json"))
        .map_err(|_| "Claude could not read its login.")?
        .and_then(|credentials| credentials.claude_ai_oauth?.access_token)
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic())))
}

pub(super) fn organization(account_path: &Path) -> Result<Option<String>, &'static str> {
    Ok(file::<Config>(account_path)
        .map_err(|_| "Claude could not read its account.")?
        .and_then(|config| config.oauth_account?.organization_uuid)
        .map(|org| org.trim().to_owned())
        .filter(|org| !org.is_empty()))
}

pub(super) fn claude_identity(token: &str, organization: Option<&str>) -> String {
    let mut digest = Sha256::new();
    digest.update(token);
    digest.update([0]);
    digest.update(organization.unwrap_or_default());
    format!("{:x}", digest.finalize())
}

fn request(method: &str, url: &str, token: &str, version: &str, timeout: u64) -> ureq::Request {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(timeout))
        .build()
        .request(method, url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("anthropic-beta", "oauth-2025-04-20")
        .set(
            "User-Agent",
            &format!("claude-cli/{version} (external, cli)"),
        )
}

fn body(response: ureq::Response) -> Option<Value> {
    const MAX_BODY: u64 = 1024 * 1024;
    if !(200..300).contains(&response.status()) {
        return None;
    }
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_BODY + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_BODY {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

pub(super) fn read_claude(token: &str, version: &str) -> Option<Value> {
    let response = request("GET", USAGE_URL, token, version, 10).call().ok()?;
    claude_credits(&body(response)?["cedar_ember"], super::now())
}

fn claim_url(organization: &str) -> Option<url::Url> {
    if organization == "." || organization == ".." || organization.is_empty() {
        return None;
    }
    let mut url = url::Url::parse("https://api.anthropic.com/api/organizations").ok()?;
    url.path_segments_mut()
        .ok()?
        .extend([organization, "reset_rate_limits"]);
    Some(url)
}

pub(super) type Claim = Result<&'static str, (&'static str, bool)>;

fn claim_response(status: u16, result: Option<&str>) -> Claim {
    match (status, result) {
        (401 | 403, _) => Err((SIGNED_OUT, true)),
        (429, _) => Err(("Claude is rate limiting resets. Try again soon.", true)),
        (200..=299, Some("reset")) => Ok("reset"),
        (200..=299, Some("not_limited")) => Ok("nothingToReset"),
        (200..=299, Some("already_used")) => Ok("alreadyRedeemed"),
        (200..=299, Some("ineligible")) => Ok("noCredit"),
        (200..=299, Some("cooldown")) => {
            Err(("Claude resets are cooling down. Try again later.", true))
        }
        (200..=299, Some("unavailable")) => Err((
            "Claude could not confirm the reset. If you are still limited in a moment, try again.",
            false,
        )),
        _ => Err((REQUEST_FAILED, false)),
    }
}

pub(super) fn claim_claude(
    token: &str,
    organization: &str,
    version: &str,
    grant: &str,
    key: &str,
) -> Claim {
    let url = claim_url(organization).ok_or((SIGNED_OUT, true))?;
    if !grant_id(grant) {
        return Err(("Claude returned a malformed reset credit.", true));
    }
    let data = json!({"program":"cedar_ember","grant_id":grant,"request_id":key});
    let response = request("POST", url.as_str(), token, version, 25)
        .set("Content-Type", "application/json")
        .send_string(&data.to_string());
    match response {
        Ok(response) => {
            let status = response.status();
            claim_response(
                status,
                body(response)
                    .as_ref()
                    .and_then(|data| data["result"].as_str()),
            )
        }
        Err(ureq::Error::Status(status, _)) => claim_response(status, None),
        Err(_) => Err((REQUEST_FAILED, false)),
    }
}

type Accounts = BTreeMap<(String, PathBuf), Arc<Mutex<Pending>>>;
static CLAIMS: LazyLock<Mutex<Accounts>> = LazyLock::new(Mutex::default);

#[derive(Default)]
pub(super) struct Pending {
    accounts: BTreeMap<String, (String, String)>,
}

pub(super) fn account(provider: &str, home: &Path) -> Arc<Mutex<Pending>> {
    CLAIMS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry((
            provider.to_owned(),
            fs::canonicalize(home).unwrap_or_else(|_| home.to_owned()),
        ))
        .or_default()
        .clone()
}

impl Pending {
    pub(super) fn redeem(
        &mut self,
        account: &str,
        grant: &str,
        claim: impl FnOnce(&str) -> Claim,
    ) -> Result<&'static str, &'static str> {
        let (pending_grant, key) = self
            .accounts
            .entry(account.to_owned())
            .or_insert_with(|| (grant.to_owned(), uuid::Uuid::new_v4().to_string()));
        if pending_grant != grant {
            return Err("A reset is awaiting confirmation. Retry that reset first.");
        }
        let result = claim(key);
        if !matches!(result, Err((_, false))) {
            self.accounts.remove(account);
        }
        result.map_err(|(message, _)| message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_groups_eligible_grants_and_rejects_invalid_dates() {
        let mut fixture = json!({"eligible":true,"next_grant_id":"session","grants":[
            {"id":"session","resets_left":2,"usable_now":true,"clears":["five_hour"],"ends_at":"2030-01-01T01:00:00+01:00"},
            {"id":"another","resets_left":1,"usable_now":true,"type":"session"},
            {"id":"fable","resets_left":1,"usable_now":true,"gives_back_weekly":true,"type":"full"},
            {"id":"paused","resets_left":1,"usable_now":true,"paused":true},
            {"id":"broken_date","resets_left":1,"usable_now":true,"ends_at":"2030-02-30T00:00:00Z"},
            {"id":"INVALID","resets_left":1,"usable_now":true}
        ]});
        let credits = claude_credits(&fixture, 0).unwrap();
        assert_eq!(credits["availableCount"], 4);
        assert_eq!(credits["nextExpiresAt"], "2030-01-01T00:00:00.000Z");
        assert_eq!(credits["options"][0]["availableCount"], 3);
        assert_eq!(credits["options"][1]["label"], "Fable reset");
        fixture["next_grant_id"] = json!("paused");
        assert_eq!(
            claude_credits(&fixture, 0),
            Some(json!({"availableCount":0}))
        );
    }

    #[test]
    fn organization_cannot_change_the_credential_destination() {
        let url = claim_url("//elsewhere.test/a?b#c").unwrap();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("api.anthropic.com"));
        assert_eq!(
            url.path(),
            "/api/organizations/%2F%2Felsewhere.test%2Fa%3Fb%23c/reset_rate_limits"
        );
        assert!(claim_url("..").is_none());
    }

    #[test]
    fn claude_reads_only_saved_oauth_fields() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".credentials.json");
        fs::write(&path, r#"{"accessToken":"ignored"}"#).unwrap();
        assert_eq!(token(home.path()), Ok(None));
        fs::write(
            &path,
            r#"{"claudeAiOauth":{"accessToken":" fixture-token "}}"#,
        )
        .unwrap();
        let expected = (!cfg!(target_os = "macos")).then(|| "fixture-token".to_owned());
        assert_eq!(token(home.path()), Ok(expected));
        let config = home.path().join(".claude.json");
        fs::write(
            &config,
            r#"{"oauthAccount":{"organizationUuid":" fixture-org "}}"#,
        )
        .unwrap();
        assert_eq!(organization(&config), Ok(Some("fixture-org".to_owned())));
    }

    #[test]
    fn ambiguous_claims_keep_the_same_key_until_settled() {
        let mut state = Pending::default();
        let mut key = String::new();
        let first = state.redeem("org", "grant", |id| {
            key = id.to_owned();
            claim_response(200, Some("unavailable"))
        });
        assert!(first.is_err());
        assert_eq!(
            state.redeem("another-org", "grant", |id| {
                assert_ne!(id, key);
                Ok("reset")
            }),
            Ok("reset")
        );
        assert!(
            state
                .redeem("org", "different", |_| unreachable!())
                .is_err()
        );
        assert!(
            state
                .redeem("org", "grant", |id| {
                    assert_eq!(id, key);
                    claim_response(429, None)
                })
                .is_err()
        );
        assert_eq!(
            state.redeem("org", "grant", |id| {
                assert_ne!(id, key);
                claim_response(200, Some("already_used"))
            }),
            Ok("alreadyRedeemed")
        );
    }

    #[test]
    fn codex_uses_the_earliest_available_expiry() {
        assert_eq!(
            codex_credits(&json!({"availableCount":2,"credits":[
                {"status":"redeemed","expiresAt":1},{"status":"available","expiresAt":3},
                {"status":"available","expiresAt":2}
            ]})),
            Some(json!({"availableCount":2,"nextExpiresAt":"1970-01-01T00:00:02.000Z"}))
        );
    }
}
