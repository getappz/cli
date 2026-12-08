//! `scheduledTasks.upsert`'s payload, checked as `ScheduledTaskUpsertInput` in
//! `packages/contracts` decodes it: strings are trimmed, enums closed, numbers bounded, and fields
//! the contract does not name are dropped. `None` is a payload the contract refuses.

use super::schedule;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

/// The contract's `MIN_SCHEDULED_TASK_INTERVAL_MS`.
const MIN_INTERVAL_MS: i64 = 60_000;
const MAX_WEBHOOK_FILTERS: usize = 16;
const MAX_TRACKED_FOLDERS: usize = 128;
const MAX_PROVIDER_SLUG: usize = 64;

pub(super) const RUNTIME_MODES: [&str; 4] = [
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];
const INTERACTION_MODES: [&str; 2] = ["default", "plan"];
const ACTORS: [&str; 3] = ["user", "agent", "system"];
const CREATION_SOURCES: [&str; 5] = ["web", "mobile", "mcp", "provider", "server"];
const THREAD_MODES: [&str; 3] = ["new_thread", "continue", "fresh_session"];

/// A webhook's signature check as saved. The secret is what the save stores, if it names one.
pub(super) struct Signature {
    pub(super) header: String,
    pub(super) encoding: String,
    pub(super) prefix: String,
    pub(super) secret: Option<String>,
    pub(super) secret_ref: Option<String>,
}

pub(super) enum NewSchedule {
    /// An interval, fixed time or one-time schedule, in the form Node stores.
    Plain(Value),
    Webhook {
        signature: Option<Signature>,
        max_delivery_age_minutes: Option<i64>,
        dedupe: Option<Value>,
        filters: Option<Vec<Value>>,
    },
}

impl NewSchedule {
    pub(super) fn is_webhook(&self) -> bool {
        matches!(self, Self::Webhook { .. })
    }

    /// The JSON Node stores for it, as `upsert` builds it.
    pub(super) fn stored(&self, existing: Option<&Value>) -> Value {
        match self {
            Self::Plain(value) => value.clone(),
            Self::Webhook {
                signature,
                max_delivery_age_minutes,
                dedupe,
                filters,
            } => {
                let existing = existing.filter(|stored| stored["type"] == "webhook");
                let mut stored = json!({
                    "type": "webhook",
                    "signature": signature.as_ref().map(|signature| json!({
                        "header": signature.header.to_lowercase(),
                        "encoding": signature.encoding,
                        "prefix": signature.prefix,
                    })),
                    "maxDeliveryAgeMinutes": max_delivery_age_minutes,
                });
                // Omitted keeps what is stored, so a client that predates them can save a task
                // without clearing them.
                if let Some(dedupe) = dedupe
                    .as_ref()
                    .or_else(|| existing.and_then(|e| e.get("dedupe")))
                {
                    stored["dedupe"] = dedupe.clone();
                }
                let kept = existing
                    .and_then(|e| e["filters"].as_array())
                    .map(Vec::as_slice);
                let filters = filters.as_deref().or(kept);
                if let Some(filters) = filters.filter(|filters| !filters.is_empty()) {
                    stored["filters"] = filters.to_vec().into();
                }
                stored
            }
        }
    }
}

pub(super) struct Upsert {
    pub(super) id: Option<String>,
    pub(super) require_existing: bool,
    pub(super) command_id: Option<String>,
    pub(super) title: String,
    pub(super) prompt: String,
    pub(super) enabled: bool,
    pub(super) schedule: NewSchedule,
    pub(super) project_id: String,
    /// Omitted and null both keep the stored thread.
    pub(super) thread_id: Option<String>,
    pub(super) unbind_thread: bool,
    pub(super) thread_mode: Option<String>,
    pub(super) workspace_strategy: Value,
    pub(super) model_selection: Value,
    pub(super) runtime_mode: String,
    pub(super) interaction_mode: String,
    pub(super) created_by: Option<String>,
    pub(super) creation_source: Option<String>,
}

impl Upsert {
    pub(super) fn parse(payload: &Value) -> Option<Self> {
        let object = payload.as_object()?;
        Some(Self {
            id: optional(object, "id", trimmed)?,
            require_existing: optional(object, "requireExisting", boolean)?.unwrap_or(false),
            command_id: optional(object, "commandId", trimmed)?,
            title: trimmed(object.get("title")?)?,
            prompt: trimmed(object.get("prompt")?)?,
            enabled: boolean(object.get("enabled")?)?,
            schedule: schedule_input(object.get("schedule")?)?,
            project_id: trimmed(object.get("projectId")?)?,
            thread_id: match object.get("threadId") {
                None | Some(Value::Null) => None,
                Some(thread) => Some(trimmed(thread)?),
            },
            unbind_thread: optional(object, "unbindThread", boolean)?.unwrap_or(false),
            thread_mode: optional(object, "threadMode", |value| one_of(value, &THREAD_MODES))?,
            workspace_strategy: workspace_strategy(object.get("workspaceStrategy")?)?,
            model_selection: model_selection(object.get("modelSelection")?)?,
            runtime_mode: one_of(object.get("runtimeMode")?, &RUNTIME_MODES)?,
            interaction_mode: one_of(object.get("interactionMode")?, &INTERACTION_MODES)?,
            created_by: optional(object, "createdBy", |value| one_of(value, &ACTORS))?,
            creation_source: optional(object, "creationSource", |value| {
                one_of(value, &CREATION_SOURCES)
            })?,
        })
    }
}

/// An optional field: absent is `Some(None)`; present but invalid is `None`.
fn optional<T>(
    object: &Map<String, Value>,
    key: &str,
    read: impl Fn(&Value) -> Option<T>,
) -> Option<Option<T>> {
    match object.get(key) {
        None => Some(None),
        Some(value) => read(value).map(Some),
    }
}

fn boolean(value: &Value) -> Option<bool> {
    value.as_bool()
}

/// The contract's `TrimmedNonEmptyString`.
fn trimmed(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn one_of(value: &Value, allowed: &[&str]) -> Option<String> {
    let text = value.as_str()?;
    allowed.contains(&text).then(|| text.to_owned())
}

/// `Schema.Int`: a JSON number with no fraction.
fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        let number = value.as_f64()?;
        (number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0).then_some(number as i64)
    })
}

fn bounded(value: &Value, min: i64, max: i64) -> Option<i64> {
    integer(value).filter(|number| (min..=max).contains(number))
}

fn schedule_input(value: &Value) -> Option<NewSchedule> {
    let object = value.as_object()?;
    match object.get("type")?.as_str()? {
        "interval" => {
            let every_ms = integer(object.get("everyMs")?).filter(|ms| *ms >= MIN_INTERVAL_MS)?;
            Some(NewSchedule::Plain(
                json!({"type": "interval", "everyMs": every_ms}),
            ))
        }
        "fixed_time" => {
            let time = trimmed(object.get("timeOfDay")?)?;
            schedule::parse_time_of_day(&time)?;
            let mut stored = json!({"type": "fixed_time", "timeOfDay": time});
            if let Some(days) = object.get("weekdays") {
                let days = days
                    .as_array()?
                    .iter()
                    .map(|day| bounded(day, 0, 6))
                    .collect::<Option<Vec<_>>>()?;
                stored["weekdays"] = json!(days);
            }
            Some(NewSchedule::Plain(stored))
        }
        "once" => {
            let run_at = trimmed(object.get("runAt")?)?;
            static OFFSET: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"^\d{4}-\d{2}-\d{2}T([01]\d|2[0-3]):[0-5]\d(:[0-5]\d(\.\d+)?)?(Z|[+-]\d{2}:\d{2})$").unwrap()
            });
            // The server stores UTC, which has to stay a four-digit year to be read back.
            let time = OFFSET
                .is_match(&run_at)
                .then(|| schedule::parse_iso(&run_at))
                .flatten()?;
            (0..=9999)
                .contains(&chrono::Datelike::year(&time))
                .then_some(())?;
            Some(NewSchedule::Plain(
                json!({"type": "once", "runAt": schedule::iso(time)}),
            ))
        }
        "webhook" => webhook_input(object),
        _ => None,
    }
}

fn webhook_input(object: &Map<String, Value>) -> Option<NewSchedule> {
    let signature = match object.get("signature") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let signature = value.as_object()?;
            Some(Signature {
                header: trimmed(signature.get("header")?)?,
                encoding: one_of(signature.get("encoding")?, &["hex", "base64"])?,
                prefix: signature.get("prefix")?.as_str()?.to_owned(),
                secret: optional(signature, "secret", trimmed)?,
                secret_ref: optional(signature, "secretRef", trimmed)?,
            })
        }
    };
    let max_delivery_age_minutes = match object.get("maxDeliveryAgeMinutes") {
        None | Some(Value::Null) => None,
        Some(minutes) => Some(bounded(minutes, 1, 24 * 60)?),
    };
    let dedupe = optional(object, "dedupe", dedupe)?;
    let filters = match object.get("filters") {
        None => None,
        Some(filters) => {
            let filters = filters
                .as_array()
                .filter(|filters| filters.len() <= MAX_WEBHOOK_FILTERS)?;
            Some(filters.iter().map(filter).collect::<Option<Vec<_>>>()?)
        }
    };
    Some(NewSchedule::Webhook {
        signature,
        max_delivery_age_minutes,
        dedupe,
        filters,
    })
}

/// The contract's `isWebhookDedupeTemplate`: at least one `{{...}}` of a request part, nothing
/// else braced.
pub(super) fn is_dedupe_template(template: &str) -> bool {
    static PLACEHOLDER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\{\{([^{}]*)\}\}").unwrap());
    static EXPRESSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:(?:body|headers|query)(?:\.\s*[^.\s][^.]*)*|request)$").unwrap()
    });
    let mut any = false;
    for found in PLACEHOLDER.captures_iter(template) {
        any = true;
        if !EXPRESSION.is_match(found[1].trim()) {
            return false;
        }
    }
    let remainder = PLACEHOLDER.replace_all(template, "");
    any && !remainder.contains("{{") && !remainder.contains("}}")
}

fn dedupe(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let template = |key: &str| {
        optional(object, key, |value| {
            value
                .as_str()
                .filter(|text| is_dedupe_template(text))
                .map(str::to_owned)
        })
    };
    let mut stored = Map::new();
    if let Some(key) = template("replayKey")? {
        stored.insert("replayKey".into(), key.into());
    }
    if let Some(key) = template("coalesceKey")? {
        stored.insert("coalesceKey".into(), key.into());
    }
    if let Some(window) = optional(object, "coalesceWindowSeconds", |value| {
        bounded(value, 10, 3600)
    })? {
        stored.insert("coalesceWindowSeconds".into(), window.into());
    }
    Some(Value::Object(stored))
}

fn filter(value: &Value) -> Option<Value> {
    static PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(body|headers|query)(\.|$)").unwrap());
    let object = value.as_object()?;
    let path = trimmed(object.get("path")?).filter(|path| PATH.is_match(path))?;
    match object.get("op")?.as_str()? {
        op @ ("equals" | "notEquals" | "startsWith") => {
            Some(json!({"path": path, "op": op, "value": object.get("value")?.as_str()?}))
        }
        "in" => {
            // Forms edit the list as comma-separated text, so each value must survive that.
            let values = object
                .get("value")?
                .as_array()
                .filter(|values| !values.is_empty())?;
            let values = values
                .iter()
                .map(|value| {
                    let text = value.as_str()?;
                    let edge = |c: char| c == ',' || c.is_whitespace();
                    let whole = !text.is_empty()
                        && !text.contains(',')
                        && !text.starts_with(edge)
                        && !text.ends_with(edge);
                    whole.then_some(text)
                })
                .collect::<Option<Vec<_>>>()?;
            Some(json!({"path": path, "op": "in", "value": values}))
        }
        "exists" => Some(json!({"path": path, "op": "exists"})),
        _ => None,
    }
}

/// Git's own definition of the whitespace around a ref name; Unicode spaces stay.
fn trim_ref(text: &str) -> &str {
    text.trim_matches(|c: char| c == ' ' || ('\t'..='\r').contains(&c))
}

fn git_ref(value: &Value) -> Option<String> {
    let text = trim_ref(value.as_str()?);
    (!text.is_empty()).then(|| text.to_owned())
}

fn workspace_strategy(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let mut stored = Map::new();
    stored.insert("type".into(), object.get("type")?.clone());
    let branch = optional(object, "branch", git_ref)?;
    match object.get("type")?.as_str()? {
        "root" => {}
        "existing_worktree" => {
            stored.insert(
                "worktreePath".into(),
                trimmed(object.get("worktreePath")?)?.into(),
            );
        }
        "worktree" => {
            stored.insert("baseRef".into(), git_ref(object.get("baseRef")?)?.into());
        }
        _ => return None,
    }
    if let Some(branch) = branch {
        stored.insert("branch".into(), branch.into());
    }
    if stored["type"] == "worktree" {
        if let Some(start) = optional(object, "startFromOrigin", boolean)? {
            stored.insert("startFromOrigin".into(), start.into());
        }
        if let Some(repositories) = object.get("repositories") {
            let repositories = repositories
                .as_array()
                .filter(|list| list.len() <= MAX_TRACKED_FOLDERS)?;
            let repositories = repositories
                .iter()
                .map(|repository| Some(json!({"path": trimmed(repository.get("path")?)?})))
                .collect::<Option<Vec<_>>>()?;
            stored.insert("repositories".into(), repositories.into());
        }
    }
    Some(Value::Object(stored))
}

/// The contract's `ModelSelection`: `provider` still names the instance for older callers, and
/// options arrive as a list or as a legacy object of strings and booleans.
fn model_selection(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let instance = match object.get("instanceId") {
        Some(instance) => instance,
        None => object
            .get("provider")
            .filter(|provider| provider.is_string())?,
    };
    let instance = trimmed(instance)?;
    let slug = instance
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
        && instance
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    (slug && instance.chars().count() <= MAX_PROVIDER_SLUG).then_some(())?;
    let mut stored = json!({"instanceId": instance, "model": trimmed(object.get("model")?)?});
    match object.get("options") {
        None | Some(Value::Null) => {}
        Some(Value::Array(options)) => {
            let options = options
                .iter()
                .map(|option| {
                    let value = match option.get("value")? {
                        Value::Bool(flag) => Value::Bool(*flag),
                        text => Value::String(trimmed(text)?),
                    };
                    Some(json!({"id": trimmed(option.get("id")?)?, "value": value}))
                })
                .collect::<Option<Vec<_>>>()?;
            stored["options"] = options.into();
        }
        Some(Value::Object(legacy)) => {
            let options: Vec<Value> = legacy
                .iter()
                .filter_map(|(key, value)| {
                    let id = key.trim();
                    let value = match value {
                        Value::Bool(flag) => Value::Bool(*flag),
                        Value::String(text) if !text.trim().is_empty() => {
                            Value::String(text.trim().to_owned())
                        }
                        _ => return None,
                    };
                    (!id.is_empty()).then(|| json!({"id": id, "value": value}))
                })
                .collect();
            stored["options"] = options.into();
        }
        Some(_) => return None,
    }
    Some(stored)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A payload the contract accepts, with `changes` merged over it.
    fn payload(changes: Value) -> Value {
        let mut payload = json!({
            "title": "  Digest ", "prompt": "Summarize", "enabled": true,
            "schedule": {"type": "interval", "everyMs": 300000}, "projectId": "project-1",
            "workspaceStrategy": {"type": "root"},
            "modelSelection": {"instanceId": "codex", "model": "gpt-test"},
            "runtimeMode": "full-access", "interactionMode": "default",
        });
        for (key, value) in changes.as_object().unwrap() {
            payload[key] = value.clone();
        }
        payload
    }

    fn parse(changes: Value) -> Option<Upsert> {
        Upsert::parse(&payload(changes))
    }

    fn plain(task: &Upsert) -> Value {
        task.schedule.stored(None)
    }

    #[test]
    fn accepts_what_the_contract_accepts_and_trims_its_strings() {
        let task = parse(json!({"id": " scheduled-task:a ", "unknownField": 1})).unwrap();
        assert_eq!(
            (task.title.as_str(), task.id.as_deref()),
            ("Digest", Some("scheduled-task:a"))
        );
        assert_eq!(
            (task.created_by, task.creation_source, task.thread_id),
            (None, None, None)
        );
        assert_eq!(
            task.model_selection,
            json!({"instanceId": "codex", "model": "gpt-test"})
        );
    }

    #[test]
    fn refuses_what_the_contract_refuses() {
        for bad in [
            json!({"title": "  "}),
            json!({"prompt": 3}),
            json!({"enabled": "yes"}),
            json!({"projectId": ""}),
            json!({"runtimeMode": "yolo"}),
            json!({"interactionMode": "chat"}),
            json!({"createdBy": "robot"}),
            json!({"creationSource": "email"}),
            json!({"threadMode": "sometimes"}),
            json!({"requireExisting": "no"}),
            json!({"threadId": 4}),
            json!({"modelSelection": {"instanceId": "9codex", "model": "m"}}),
            json!({"modelSelection": {"instanceId": "codex", "model": " "}}),
            json!({"modelSelection": {"model": "m"}}),
            json!({"workspaceStrategy": {"type": "worktree"}}),
            json!({"workspaceStrategy": {"type": "tree"}}),
            json!({"workspaceStrategy": {"type": "root", "branch": " "}}),
        ] {
            assert!(parse(bad.clone()).is_none(), "{bad}");
        }
        assert!(Upsert::parse(&json!([])).is_none());
        let mut missing = payload(json!({}));
        missing.as_object_mut().unwrap().remove("schedule");
        assert!(Upsert::parse(&missing).is_none());
    }

    #[test]
    fn intervals_need_a_whole_minute_or_more_and_times_need_a_real_clock() {
        let schedule = |schedule| parse(json!({"schedule": schedule}));
        assert!(schedule(json!({"type": "interval", "everyMs": 59999})).is_none());
        assert!(schedule(json!({"type": "interval", "everyMs": 60000.5})).is_none());
        assert_eq!(
            plain(&schedule(json!({"type": "interval", "everyMs": 60000})).unwrap())["everyMs"],
            60000
        );
        assert!(schedule(json!({"type": "fixed_time", "timeOfDay": "24:00"})).is_none());
        assert!(schedule(json!({"type": "fixed_time", "timeOfDay": "9:5"})).is_none());
        assert!(
            schedule(json!({"type": "fixed_time", "timeOfDay": "09:00", "weekdays": [7]}))
                .is_none()
        );
        assert!(
            schedule(json!({"type": "fixed_time", "timeOfDay": "09:00", "weekdays": [1.5]}))
                .is_none()
        );
        assert_eq!(
            plain(
                &schedule(json!({"type": "fixed_time", "timeOfDay": " 9:30 ", "weekdays": [1, 3]}))
                    .unwrap()
            ),
            json!({"type": "fixed_time", "timeOfDay": "9:30", "weekdays": [1, 3]})
        );
        assert!(schedule(json!({"type": "cron"})).is_none());
    }

    #[test]
    fn a_one_time_run_needs_an_offset_and_is_stored_in_utc() {
        let once = |run_at| parse(json!({"schedule": {"type": "once", "runAt": run_at}}));
        assert_eq!(
            plain(&once("2026-12-08T10:30+05:30").unwrap()),
            json!({"type": "once", "runAt": "2026-12-08T05:00:00.000Z"})
        );
        assert_eq!(
            plain(&once(" 2026-12-08T10:30:15.1234Z ").unwrap())["runAt"],
            "2026-12-08T10:30:15.123Z"
        );
        for bad in [
            "2026-12-08T10:30",
            "2026-12-08",
            "2026-02-30T10:00Z",
            "2026-12-08T24:00Z",
            "tomorrow",
            "2026-12-08 10:00Z",
        ] {
            assert!(once(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_webhook_schedule_keeps_what_is_stored_when_the_client_leaves_it_out() {
        let task = parse(json!({"schedule": {
            "type": "webhook", "signature": {"header": "X-Hub-Signature-256", "encoding": "hex", "prefix": "sha256=", "secret": " s3 "},
            "dedupe": {"replayKey": "{{body.id}}", "coalesceWindowSeconds": 30},
            "filters": [{"path": "body.action", "op": "equals", "value": "opened"}, {"path": "headers", "op": "exists"},
                        {"path": "query.x", "op": "in", "value": ["a", "b c"]}],
        }}))
        .unwrap();
        let stored = plain(&task);
        assert_eq!(
            stored["signature"],
            json!({"header": "x-hub-signature-256", "encoding": "hex", "prefix": "sha256="})
        );
        assert_eq!(stored["maxDeliveryAgeMinutes"], Value::Null);
        assert_eq!(
            stored["filters"][2],
            json!({"path": "query.x", "op": "in", "value": ["a", "b c"]})
        );
        let NewSchedule::Webhook { signature, .. } = &task.schedule else {
            panic!()
        };
        assert_eq!(signature.as_ref().unwrap().secret.as_deref(), Some("s3"));
        let bare = parse(json!({"schedule": {"type": "webhook"}})).unwrap();
        let resaved = bare.schedule.stored(Some(&stored));
        assert_eq!(resaved["dedupe"], stored["dedupe"]);
        assert_eq!(resaved["filters"], stored["filters"]);
        assert_eq!(resaved["signature"], Value::Null);
        // An empty list clears the stored filters.
        let cleared = parse(json!({"schedule": {"type": "webhook", "filters": []}})).unwrap();
        assert!(
            cleared
                .schedule
                .stored(Some(&stored))
                .get("filters")
                .is_none()
        );
    }

    #[test]
    fn webhook_limits_follow_the_contract() {
        let webhook = |changes: Value| {
            let mut schedule = json!({"type": "webhook"});
            for (key, value) in changes.as_object().unwrap() {
                schedule[key] = value.clone();
            }
            parse(json!({"schedule": schedule}))
        };
        assert!(webhook(json!({"maxDeliveryAgeMinutes": 0})).is_none());
        assert!(webhook(json!({"maxDeliveryAgeMinutes": 1441})).is_none());
        assert!(webhook(json!({"maxDeliveryAgeMinutes": 1440})).is_some());
        assert!(webhook(json!({"maxDeliveryAgeMinutes": null})).is_some());
        assert!(
            webhook(json!({"signature": {"header": "x", "encoding": "md5", "prefix": ""}}))
                .is_none()
        );
        assert!(
            webhook(json!({"signature": {"header": " ", "encoding": "hex", "prefix": ""}}))
                .is_none()
        );
        assert!(webhook(json!({"signature": {"header": "x", "encoding": "hex"}})).is_none());
        assert!(webhook(json!({"dedupe": {"replayKey": "no placeholder"}})).is_none());
        assert!(webhook(json!({"dedupe": {"replayKey": "{{cookies.id}}"}})).is_none());
        assert!(webhook(json!({"dedupe": {"coalesceWindowSeconds": 9}})).is_none());
        assert!(
            webhook(
                json!({"dedupe": {"coalesceKey": "{{request}}", "coalesceWindowSeconds": 3600}})
            )
            .is_some()
        );
        assert!(
            webhook(json!({"filters": vec![json!({"path": "body", "op": "exists"}); 17]}))
                .is_none()
        );
        for bad in [
            json!({"path": "cookies.a", "op": "exists"}),
            json!({"path": "bodyx", "op": "exists"}),
            json!({"path": "body.a", "op": "matches", "value": "x"}),
            json!({"path": "body.a", "op": "equals"}),
            json!({"path": "body.a", "op": "in", "value": []}),
            json!({"path": "body.a", "op": "in", "value": ["a,b"]}),
            json!({"path": "body.a", "op": "in", "value": [" a"]}),
            json!({"path": "body.a", "op": "in", "value": [""]}),
        ] {
            assert!(
                webhook(json!({"filters": [bad.clone()]})).is_none(),
                "{bad}"
            );
        }
    }

    #[test]
    fn dedupe_templates_name_a_request_part_and_nothing_else_braced() {
        for good in [
            "{{body.id}}",
            "a-{{headers.x-id}}-{{query.q}}",
            "{{ request }}",
            "{{body.a.b}}",
        ] {
            assert!(is_dedupe_template(good), "{good}");
        }
        for bad in [
            "plain",
            "{{body.id}",
            "{{body.id}} }}",
            "{{cookie.id}}",
            "{{}}",
            "{{body.}}",
        ] {
            assert!(!is_dedupe_template(bad), "{bad}");
        }
    }

    #[test]
    fn workspace_strategies_and_model_options_are_normalised() {
        let strategy = |strategy| {
            parse(json!({"workspaceStrategy": strategy})).map(|task| task.workspace_strategy)
        };
        assert_eq!(
            strategy(
                json!({"type": "worktree", "baseRef": " main ", "branch": "topic", "startFromOrigin": true,
                "repositories": [{"path": " /a "}], "extra": 1})
            ),
            Some(
                json!({"type": "worktree", "baseRef": "main", "branch": "topic", "startFromOrigin": true,
                "repositories": [{"path": "/a"}]})
            )
        );
        assert_eq!(
            strategy(json!({"type": "existing_worktree", "worktreePath": " /w "})),
            Some(json!({"type": "existing_worktree", "worktreePath": "/w"}))
        );
        assert!(strategy(json!({"type": "existing_worktree"})).is_none());
        let model = |selection| {
            parse(json!({"modelSelection": selection})).map(|task| task.model_selection)
        };
        assert_eq!(
            model(
                json!({"provider": "claudeAgent", "model": " opus ", "options": {" effort ": " high ", "fast": true, "bad": 3, "": "x"}})
            ),
            Some(json!({"instanceId": "claudeAgent", "model": "opus",
                "options": [{"id": "effort", "value": "high"}, {"id": "fast", "value": true}]}))
        );
        assert_eq!(
            model(
                json!({"instanceId": "codex", "model": "m", "options": [{"id": "a", "value": "b"}]})
            ),
            Some(
                json!({"instanceId": "codex", "model": "m", "options": [{"id": "a", "value": "b"}]})
            )
        );
        assert!(
            model(
                json!({"instanceId": "codex", "model": "m", "options": [{"id": "a", "value": 1}]})
            )
            .is_none()
        );
        assert!(model(json!({"instanceId": "codex", "model": "m", "options": "x"})).is_none());
    }
}
