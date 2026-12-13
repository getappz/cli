//! `request_secret` and the card's `secrets.answerRequest`, as Node's `SecretRequests`. Values stay
//! in the secret store behind one-use refs; orchestration records only the request's status.
use super::create_threads::{Outcome, broken, caller, invalid, only, text};
use super::*;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{
    io::Write,
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

const TTL: Duration = Duration::from_secs(24 * 60 * 60);
const POLL: Duration = Duration::from_millis(500);
const NO_RUN: &str =
    "Asking for a secret requires an active run owned by this MCP provider session.";

/// One answer or delivery at a time: fields are stored one by one, and a ref is used once.
static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

/// Creates an owner-only file whole, leaving one already there as it is.
fn create(path: &Path, value: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or("A secret needs a directory")?;
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(value)?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Err(error) if error.error.kind() != std::io::ErrorKind::AlreadyExists => {
            Err(error.error.into())
        }
        _ => Ok(()),
    }
}

/// The 32 hex digits naming a value, keyed by the store's salt as Node keys its refs.
fn name(dir: &Path, thread: &str, rest: &str) -> Result<String> {
    let salt = dir.join("secrets").join("secret-request-salt.bin");
    if !salt.exists() {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
        create(&salt, &bytes)?;
    }
    let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let mut mac = Hmac::<Sha256>::new_from_slice(hex(&std::fs::read(salt)?).as_bytes())?;
    mac.update(format!("{thread}\0{rest}").as_bytes());
    Ok(hex(&mac.finalize().into_bytes()[..16]))
}

fn field_name(dir: &Path, thread: &str, item: &str, field: Option<&str>) -> Result<String> {
    match field {
        None => name(dir, thread, item),
        Some(field) => name(dir, thread, &format!("{item}\0{field}")),
    }
}

fn stored(dir: &Path, name: &str) -> PathBuf {
    dir.join("secrets").join(format!("secret-request-{name}.bin"))
}

/// The card's field names; `None` is the value of a card without fields.
fn fields(item: &Value) -> Vec<Option<&str>> {
    match item["fields"].as_array() {
        None => vec![None],
        Some(fields) => fields.iter().map(|field| field["name"].as_str()).collect(),
    }
}

/// Drops refs and files past their day.
fn sweep(dir: &Path) {
    let secrets = dir.join("secrets");
    for (folder, prefix) in [(secrets.join("files"), ""), (secrets, "secret-request-")] {
        let Ok(entries) = std::fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let file = entry.file_name();
            let file = file.to_string_lossy();
            let expired = entry
                .metadata()
                .and_then(|data| data.modified())
                .ok()
                .and_then(|at| SystemTime::now().duration_since(at).ok())
                .is_some_and(|age| age > TTL);
            if file.starts_with(prefix) && file != "secret-request-salt.bin" && expired {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn card(db: &Connection, thread: &str, item: &str) -> Result<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE turn_item_id=?1 AND thread_id=?2 AND type='secret_request'",
            [item, thread],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

/// The run's status and payload.
fn run(db: &Connection, run: &str) -> Result<(String, Value)> {
    let (status, raw): (String, String) = db.query_row(
        "SELECT status,payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [run],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((status, serde_json::from_str(&raw)?))
}

fn ended(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
    )
}

fn save_card(tx: &Transaction, item: &Value, at: &str) -> Result<()> {
    let (thread, rid) = (
        item["threadId"].as_str().unwrap_or_default(),
        item["runId"].as_str(),
    );
    tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items
         (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,'secret_request',?6,?7,?8)
         ON CONFLICT(turn_item_id) DO UPDATE SET status=excluded.status,updated_at=excluded.updated_at,
           payload_json=excluded.payload_json",
        params![item["id"].as_str(), thread, rid, item["nodeId"].as_str(), item["ordinal"].as_i64(),
            item["status"].as_str(), at, item.to_string()],
    )?;
    projection::event(tx, thread, rid, "turn-item.updated", item, at)
}

/// Ends a card that is still pending; one already answered keeps its answer.
fn close(tx: &Transaction, mut item: Value, status: &str, at: &str) -> Result<()> {
    if item["secretStatus"] != "pending" {
        return Ok(());
    }
    item["secretStatus"] = status.into();
    item["status"] = if status == "saved" { "completed" } else { "cancelled" }.into();
    item["completedAt"] = at.into();
    item["updatedAt"] = at.into();
    save_card(tx, &item, at)
}

fn refused(reason: &str) -> Value {
    json!({"_tag":"SecretRequestError","reason":reason})
}

/// The card an answer is for, still open with its run live.
fn pending_card(db: &Connection, thread: &str, id: &str) -> std::result::Result<Value, &'static str> {
    let item = card(db, thread, id)
        .map_err(|_| "load_failed")?
        .ok_or("not_found")?;
    if item["secretStatus"] != "pending" {
        return Err("already_answered");
    }
    let (status, _) = run(db, item["runId"].as_str().ok_or("not_found")?).map_err(|_| "load_failed")?;
    if ended(&status) {
        return Err("agent_stopped");
    }
    Ok(item)
}

/// A secret provider reference answering a card: read once, then saved as a typed value is,
/// except untrimmed. The read may wait on an unlock, so no transaction is held across it.
/// `None` is a reference Node's schema would refuse.
fn by_reference(dir: &Path, thread: &str, id: &str, secret: &Value) -> Option<std::result::Result<Value, Value>> {
    use crate::serve::provider_secret_reference::{label, read_fresh};
    let provider = secret["provider"].as_str()?.trim();
    let reference = secret["reference"].as_str()?.trim();
    let slug = provider.len() <= 64
        && provider.starts_with(|c: char| c.is_ascii_alphanumeric())
        && provider.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if !slug || reference.is_empty() || reference.len() > 1024 || reference.contains(['\r', '\n']) {
        return None;
    }
    let wanted = open(dir)
        .map_err(|_| "load_failed")
        .and_then(|db| pending_card(&db, thread, id))
        .and_then(|item| match item["fields"].is_array() {
            true => Err("fields_mismatch"),
            false => Ok(()),
        });
    if let Err(reason) = wanted {
        return Some(Err(refused(reason)));
    }
    let value = read_fresh(dir, &json!({"provider":provider,"reference":reference}))
        .filter(|value| !value.trim().is_empty());
    let Some(value) = value else {
        let mut error = refused("reference_unreadable");
        error["provider"] = label(dir, provider).into();
        return Some(Err(error));
    };
    Some(
        record_answer(dir, thread, id, Some(&json!({"secret":value})), true)
            .map(|()| Value::Null)
            .map_err(refused),
    )
}

fn record_answer(dir: &Path, thread: &str, id: &str, values: Option<&Value>, exact: bool) -> std::result::Result<(), &'static str> {
    let _held = lock();
    sweep(dir);
    let mut db = open(dir).map_err(|_| "load_failed")?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| "load_failed")?;
    let item = pending_card(&tx, thread, id)?;
    let mut saved = Vec::new();
    if let Some(answer) = values {
        let project: String = tx
            .query_row(
                "SELECT project_id FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [thread],
                |row| row.get(0),
            )
            .map_err(|_| "load_failed")?;
        let wanted = fields(&item);
        let given = |field: Option<&str>| match field {
            None => answer["secret"].as_str(),
            Some(field) => answer["values"][field].as_str(),
        };
        if item["fields"].is_array()
            && answer["values"].as_object().is_none_or(|values| values.len() != wanted.len())
        {
            return Err("fields_mismatch");
        }
        let values = wanted
            .iter()
            .map(|field| {
                let value = given(*field)
                    .map(|value| if exact { value } else { value.trim() })
                    .filter(|value| !value.is_empty());
                value.map(|value| (*field, value)).ok_or("fields_mismatch")
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (field, value) in values {
            let path = field_name(dir, thread, id, field)
                .map(|name| stored(dir, &name))
                .map_err(|_| "store_failed")?;
            let record = json!({"projectId":project,"value":value,
                "savedAt":chrono::Utc::now().timestamp_millis()});
            saved.push(path.clone());
            if create(&path, record.to_string().as_bytes()).is_err() {
                saved.iter().for_each(|path| drop(std::fs::remove_file(path)));
                return Err("store_failed");
            }
        }
    }
    let state = if values.is_some() { "saved" } else { "declined" };
    let written = close(&tx, item, state, &now()).and_then(|()| Ok(tx.commit()?));
    if written.is_err() {
        saved.iter().for_each(|path| drop(std::fs::remove_file(path)));
        return Err("record_failed");
    }
    publish_projection(thread);
    Ok(())
}

/// `secrets.answerRequest`; `None` for a payload its schema would refuse.
pub(crate) fn answer(dir: &Path, input: &Value) -> Option<std::result::Result<Value, Value>> {
    let thread = input["threadId"].as_str().filter(|s| !s.is_empty())?;
    let id = input["turnItemId"].as_str().filter(|s| !s.is_empty())?;
    let answer = &input["answer"];
    let values = match answer["type"].as_str()? {
        "decline" => None,
        "save" => Some(answer),
        "reference" => return by_reference(dir, thread, id, &answer["reference"]),
        _ => return None,
    };
    Some(
        record_answer(dir, thread, id, values, false)
            .map(|()| Value::Null)
            .map_err(refused),
    )
}

/// Hands a saved value to the tool that takes its ref, once, and only within its project.
pub(crate) fn consume(dir: &Path, reference: &str, project: &str) -> std::result::Result<String, &'static str> {
    let name = reference
        .strip_prefix("secret-ref:")
        .filter(|name| name.len() == 32 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or("That secretRef is not valid.")?;
    let unavailable = "That secretRef was already used or does not exist. Ask the user again with request_secret.";
    let _held = lock();
    let path = stored(dir, name);
    let record: Value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| unavailable)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(unavailable),
        Err(_) => return Err("Could not read the secret."),
    };
    let value = record["value"]
        .as_str()
        .filter(|_| record["projectId"] == project)
        .ok_or(unavailable)?;
    let age = chrono::Utc::now().timestamp_millis() - record["savedAt"].as_i64().unwrap_or_default();
    // A value that cannot be deleted is not handed out, so a ref is never used twice.
    if std::fs::remove_file(&path).is_err() {
        return Err("Could not use that secretRef. Try again.");
    }
    if age > TTL.as_millis() as i64 {
        return Err("That secretRef expired. Ask the user again with request_secret.");
    }
    Ok(value.to_owned())
}

/// Writes an owner-only file for the agent's shell. A retry gets the file the first call wrote.
fn file(dir: &Path, name: &str, value: &str) -> Outcome<String> {
    let path = dir.join("secrets").join("files").join(name);
    create(&path, value.as_bytes()).map_err(broken)?;
    Ok(path.to_string_lossy().into_owned())
}

/// Moves a saved card's value to its file; the stored copy goes only once the file is whole.
fn deliver(dir: &Path, thread: &str, item: &str, field: Option<&str>) -> Outcome<String> {
    let name = field_name(dir, thread, item, field).map_err(broken)?;
    let path = dir.join("secrets").join("files").join(&name);
    let held = stored(dir, &name);
    let path = if path.exists() {
        path.to_string_lossy().into_owned()
    } else {
        let value = std::fs::read(&held)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|record| record["value"].as_str().map(str::to_owned))
            .ok_or_else(|| {
                broken("That secretRef was already used or does not exist. Ask the user again with request_secret.")
            })?;
        file(dir, &name, &value)?
    };
    match std::fs::remove_file(held) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(broken("Could not use that secretRef. Try again."))
        }
        _ => Ok(path),
    }
}

struct Ask {
    card: Value,
    value: Option<String>,
    key: String,
    timeout: Duration,
}

fn arguments(args: &Value) -> Outcome<Ask> {
    only(
        args,
        &["label", "reason", "url", "placeholder", "delivery", "fields", "value", "timeoutMs", "clientRequestId"],
        "the arguments",
    )?;
    let required = |key: &str| {
        text(&args[key], key, usize::MAX)?.ok_or_else(|| invalid(format!("Missing {key}")))
    };
    let mut card = json!({"label":required("label")?,"reason":required("reason")?});
    if let Some(page) = text(&args["url"], "url", usize::MAX)? {
        let web = url::Url::parse(page)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host());
        if !web {
            return Err(invalid("url must be an http(s) URL"));
        }
        card["url"] = page.into();
    }
    if let Some(placeholder) = text(&args["placeholder"], "placeholder", usize::MAX)? {
        card["placeholder"] = placeholder.into();
    }
    let delivery = text(&args["delivery"], "delivery", 16)?;
    if delivery.is_some_and(|d| !matches!(d, "secretRef" | "file")) {
        return Err(invalid("Invalid delivery"));
    }
    if delivery == Some("file") {
        card["delivery"] = "file".into();
    }
    let value = match &args["value"] {
        Value::Null => None,
        value => Some(value.as_str().filter(|v| !v.is_empty()).ok_or_else(|| invalid("Invalid value"))?.to_owned()),
    };
    if !args["fields"].is_null() {
        if value.is_some() || delivery == Some("secretRef") {
            return Err(invalid("`fields` values are saved as files. Leave out `value` and `delivery: \"secretRef\"`."));
        }
        let given = args["fields"]
            .as_array()
            .filter(|fields| (1..=8).contains(&fields.len()))
            .ok_or_else(|| invalid("fields needs between 1 and 8 entries"))?;
        let mut names = std::collections::HashSet::new();
        let mut list = Vec::new();
        for field in given {
            only(field, &["name", "label", "placeholder", "secret"], "a field")?;
            let name = text(&field["name"], "field name", 32)?
                .filter(|name| name.starts_with(|c: char| c.is_ascii_alphabetic())
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
                .ok_or_else(|| invalid("Invalid field name"))?;
            if !names.insert(name) {
                return Err(invalid("Field names must be unique"));
            }
            let label = text(&field["label"], "field label", usize::MAX)?
                .ok_or_else(|| invalid("Missing field label"))?;
            let mut entry = json!({"name":name,"label":label});
            if let Some(placeholder) = text(&field["placeholder"], "placeholder", usize::MAX)? {
                entry["placeholder"] = placeholder.into();
            }
            match &field["secret"] {
                Value::Null => {}
                Value::Bool(secret) => entry["secret"] = (*secret).into(),
                _ => return Err(invalid("Invalid secret")),
            }
            list.push(entry);
        }
        card["fields"] = list.into();
        card["delivery"] = "file".into();
    } else if value.is_some() && delivery == Some("secretRef") {
        return Err(invalid("A pasted `value` is saved as a file. Leave out `delivery: \"secretRef\"`."));
    }
    let timeout = match &args["timeoutMs"] {
        Value::Null => 600_000,
        value => value
            .as_u64()
            .filter(|ms| (1_000..=3_600_000).contains(ms))
            .ok_or_else(|| invalid("Invalid timeoutMs"))?,
    };
    Ok(Ask {
        card,
        value,
        key: text(&args["clientRequestId"], "clientRequestId", 256)?.map_or_else(id, str::to_owned),
        timeout: Duration::from_millis(timeout),
    })
}

/// Records the pending card; a retry keeps the one it already made.
fn open_card(db: &mut Connection, session: &str, thread: &str, ask: &Ask) -> Outcome<Value> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(broken)?;
    let caller = caller(&tx, session, thread).map_err(|(code, message)| {
        (code, if code == "parent_not_active" { NO_RUN.into() } else { message })
    })?;
    let node = caller.run_record["rootNodeId"]
        .as_str()
        .ok_or(("parent_not_active", NO_RUN.to_owned()))?
        .to_owned();
    let item_id = format!("turn-item:secret-request:{thread}:{}:{}", caller.run, ask.key);
    if let Some(item) = card(&tx, thread, &item_id).map_err(broken)? {
        return Ok(item);
    }
    let at = now();
    let ordinal: i64 = tx
        .query_row(
            "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
            [thread],
            |row| row.get(0),
        )
        .map_err(broken)?;
    let turn: Option<String> = tx
        .query_row(
            "SELECT provider_turn_id FROM orchestration_v2_projection_provider_turns
             WHERE run_attempt_id=?1 AND status='running'",
            [caller.run_record["activeAttemptId"].as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(broken)?;
    let mut item = ask.card.clone();
    for (key, value) in json!({"id":item_id,"threadId":thread,"runId":caller.run,"nodeId":node,
        "providerThreadId":caller.run_record["providerThreadId"],"providerTurnId":turn,
        "nativeItemRef":null,"parentItemId":null,"ordinal":ordinal,"status":"waiting",
        "title":ask.card["label"],"startedAt":at,"completedAt":null,"updatedAt":at,
        "type":"secret_request","secretStatus":"pending"})
    .as_object()
    .into_iter()
    .flatten()
    {
        item[key] = value.clone();
    }
    save_card(&tx, &item, &at).map_err(broken)?;
    tx.commit().map_err(broken)?;
    publish_projection(thread);
    Ok(item)
}

/// Waits for the card's answer. Only this call can hand the agent its ref, so a card it stops
/// waiting on is closed.
fn wait(db: &mut Connection, thread: &str, opened: &Value, timeout: Duration) -> Result<String> {
    let id = opened["id"].as_str().unwrap_or_default();
    let started = Instant::now();
    loop {
        let item = card(db, thread, id)?.ok_or("The secret request is gone")?;
        let status = item["secretStatus"].as_str().unwrap_or_default();
        if status != "pending" {
            return Ok(status.to_owned());
        }
        let (status, record) = run(db, item["runId"].as_str().unwrap_or_default())?;
        // A steering restart gives the run a new root; the old attempt's card cannot be answered.
        let gone = ended(&status) || record["rootNodeId"] != item["nodeId"];
        let late = started.elapsed() >= timeout;
        if gone || late {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let item = card(&tx, thread, id)?.ok_or("The secret request is gone")?;
            let answered = item["secretStatus"].as_str().filter(|s| *s != "pending").map(str::to_owned);
            close(&tx, item, "cancelled", &now())?;
            tx.commit()?;
            publish_projection(thread);
            return Ok(answered.unwrap_or_else(|| {
                if gone { "cancelled" } else { "timed_out" }.to_owned()
            }));
        }
        std::thread::sleep(POLL);
    }
}

/// The `request_secret` tool.
pub(crate) fn request(dir: &Path, principal: &McpPrincipal, args: &Value) -> Outcome<Value> {
    if !principal.scopes.iter().any(|s| s == "orchestration:operate") {
        return Err(("capability_denied", crate::mcp_server::READ_ONLY_ATTACHMENT.into()));
    }
    let thread = principal.thread_id.as_deref().ok_or_else(|| {
        ("thread_credential_required", "request_secret needs an agent running inside T3 Code.".to_owned())
    })?;
    let ask = arguments(args)?;
    sweep(dir);
    let mut db = open(dir).map_err(broken)?;
    // A secret the user already pasted needs no card.
    if let Some(value) = &ask.value {
        caller(&db, &principal.session_id, thread).map_err(|(code, message)| {
            (code, if code == "parent_not_active" { NO_RUN.into() } else { message })
        })?;
        let name = name(dir, thread, &format!("pasted\0{}\0{}", principal.session_id, ask.key))
            .map_err(broken)?;
        let _held = lock();
        return Ok(json!({"status":"saved","file":file(dir, &name, value)?}));
    }
    let item = open_card(&mut db, &principal.session_id, thread, &ask)?;
    let status = wait(&mut db, thread, &item, ask.timeout).map_err(broken)?;
    let note = match status.as_str() {
        "saved" => None,
        "declined" => Some("The user declined. Don't ask for it in chat or another way; say what's blocked and go on without it."),
        "cancelled" => Some("The card closed with the run. Ask again with a new clientRequestId only if the secret is still needed."),
        _ => Some("No answer in time. Don't ask in chat; ask again with a new clientRequestId only if it is still needed."),
    };
    if let Some(note) = note {
        return Ok(json!({"status":status,"note":note}));
    }
    let item_id = item["id"].as_str().unwrap_or_default();
    let _held = lock();
    if item["delivery"] != "file" {
        let name = name(dir, thread, item_id).map_err(broken)?;
        if !stored(dir, &name).exists() {
            return Err(broken("The user saved the secret, but it could not be read. Ask again with a new clientRequestId."));
        }
        return Ok(json!({"status":"saved","secretRef":format!("secret-ref:{name}")}));
    }
    if !item["fields"].is_array() {
        return Ok(json!({"status":"saved","file":deliver(dir, thread, item_id, None)?}));
    }
    let mut files = serde_json::Map::new();
    for field in fields(&item).into_iter().flatten() {
        files.insert(field.to_owned(), deliver(dir, thread, item_id, Some(field))?.into());
    }
    Ok(json!({"status":"saved","files":files}))
}
