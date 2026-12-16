//! The tab registry behind the `preview.*` RPCs, as `apps/server/src/preview/Manager.ts`.
//! Tabs live for the process; `server_epoch` tells clients when their revisions reset.

use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use tokio::sync::mpsc;

mod profiles;

const MAX_URL_UNITS: usize = 2_048;
const MAX_TITLE_UNITS: usize = 512;
const MAX_TAB_ID_UNITS: usize = 128;
const MAX_VIEWPORT_AREA: u64 = 3840 * 2160;
const ZOOM_LEVELS: [f64; 17] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
];
const PRESETS: &[&str] = &[
    "iphone-se",
    "iphone-xr",
    "iphone-12-pro",
    "iphone-14-pro-max",
    "pixel-7",
    "samsung-galaxy-s8-plus",
    "samsung-galaxy-s20-ultra",
    "ipad-mini",
    "ipad-air",
    "ipad-pro",
    "surface-pro-7",
    "surface-duo",
    "galaxy-z-fold-5",
    "asus-zenbook-fold",
    "samsung-galaxy-a51-71",
    "nest-hub",
    "nest-hub-max",
    // Stored by older clients.
    "desktop-1920x1080",
    "desktop-1440x900",
    "laptop-1366x768",
    "laptop-1280x800",
    "ipad-pro-11",
    "iphone-15-pro",
    "pixel-8",
    "galaxy-s24",
];
const NON_WEB_SCHEMES: &[&str] = &[
    "about:",
    "blob:",
    "chrome:",
    "data:",
    "file:",
    "ftp:",
    "javascript:",
    "mailto:",
    "sms:",
    "ssh:",
    "tel:",
    "view-source:",
    "ws:",
    "wss:",
];

/// The scope each method needs, or `None` for a method this registry does not serve.
pub(super) fn scope(method: &str) -> Option<&'static str> {
    match method {
        "preview.list" => Some(super::READ_SCOPE),
        "preview.open"
        | "preview.resize"
        | "preview.adjust"
        | "preview.close"
        | "preview.clearProfile"
        | "preview.reportStatus" => Some("preview:operate"),
        "preview.reportProfiles" => Some("preview:operate"),
        "preview.stopLocalServer" if cfg!(windows) => Some("terminal:operate"),
        _ => None,
    }
}

/// `Err(Value::Null)` is a payload the contract does not decode.
pub(super) type Reply = Result<Value, Value>;

impl Sessions {
    pub(super) fn clear_profile(&self, dir: &std::path::Path, payload: &Value) -> Reply {
        let profile = trimmed(&payload["profileId"], 64)
            .filter(|id| !id.chars().any(char::is_control))
            .ok_or(Value::Null)?;
        if profile == "incognito" {
            return Ok(Value::Null);
        }
        self.clear_profile_storage(profile, || remove_profile_storage(dir, profile))
    }

    fn clear_profile_storage(&self, profile: &str, operation: impl FnOnce() -> Reply) -> Reply {
        let owner = self.profile_storage_owner(profile);
        owner.clear(operation)
    }

    fn profile_storage_owner(&self, profile: &str) -> Arc<ProfileStorage> {
        let mut owners = self.storage_owners.lock().unwrap();
        owners.retain(|_, owner| owner.strong_count() > 0);
        if let Some(owner) = owners.get(profile).and_then(Weak::upgrade) {
            return owner;
        }
        let owner = Arc::new(ProfileStorage::default());
        owners.insert(profile.to_owned(), Arc::downgrade(&owner));
        owner
    }
}

#[derive(Default)]
struct ProfileStorage {
    result: Mutex<Option<Reply>>,
}

impl ProfileStorage {
    fn clear(&self, operation: impl FnOnce() -> Reply) -> Reply {
        let mut result = self.result.lock().unwrap();
        result.get_or_insert_with(operation).clone()
    }
}

fn remove_profile_storage(dir: &std::path::Path, profile: &str) -> Reply {
    // Match Node's encodeURIComponent partition names, including dot-only IDs.
    const COMPONENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');
    let encoded = percent_encoding::utf8_percent_encode(profile, COMPONENT).to_string();
    let encoded = if matches!(profile, "." | "..") {
        encoded.replace('.', "%2E")
    } else {
        encoded
    };
    let path = dir.join("server-browser").join("profiles").join(encoded);
    let remove = || -> std::io::Result<()> {
        if std::fs::symlink_metadata(&path)?.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        }
    };
    match remove() {
        Ok(()) => Ok(Value::Null),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(json!({
            "_tag":"PreviewClearProfileError", "profileId":profile,
            "cause":{"_tag":"Error", "name":"Error", "message":error.to_string()},
        })),
    }
}

pub(super) type Events = mpsc::UnboundedReceiver<Value>;

pub(super) struct Sessions {
    epoch: String,
    state: Mutex<State>,
    profiles: Mutex<profiles::Profiles>,
    storage_owners: Mutex<HashMap<String, Weak<ProfileStorage>>>,
}

#[derive(Default)]
struct State {
    revision: u64,
    tab_sequence: u64,
    /// Snapshots in the order they were opened.
    tabs: Vec<Value>,
    subscribers: Vec<mpsc::UnboundedSender<Value>>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().to_string(),
            state: Mutex::default(),
            profiles: Mutex::default(),
            storage_owners: Mutex::default(),
        }
    }
}

impl Sessions {
    pub(super) fn subscribe(&self) -> Events {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.state().subscribers.push(sender);
        receiver
    }

    pub(super) fn call(&self, method: &str, payload: &Value) -> Reply {
        if method == "preview.stopLocalServer" && cfg!(windows) {
            payload["pid"]
                .as_u64()
                .filter(|pid| *pid > 0 && *pid <= 9_007_199_254_740_991)
                .ok_or(Value::Null)?;
            payload["port"]
                .as_u64()
                .filter(|port| (1..65536).contains(port))
                .ok_or(Value::Null)?;
            return Err(json!({"_tag":"PreviewStopLocalServerError","reason":"unsupported"}));
        }
        let thread = trimmed(&payload["threadId"], usize::MAX).ok_or(Value::Null)?;
        match method {
            "preview.open" => self.open(thread, payload),
            "preview.list" => Ok(self.list(thread)),
            "preview.close" => {
                let tab = optional(payload, "tabId", |tab| trimmed(tab, MAX_TAB_ID_UNITS))?;
                self.close(thread, tab);
                Ok(Value::Null)
            }
            _ => {
                let tab = trimmed(&payload["tabId"], MAX_TAB_ID_UNITS).ok_or(Value::Null)?;
                self.mutate(method, thread, tab, payload)
            }
        }
    }

    fn open(&self, thread: &str, payload: &Value) -> Reply {
        let url = optional(payload, "url", |url| trimmed(url, MAX_URL_UNITS))?;
        let viewport_setting = optional(payload, "viewport", viewport)?;
        let profile = optional(payload, "profileId", |id| {
            trimmed(id, 64).filter(|id| !id.chars().any(char::is_control))
        })?;
        let runtime = optional(payload, "runtime", |v| one_of(v, &["desktop", "server"]))?;
        let color_scheme = optional(payload, "colorScheme", color_scheme)?;
        let zoom = optional(payload, "zoomFactor", zoom_factor)?;
        let reveal = optional(payload, "reveal", Value::as_bool)?;

        let mut state = self.state();
        // Node numbers the tab before it checks the URL.
        state.tab_sequence += 1;
        let mut tab_id = format!("tab_{}", base36(state.tab_sequence));
        // A saved client surface must not bind to another tab after a restart.
        if runtime == Some("server") {
            tab_id = format!("{tab_id}_{}", self.epoch);
        }
        let nav_status = match url {
            Some(url) => json!({"_tag":"Loading","url":normalize_url(url)?,"title":""}),
            None => json!({"_tag":"Idle"}),
        };
        let updated_at = now();
        let mut snapshot = json!({
            "threadId":thread,
            "tabId":tab_id,
            "navStatus":nav_status,
            "canGoBack":false,
            "canGoForward":false,
            "viewport":viewport_setting.unwrap_or_else(|| json!({"_tag":"fill"})),
            "updatedAt":updated_at,
        });
        set(&mut snapshot, "profileId", profile);
        set(&mut snapshot, "runtime", runtime);
        set(&mut snapshot, "colorScheme", color_scheme);
        set(&mut snapshot, "zoomFactor", zoom);
        set(&mut snapshot, "reveal", reveal);
        state.tabs.push(snapshot.clone());
        self.publish(
            &mut state,
            json!({"type":"opened","threadId":thread,"tabId":tab_id,"createdAt":updated_at,
                "snapshot":snapshot}),
        );
        Ok(snapshot)
    }

    fn mutate(&self, method: &str, thread: &str, tab: &str, payload: &Value) -> Reply {
        // Decode the whole payload before looking the tab up, as the RPC layer does.
        let change = Change::decode(method, payload)?;
        let mut state = self.state();
        let Some(at) = state
            .tabs
            .iter()
            .position(|s| matches(s, thread, Some(tab)))
        else {
            return Err(json!({"_tag":"PreviewSessionLookupError","threadId":thread,"tabId":tab}));
        };
        let mut snapshot = state.tabs[at].clone();
        let updated_at = now();
        snapshot["updatedAt"] = updated_at.clone().into();
        let mut event =
            json!({"type":"resized","threadId":thread,"tabId":tab,"createdAt":updated_at});
        let reply = match change {
            Change::Status {
                nav_status,
                can_go_back,
                can_go_forward,
            } => {
                if snapshot["runtime"] == "server" {
                    return Err(json!({"_tag":"PreviewControlRequiredError","tabId":tab}));
                }
                snapshot["canGoBack"] = can_go_back.into();
                snapshot["canGoForward"] = can_go_forward.into();
                if nav_status["_tag"] == "LoadFailed" {
                    event["type"] = "failed".into();
                    for key in ["url", "title", "code", "description", "download"] {
                        if let Some(value) = nav_status.get(key) {
                            event[key] = value.clone();
                        }
                    }
                } else {
                    event["type"] = "navigated".into();
                }
                snapshot["navStatus"] = nav_status;
                Value::Null
            }
            Change::Resize(viewport) => {
                snapshot["viewport"] = viewport;
                snapshot.clone()
            }
            Change::Adjust {
                color_scheme,
                zoom,
                request,
            } => {
                set(&mut snapshot, "colorScheme", color_scheme);
                set(&mut snapshot, "zoomFactor", zoom);
                if !request.is_empty() {
                    event["request"] = request.into();
                }
                snapshot.clone()
            }
        };
        if event["type"] != "failed" {
            event["snapshot"] = snapshot.clone();
        }
        state.tabs[at] = snapshot;
        self.publish(&mut state, event);
        Ok(reply)
    }

    /// Closes one tab, or every tab of the thread.
    pub(super) fn close(&self, thread: &str, tab: Option<&str>) {
        let mut state = self.state();
        let created_at = now();
        let (closed, kept): (Vec<Value>, Vec<Value>) = std::mem::take(&mut state.tabs)
            .into_iter()
            .partition(|snapshot| matches(snapshot, thread, tab));
        state.tabs = kept;
        for snapshot in closed {
            self.publish(
                &mut state,
                json!({"type":"closed","threadId":thread,"tabId":snapshot["tabId"],
                    "createdAt":created_at}),
            );
        }
    }

    fn list(&self, thread: &str) -> Value {
        let state = self.state();
        let mut sessions: Vec<&Value> = state
            .tabs
            .iter()
            .filter(|s| matches(s, thread, None))
            .collect();
        sessions.sort_by_key(|s| s["updatedAt"].as_str());
        json!({"sessions":sessions,"serverEpoch":self.epoch,"revision":state.revision})
    }

    /// Runs under the state lock so subscribers see transitions in order.
    fn publish(&self, state: &mut State, mut event: Value) {
        state.revision += 1;
        event["revision"] = state.revision.into();
        event["serverEpoch"] = self.epoch.clone().into();
        state
            .subscribers
            .retain(|subscriber| subscriber.send(event.clone()).is_ok());
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

enum Change<'a> {
    Status {
        nav_status: Value,
        can_go_back: bool,
        can_go_forward: bool,
    },
    Resize(Value),
    Adjust {
        color_scheme: Option<&'a str>,
        zoom: Option<Value>,
        request: Map<String, Value>,
    },
}

impl<'a> Change<'a> {
    fn decode(method: &str, payload: &'a Value) -> Result<Self, Value> {
        Ok(match method {
            "preview.reportStatus" => Self::Status {
                nav_status: nav_status(&payload["navStatus"]).ok_or(Value::Null)?,
                can_go_back: payload["canGoBack"].as_bool().ok_or(Value::Null)?,
                can_go_forward: payload["canGoForward"].as_bool().ok_or(Value::Null)?,
            },
            "preview.resize" => Self::Resize(viewport(&payload["viewport"]).ok_or(Value::Null)?),
            "preview.adjust" => {
                let mut request = Map::new();
                if optional(payload, "hardReload", Value::as_bool)? == Some(true) {
                    request.insert("hardReload".into(), true.into());
                }
                if let Some(clear) =
                    optional(payload, "clear", |v| one_of(v, &["cookies", "cache"]))?
                {
                    request.insert("clear".into(), clear.into());
                }
                Self::Adjust {
                    color_scheme: optional(payload, "colorScheme", color_scheme)?,
                    zoom: optional(payload, "zoomFactor", zoom_factor)?,
                    request,
                }
            }
            _ => return Err(Value::Null),
        })
    }
}

fn matches(snapshot: &Value, thread: &str, tab: Option<&str>) -> bool {
    snapshot["threadId"] == thread && tab.is_none_or(|tab| snapshot["tabId"] == tab)
}

fn set<T: Into<Value>>(object: &mut Value, key: &str, value: Option<T>) {
    if let Some(value) = value {
        object[key] = value.into();
    }
}

/// An absent field is `None`; a present one must decode.
fn optional<'a, T>(
    payload: &'a Value,
    key: &str,
    decode: impl FnOnce(&'a Value) -> Option<T>,
) -> Result<Option<T>, Value> {
    match payload.get(key) {
        None => Ok(None),
        Some(value) => decode(value).map(Some).ok_or(Value::Null),
    }
}

/// `TrimmedNonEmptyString`: decoding trims, then refuses a blank or over-long value.
fn trimmed(value: &Value, max_units: usize) -> Option<&str> {
    let trimmed = value
        .as_str()?
        .trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}');
    (!trimmed.is_empty() && units(trimmed) <= max_units).then_some(trimmed)
}

/// JavaScript string length.
fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn one_of<'a>(value: &'a Value, allowed: &[&str]) -> Option<&'a str> {
    value.as_str().filter(|value| allowed.contains(value))
}

fn color_scheme(value: &Value) -> Option<&str> {
    one_of(value, &["system", "light", "dark"])
}

fn zoom_factor(value: &Value) -> Option<Value> {
    ZOOM_LEVELS
        .contains(&value.as_f64()?)
        .then(|| value.clone())
}

fn viewport(value: &Value) -> Option<Value> {
    let tag = value["_tag"].as_str()?;
    if tag == "fill" {
        return Some(json!({"_tag":"fill"}));
    }
    let dimension = |key: &str| {
        value[key]
            .as_u64()
            .filter(|size| (240..=3840).contains(size))
    };
    let (width, height) = (dimension("width")?, dimension("height")?);
    if width * height > MAX_VIEWPORT_AREA {
        return None;
    }
    let mut setting = json!({"_tag":tag,"width":width,"height":height});
    match tag {
        "freeform" => {}
        "preset" => setting["presetId"] = one_of(&value["presetId"], PRESETS)?.into(),
        _ => return None,
    }
    Some(setting)
}

fn nav_status(value: &Value) -> Option<Value> {
    let tag = value["_tag"].as_str()?;
    if tag == "Idle" {
        return Some(json!({"_tag":"Idle"}));
    }
    let url = trimmed(&value["url"], MAX_URL_UNITS)?;
    let title = value["title"]
        .as_str()
        .filter(|title| units(title) <= MAX_TITLE_UNITS)?;
    let mut status = json!({"_tag":tag,"url":url,"title":title});
    match tag {
        "Loading" | "Success" => {}
        "LoadFailed" => {
            status["code"] = value["code"].as_i64()?.into();
            status["description"] = value["description"].as_str()?.into();
            if let Some(download) = value.get("download") {
                status["download"] = json!({
                    "id": download["id"].as_str()?,
                    "fileName": download["fileName"].as_str()?,
                });
            }
        }
        _ => return None,
    }
    Some(status)
}

/// `normalizePreviewUrl` in `packages/shared/src/preview.ts`.
fn normalize_url(raw: &str) -> Result<String, Value> {
    let invalid = |reason: &str, protocol: Option<String>| {
        let mut error = json!({"_tag":"PreviewInvalidUrlError","inputLength":units(raw),
            "reason":reason});
        set(&mut error, "protocol", protocol);
        // Node attaches its normalization error as the cause.
        let detail = error["protocol"]
            .as_str()
            .map_or(String::new(), |protocol| format!(": {protocol}"));
        error["cause"] = json!({"name":"PreviewUrlNormalizationError","message":format!(
            "Invalid preview URL ({reason}{detail}; input length {}). Use an http(s) URL or a schemeless host such as localhost:5173. With preview_open, omit url when creating a new tab to open a blank tab.",
            units(raw))});
        if reason == "parse" {
            error["cause"]["cause"] = json!({"name":"TypeError","message":"Invalid URL"});
        }
        error
    };
    let explicit = scheme(raw);
    if let Some(protocol) = &explicit
        && NON_WEB_SCHEMES.contains(&protocol.as_str())
    {
        return Err(invalid("unsupported-protocol", explicit));
    }
    let lower = raw.to_ascii_lowercase();
    // A loopback address typed without a scheme is served over http.
    let use_http = ["localhost", "127.0.0.1", "0.0.0.0", "[::1]", "[::]"]
        .iter()
        .filter_map(|host| lower.strip_prefix(host))
        .any(|rest| rest.is_empty() || rest.starts_with([':', '/']));
    let has_scheme = explicit.as_ref().is_some_and(|protocol| {
        lower[protocol.len()..].starts_with("//")
            || (matches!(protocol.as_str(), "http:" | "https:")
                && (lower[protocol.len()..].starts_with('/') || !is_bare_host_port(raw)))
    });
    let candidate = if has_scheme {
        raw.to_owned()
    } else {
        format!("{}://{raw}", if use_http { "http" } else { "https" })
    };
    let parsed = url::Url::parse(&candidate).map_err(|_| invalid("parse", scheme(&candidate)))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(invalid(
            "unsupported-protocol",
            Some(format!("{}:", parsed.scheme())),
        ));
    }
    if !has_scheme && !use_http && is_loopback(parsed.host_str().unwrap_or_default()) {
        // Parsed again rather than swapping the scheme, so an explicit `:443` survives.
        return url::Url::parse(&format!("http://{raw}"))
            .map(Into::into)
            .map_err(|_| invalid("parse", Some("http:".into())));
    }
    Ok(parsed.into())
}

/// The lowercased `name:` prefix, if the text starts with one.
fn scheme(text: &str) -> Option<String> {
    let (name, _) = text.split_once(':')?;
    let mut chars = name.chars();
    (chars.next()?.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')))
    .then(|| format!("{}:", name.to_ascii_lowercase()))
}

/// `host:port`, which reads like a scheme but is not one.
fn is_bare_host_port(text: &str) -> bool {
    let Some(at) = text.find(['/', '?', '#', ':', '@']) else {
        return false;
    };
    let Some(port) = text[at..].strip_prefix(':') else {
        return false;
    };
    let digits = port.len() - port.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    at > 0 && digits > 0 && (digits == port.len() || port[digits..].starts_with(['/', '?', '#']))
}

fn is_loopback(host: &str) -> bool {
    let wildcard = matches!(host, "0.0.0.0" | "::" | "[::]");
    let host = host.to_ascii_lowercase();
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    wildcard
        || host == "localhost"
        || host == "::1"
        || host.ends_with(".localhost")
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.octets()[0] == 127)
}

fn base36(mut number: u64) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit((number % 36) as u32, 36).unwrap_or('0'));
        number /= 36;
        if number == 0 {
            return digits.into_iter().rev().collect();
        }
    }
}

/// `DateTime.formatIso`.
fn now() -> String {
    chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_storage_operations_share_an_owner_without_blocking_other_profiles() {
        let sessions = Sessions::default();
        let owner = sessions.profile_storage_owner("work/team");
        sessions
            .clear_profile_storage("work/team", || {
                assert!(
                    owner.result.try_lock().is_err(),
                    "same profile storage was not exclusively owned"
                );
                sessions
                    .clear_profile_storage("other", || {
                        assert!(owner.result.try_lock().is_err());
                        Ok(Value::Null)
                    })
                    .unwrap();
                Ok(Value::Null)
            })
            .unwrap();
        assert!(owner.result.try_lock().is_ok());
        let retained = sessions.profile_storage_owner("work/team");
        assert!(Arc::ptr_eq(&owner, &retained));
        drop(owner);
        drop(retained);
        let _other = sessions.profile_storage_owner("other");
        assert!(
            !sessions
                .storage_owners
                .lock()
                .unwrap()
                .contains_key("work/team")
        );
    }

    #[test]
    fn overlapping_profile_clears_share_results_until_final_release() {
        let sessions = Sessions::default();
        for result in [Ok(Value::Null), Err(json!({"cause":"locked"}))] {
            let first = sessions.profile_storage_owner("work/team");
            let survivor = sessions.profile_storage_owner("work/team");
            assert_eq!(first.clear(|| result.clone()), result);
            drop(first);
            assert_eq!(
                survivor.clear(|| panic!("overlapping clear repeated deletion")),
                result
            );
            sessions
                .clear_profile_storage("other", || Ok(Value::Null))
                .unwrap();
            drop(survivor);
            assert_eq!(
                sessions.clear_profile_storage("work/team", || Ok(json!("fresh"))),
                Ok(json!("fresh"))
            );
        }
    }

    #[test]
    fn clear_profile_removes_only_the_encoded_partition() {
        let sessions = Sessions::default();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("server-browser/profiles");
        std::fs::create_dir_all(root.join("survivor")).unwrap();
        std::fs::write(root.join("survivor/cookies"), "keep").unwrap();
        for (id, encoded) in [
            ("work/team", "work%2Fteam"),
            ("..", "%2E%2E"),
            (".", "%2E"),
            ("\u{e9}", "%C3%A9"),
            ("default", "default"),
        ] {
            let path = root.join(encoded);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("cookies"), "fixture").unwrap();
            assert_eq!(
                sessions.clear_profile(dir.path(), &json!({"profileId":id})),
                Ok(Value::Null)
            );
            assert!(!path.exists());
            assert!(root.exists());
            assert_eq!(
                sessions.clear_profile(dir.path(), &json!({"profileId":id})),
                Ok(Value::Null)
            );
        }
        assert_eq!(
            std::fs::read_to_string(root.join("survivor/cookies")).unwrap(),
            "keep"
        );
        std::fs::create_dir_all(root.join("incognito")).unwrap();
        assert_eq!(
            sessions.clear_profile(dir.path(), &json!({"profileId":"incognito"})),
            Ok(Value::Null)
        );
        assert!(root.join("incognito").exists());
        for id in [json!(null), json!(""), json!("a\nb"), json!("x".repeat(65))] {
            assert_eq!(
                sessions.clear_profile(dir.path(), &json!({"profileId":id})),
                Err(Value::Null)
            );
        }
        assert_eq!(scope("preview.clearProfile"), Some("preview:operate"));
    }

    #[test]
    fn clear_profile_reports_storage_errors() {
        let sessions = Sessions::default();
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let _locked = {
            use std::os::windows::fs::OpenOptionsExt;
            let path = dir.path().join("server-browser/profiles/default");
            std::fs::create_dir_all(&path).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .share_mode(0)
                .open(path.join("cookies"))
                .unwrap()
        };
        #[cfg(unix)]
        std::os::unix::fs::symlink("server-browser", dir.path().join("server-browser")).unwrap();
        let error = sessions
            .clear_profile(dir.path(), &json!({"profileId":" default "}))
            .unwrap_err();
        assert_eq!(error["_tag"], "PreviewClearProfileError");
        assert_eq!(error["profileId"], "default");
        assert!(
            error["cause"]["message"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
    }

    fn open(sessions: &Sessions, thread: &str) -> String {
        let opened = sessions
            .call("preview.open", &json!({"threadId":thread}))
            .unwrap();
        opened["tabId"].as_str().unwrap().to_owned()
    }

    #[test]
    fn publishes_each_change_with_the_next_revision() {
        let sessions = Sessions::default();
        let mut events = sessions.subscribe();
        let first = open(&sessions, "a");
        open(&sessions, "a");
        open(&sessions, "b");
        sessions
            .call(
                "preview.reportStatus",
                &json!({"threadId":"a","tabId":first,"canGoBack":true,"canGoForward":false,
                    "navStatus":{"_tag":"LoadFailed","url":"http://x/","title":"","code":-2,
                        "description":"refused"}}),
            )
            .unwrap();
        sessions
            .call("preview.close", &json!({"threadId":"a"}))
            .unwrap();
        let seen: Vec<(String, u64)> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| {
                (
                    event["type"].as_str().unwrap().to_owned(),
                    event["revision"].as_u64().unwrap(),
                )
            })
            .collect();
        let expected = ["opened", "opened", "opened", "failed", "closed", "closed"];
        assert_eq!(
            seen,
            expected
                .iter()
                .zip(1..)
                .map(|(kind, revision)| ((*kind).to_owned(), revision))
                .collect::<Vec<_>>()
        );
        let left = sessions
            .call("preview.list", &json!({"threadId":"b"}))
            .unwrap();
        assert_eq!(left["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(left["revision"], 6);
    }

    #[test]
    fn refuses_a_missing_tab_and_a_server_tab_status() {
        let sessions = Sessions::default();
        let status = |tab: &str| {
            sessions.call(
                "preview.reportStatus",
                &json!({"threadId":"a","tabId":tab,"canGoBack":false,"canGoForward":false,
                    "navStatus":{"_tag":"Idle"}}),
            )
        };
        assert_eq!(
            status("gone").unwrap_err()["_tag"],
            "PreviewSessionLookupError"
        );
        let opened = sessions
            .call("preview.open", &json!({"threadId":"a","runtime":"server"}))
            .unwrap();
        let tab = opened["tabId"].as_str().unwrap();
        assert!(tab.starts_with("tab_1_"));
        assert_eq!(
            status(tab).unwrap_err()["_tag"],
            "PreviewControlRequiredError"
        );
    }

    #[test]
    fn normalizes_urls_like_the_shared_helper() {
        for (raw, url) in [
            ("localhost:5173", "http://localhost:5173/"),
            ("LOCALHOST", "http://localhost/"),
            ("app.localhost:3000/a", "http://app.localhost:3000/a"),
            ("127.1:443", "http://127.0.0.1:443/"),
            ("example.com", "https://example.com/"),
            ("example.com:8080/x?y#z", "https://example.com:8080/x?y#z"),
            ("http:/example.com", "http://example.com/"),
            ("https:example.com", "https://example.com/"),
        ] {
            assert_eq!(normalize_url(raw).unwrap(), url, "{raw}");
        }
        for (raw, reason) in [
            ("file:///etc/passwd", "unsupported-protocol"),
            ("ftp://example.com", "unsupported-protocol"),
            ("gopher://example.com", "unsupported-protocol"),
            ("http://[bad", "parse"),
        ] {
            assert_eq!(normalize_url(raw).unwrap_err()["reason"], reason, "{raw}");
        }
    }
}
