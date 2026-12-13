//! Node's `ThreadHandoff.start` and `HandoffGit.pack`: moves a thread to a linked environment with
//! its conversation and git work. This copy takes no turns while moving and only reads once moved;
//! a failed move releases it. A move accepted mid-turn waits for the turn to end.
use super::*;
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex, PoisonError};

const DEFAULT_CONTINUATION: &str = "This thread was just moved here from another machine, with its conversation and its uncommitted work. Continue where it left off.";
const CONVERSATION_ONLY: &str =
    "This thread was moved here with its conversation. Continue where it left off.";
const SUBAGENTS_STILL_WORK: &str = "Background subagents are still working in this thread. Move it once they finish, or stop them.";
const MAX_BUNDLE_BYTES: u64 = 50 * 1024 * 1024;

type Answer<T> = std::result::Result<T, Value>;

fn refused(message: impl Into<String>) -> Value {
    handoff_error("refused", message)
}

fn failed(message: impl std::fmt::Display) -> Value {
    handoff_error("failed", message.to_string())
}

fn not_found() -> Value {
    handoff_error("not_found", "The thread was not found.")
}

struct Packed {
    bundle: Vec<u8>,
    branch: Option<String>,
    tip: String,
    snapshot: String,
}

/// The output of one Git step; `index` builds in a private index under the server's identity.
fn output(
    cwd: &Path,
    index: Option<&Path>,
    args: &[&str],
) -> std::result::Result<std::process::Output, String> {
    let mut command = crate::provider_jobs::checkpoint::git(cwd);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
        for role in ["AUTHOR", "COMMITTER"] {
            command.env(format!("GIT_{role}_NAME"), "T3 Code").env(
                format!("GIT_{role}_EMAIL"),
                "t3code@users.noreply.github.com",
            );
        }
    }
    command
        .args(args)
        .output()
        .map_err(|_| format!("git {} failed.", args[0]))
}

fn step(cwd: &Path, index: Option<&Path>, args: &[&str]) -> std::result::Result<String, String> {
    let done = output(cwd, index, args)?;
    if !done.status.success() {
        // The caller sees only the step; git's own reason goes to the log.
        eprintln!(
            "handoff-git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&done.stderr)
        );
        return Err(format!("git {} failed.", args[0]));
    }
    Ok(String::from_utf8_lossy(&done.stdout).trim().to_owned())
}

pub(super) fn require_portable(cwd: &Path, tree: &str) -> std::result::Result<(), String> {
    if step(
        cwd,
        None,
        &["ls-tree", "-r", "--format=%(objectmode)", tree],
    )?
    .lines()
    .any(|mode| mode == "160000")
    {
        return Err("Thread moves do not support repositories with Git submodules.".into());
    }
    let pointer = [
        "grep",
        "--quiet",
        "--all-match",
        "--extended-regexp",
        "-e",
        "^version https://(git-lfs[.]github[.]com|hawser[.]github[.]com)/spec/v1$",
        "-e",
        "^oid sha256:[0-9a-f]{64}$",
        "-e",
        "^size [0-9]+$",
        tree,
        "--",
    ];
    match output(cwd, None, &pointer)?.status.code() {
        Some(1) => Ok(()),
        Some(0) => Err("Thread moves do not support repositories with Git LFS files.".into()),
        _ => Err("The checkout could not be checked for Git LFS files.".into()),
    }
}

/// The branch tip and the working tree on top of it, as a bundle of what `origin` lacks.
/// `None` for a directory with no commit, which moves with its conversation only.
fn pack(cwd: &Path, handoff: &str) -> std::result::Result<Option<Packed>, String> {
    if !output(cwd, None, &["rev-parse", "--verify", "HEAD"])?
        .status
        .success()
    {
        return Ok(None);
    }
    let tip = step(cwd, None, &["rev-parse", "HEAD"])?;
    require_portable(cwd, &tip)?;
    let head = output(cwd, None, &["symbolic-ref", "--quiet", "HEAD"])?;
    let branch = head.status.success().then(|| {
        let name = String::from_utf8_lossy(&head.stdout).trim().to_owned();
        name.strip_prefix("refs/heads/")
            .map(str::to_owned)
            .unwrap_or(name)
    });
    let git_dir = step(
        cwd,
        None,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    )?;
    let index = Path::new(&git_dir).join(format!("t3-handoff-index-{handoff}"));
    // A private index, so the user's staging is untouched. Ignored files stay behind.
    let snapshot = (|| {
        step(cwd, Some(&index), &["read-tree", "HEAD"])?;
        step(cwd, Some(&index), &["add", "--all", "--", ":/"])?;
        let tree = step(cwd, Some(&index), &["write-tree"])?;
        require_portable(cwd, &tree)?;
        let message = format!("T3 Code handoff {handoff}");
        step(
            cwd,
            Some(&index),
            &["commit-tree", &tree, "-p", &tip, "-m", &message],
        )
    })();
    let _ = fs::remove_file(&index);
    let _ = fs::remove_file(index.with_extension("lock"));
    let snapshot = snapshot?;
    let reference = format!("refs/t3code/handoff/{handoff}/snapshot");
    step(cwd, None, &["update-ref", &reference, &snapshot])?;
    let out = std::env::temp_dir().join(format!("t3-handoff-{handoff}.bundle"));
    let written = step(
        cwd,
        None,
        &[
            "bundle",
            "create",
            &out.to_string_lossy(),
            &reference,
            "--not",
            "--remotes=origin",
        ],
    );
    let _ = step(cwd, None, &["update-ref", "-d", &reference]);
    let bundle = written.and_then(|_| {
        let bytes = fs::metadata(&out)
            .map_err(|_| "The bundle was not written.".to_owned())?
            .len();
        if bytes > MAX_BUNDLE_BYTES {
            return Err(format!(
                "The unpushed work is {} MiB, over the 50 MiB a handoff carries. Push the branch, then hand off again.",
                bytes.div_ceil(1024 * 1024)
            ));
        }
        fs::read(&out).map_err(|_| "The bundle could not be read.".to_owned())
    });
    let _ = fs::remove_file(&out);
    Ok(Some(Packed {
        bundle: bundle?,
        branch,
        tip,
        snapshot,
    }))
}

/// Sends the bundle there through its signed upload route.
fn upload(dir: &Path, thread: &Value, environment: &str, packed: &Packed) -> Answer<Value> {
    let name = format!("{}.bundle", packed.snapshot.get(..12).unwrap_or_default());
    let prepared = ask(
        dir,
        thread,
        environment,
        "t3_attachment_prepare_upload",
        json!({"upload":{"type":"file","name":name,"mimeType":"application/x-git-bundle",
            "sizeBytes":packed.bundle.len()}}),
    )
    .map_err(|(_, message)| failed(message))?;
    let stopped = || failed("The linked environment stopped answering mid-upload.");
    let origin = crate::environment_cli::peer_origin(dir, environment).ok_or_else(stopped)?;
    let url = format!(
        "{origin}{}",
        prepared["relativeUrl"].as_str().unwrap_or_default()
    );
    let (status, detail) = match ureq::post(&url)
        .timeout(Duration::from_secs(600))
        .set("Content-Type", "application/x-git-bundle")
        .send_bytes(&packed.bundle)
    {
        Ok(response) if response.status() == 204 => return Ok(prepared["attachmentId"].clone()),
        Ok(response) => (
            response.status(),
            response.into_string().unwrap_or_default(),
        ),
        Err(ureq::Error::Status(status, response)) => {
            (status, response.into_string().unwrap_or_default())
        }
        Err(_) => return Err(stopped()),
    };
    // The route answers a refusal with its reason as text.
    let detail: String = detail.trim().chars().take(300).collect();
    let detail = if detail.is_empty() {
        ".".to_owned()
    } else {
        format!(": {detail}")
    };
    Err(failed(format!(
        "The linked environment refused the upload (HTTP {status}){detail}"
    )))
}

/// The conversation as the thread there will see it: the newest 4 MiB of it.
fn conversation(db: &Connection, thread: &str) -> Result<Vec<Value>> {
    let mut read = db.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_messages
         WHERE thread_id=?1 AND role IN ('user','assistant')
         ORDER BY json_extract(payload_json,'$.createdAt') DESC,rowid DESC LIMIT 2000",
    )?;
    let rows = read.query_map([thread], |row| row.get::<_, String>(0))?;
    let (mut messages, mut bytes) = (Vec::new(), 0);
    for raw in rows {
        let message: Value = serde_json::from_str(&raw?)?;
        let text = message["text"].as_str().unwrap_or_default();
        if message["streaming"] == true
            || !message["notification"].is_null()
            || !message["delegatedCompletion"].is_null()
            || text.trim().is_empty()
        {
            continue;
        }
        let imported = json!({"role":message["role"],
            "text":&text[..crate::mcp_server::text_boundary(text, 200_000, false).0],
            "createdAt":message["createdAt"]});
        bytes += imported.to_string().len() + 1;
        if bytes > 4 * 1024 * 1024 {
            break;
        }
        messages.push(imported);
    }
    messages.reverse();
    Ok(messages)
}

/// The thread's mode there: its own, lowered to the most its link allows.
fn mode_within_link(db: &Connection, environment: &str, mode: &str) -> String {
    let access: Option<String> = db
        .query_row(
            "SELECT access FROM peer_environment_links WHERE environment_id=?1",
            [environment],
            |row| row.get(0),
        )
        .ok();
    let rank = |mode: &str| crate::provider_jobs::rank(mode).ok();
    match access {
        Some(access) if access != "read-only" && rank(mode) > rank(&access) => access,
        _ => mode.to_owned(),
    }
}

/// Node's `thread.handoff.update`: moves the thread between states, accepting `accept` with it.
fn set_handoff(
    dir: &Path,
    id: &str,
    expected: Option<&str>,
    next: Option<Value>,
    accept: Option<&str>,
) -> Answer<()> {
    let broken = |e: Box<dyn std::error::Error + Send + Sync>| refused(e.to_string());
    let mut db = open(dir).map_err(broken)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| broken(e.into()))?;
    let mut thread = thread_payload(&tx, id)
        .map_err(broken)?
        .ok_or_else(not_found)?;
    if !thread["deletedAt"].is_null() {
        return Err(refused(format!("Thread {id} is deleted.")));
    }
    let current = thread["handoff"]["state"].as_str();
    if current != expected {
        return Err(refused(match current {
            None => "This thread is not being moved.".to_owned(),
            Some(current) => format!(
                "This thread's move is {current}, not {}.",
                expected.unwrap_or("absent")
            ),
        }));
    }
    if next
        .as_ref()
        .is_some_and(|next| next["state"] == "departing")
    {
        let busy: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1
                 AND status IN ('preparing','starting','running','waiting','queued'))",
                [id],
                |row| row.get(0),
            )
            .map_err(|e| broken(e.into()))?;
        if busy {
            return Err(refused(
                "A thread moves only while no turn runs or waits on it.",
            ));
        }
    }
    let at = now();
    let mut write = || -> Result<()> {
        if let (Some(accept), Some(next)) = (accept, &next) {
            let (mut card, run) = pending_cards(&tx, id)?
                .into_iter()
                .find(|(card, _)| card["id"] == accept)
                .ok_or("This request to move the thread was already answered.")?;
            card["handoffStatus"] = "accepted".into();
            card["status"] = "completed".into();
            card["completedAt"] = at.clone().into();
            card["updatedAt"] = at.clone().into();
            card["acceptedEnvironmentId"] = next["environmentId"].clone();
            card["acceptedLabel"] = next["label"].clone();
            save_card(&tx, id, &run, &card, &at)?;
        }
        match &next {
            Some(next) => thread["handoff"] = next.clone(),
            None => {
                if let Some(fields) = thread.as_object_mut() {
                    fields.remove("handoff");
                }
            }
        }
        thread["updatedAt"] = at.clone().into();
        crate::provider_jobs::organize::save_thread(
            &tx,
            id,
            "thread.metadata-updated",
            &thread,
            &at,
        )?;
        Ok(())
    };
    write().map_err(broken)?;
    tx.commit().map_err(|e| broken(e.into()))?;
    publish_projection(id);
    Ok(())
}

fn read_thread(dir: &Path, id: &str) -> Answer<(Connection, Value)> {
    let db = open(dir).map_err(failed)?;
    let thread = thread_payload(&db, id)
        .map_err(failed)?
        .ok_or_else(not_found)?;
    Ok((db, thread))
}

/// Background subagents outlive their turn and still change the checkout a move would pack.
fn subagents_still_work(db: &Connection, id: &str) -> bool {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_subagents WHERE thread_id=?1
         AND json_extract(payload_json,'$.status') IN ('pending','running'))",
        [id],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

/// The project there with this thread's repository, or the one named.
fn remote_project(
    dir: &Path,
    db: &Connection,
    thread: &Value,
    environment: &str,
    requested: Option<&str>,
) -> Answer<String> {
    if let Some(requested) = requested {
        return Ok(requested.to_owned());
    }
    let found = inspect(dir, thread, repository(db, thread).as_deref(), environment)
        .map_err(|(_, message)| failed(message))?;
    match found["projectId"].as_str() {
        Some(project) => Ok(project.to_owned()),
        None => Err(handoff_error(
            "project_required",
            found["reason"].as_str().unwrap_or_default(),
        )),
    }
}

/// Packages, sends and imports. `uncertain` is set once the import may have landed.
fn send(
    dir: &Path,
    id: &str,
    thread: &Value,
    handoff: &Value,
    uncertain: &mut bool,
) -> Answer<Value> {
    let environment = handoff["environmentId"].as_str().unwrap_or_default();
    let handoff_id = handoff["handoffId"].as_str().unwrap_or_default();
    let db = open(dir).map_err(failed)?;
    let project = remote_project(dir, &db, thread, environment, handoff["projectId"].as_str())?;
    let cwd = thread["worktreePath"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            db.query_row(
                "SELECT workspace_root FROM projection_projects WHERE project_id=?1",
                [thread["projectId"].as_str()],
                |row| row.get(0),
            )
            .ok()
        });
    let packed = match &cwd {
        Some(cwd) => pack(Path::new(cwd), handoff_id).map_err(refused)?,
        None => None,
    };
    let attachment = match &packed {
        Some(packed) => Some(upload(dir, thread, environment, packed)?),
        None => None,
    };
    let here = crate::environment_id::load(&dir.join("environment-id")).unwrap_or_default();
    let prompt = handoff["continuationPrompt"]
        .as_str()
        .unwrap_or(if packed.is_some() {
            DEFAULT_CONTINUATION
        } else {
            CONVERSATION_ONLY
        });
    let mode = thread["runtimeMode"]
        .as_str()
        .unwrap_or("approval-required");
    let mut args = json!({
        "source":{"environmentId":here,"threadId":id,"handoffId":handoff_id},
        "projectId":project,
        "title":thread["title"],
        "modelSelection":thread["modelSelection"],
        "runtimeMode":mode_within_link(&db, environment, mode),
        "interactionMode":thread["interactionMode"],
        "messages":conversation(&db, id).map_err(|_| failed("The conversation could not be read."))?,
        "continuationPrompt":prompt,
    });
    if let (Some(packed), Some(attachment)) = (&packed, attachment) {
        args["bundle"] = json!({"attachmentId":attachment,"branch":packed.branch,
            "tip":packed.tip,"snapshot":packed.snapshot});
    }
    // Persist the fence before sending an import whose reply may be lost.
    if handoff["confirmingImport"] != true {
        let mut confirming = handoff.clone();
        confirming["confirmingImport"] = true.into();
        set_handoff(dir, id, Some("departing"), Some(confirming), None)?;
    }
    let import = || ask(dir, thread, environment, "t3_thread_import", args.clone());
    match import() {
        Ok(imported) => Ok(imported),
        Err((code, message)) if code != "orchestration_error" => Err(failed(message)),
        Err((_, message)) => {
            *uncertain = true;
            import().map_err(|_| failed(message))
        }
    }
}

/// A turn ending mid-move, or the startup sweep, would otherwise pack and send a second time.
static DEPARTING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

fn departing() -> std::sync::MutexGuard<'static, HashSet<String>> {
    DEPARTING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The move itself, from `departing`. `None` while another caller is sending it.
fn depart(dir: &Path, id: &str) -> Answer<Option<Value>> {
    let (_, thread) = read_thread(dir, id)?;
    let handoff = thread["handoff"].clone();
    if handoff["state"] != "departing" {
        return Ok(Some(handoff).filter(|handoff| !handoff.is_null()));
    }
    let handoff_id = handoff["handoffId"].as_str().unwrap_or_default().to_owned();
    if !departing().insert(handoff_id.clone()) {
        return Ok(None);
    }
    let mut uncertain = handoff["confirmingImport"] == true;
    let sent = send(dir, id, &thread, &handoff, &mut uncertain);
    let mut next = json!({"handoffId":handoff_id,"environmentId":handoff["environmentId"],
        "label":handoff["label"]});
    let done = match sent {
        Ok(imported) => {
            next["state"] = "departed".into();
            next["threadId"] = imported["threadId"].clone();
            set_handoff(dir, id, Some("departing"), Some(next.clone()), None).map(|()| Some(next))
        }
        Err(error) if uncertain => Err(error),
        Err(error) => {
            next["state"] = "failed".into();
            next["lastError"] = error["message"].clone();
            set_handoff(dir, id, Some("departing"), Some(next), None).and(Err(error))
        }
    };
    departing().remove(&handoff_id);
    done
}

/// Node's `threadHandoff.start`, for the thread's user.
pub(crate) fn start(dir: &Path, payload: &Value) -> Option<Answer<Value>> {
    let text = |key: &str| {
        payload[key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let optional = |key: &str| match payload.get(key) {
        None => Some(None),
        Some(_) => text(key).map(Some),
    };
    let (id, environment) = (text("threadId")?, text("environmentId")?);
    let (project, card) = (optional("projectId")?, optional("turnItemId")?);
    let run = || -> Answer<Value> {
        let (db, thread) = read_thread(dir, id)?;
        if !thread["archivedAt"].is_null() {
            return Err(refused("Unarchive the thread to move it."));
        }
        if fenced(&thread) {
            return Err(refused(STILL_FENCED));
        }
        let current = thread["handoff"]["state"].as_str();
        if let Some(state @ ("pending" | "departing" | "departed")) = current {
            return Err(refused(format!("This thread's move is already {state}.")));
        }
        let request = match card {
            None => None,
            Some(card) => Some(
                pending_cards(&db, id)
                    .map_err(failed)?
                    .into_iter()
                    .map(|(card, _)| card)
                    .find(|request| request["id"] == card)
                    .ok_or_else(|| {
                        refused("This request to move the thread was already answered.")
                    })?,
            ),
        };
        let label: String = crate::environment_cli::enabled(dir)
            .then(|| {
                db.query_row(
                    "SELECT label FROM peer_environment_links WHERE environment_id=?1",
                    [environment],
                    |row| row.get(0),
                )
                .ok()
            })
            .flatten()
            .ok_or_else(|| refused("That environment is not linked."))?;
        // The project the agent named holds only for the machine it suggested.
        let hint = project.or_else(|| {
            request
                .as_ref()
                .filter(|request| request["environmentId"] == environment)
                .and_then(|request| request["projectId"].as_str())
        });
        // Resolved once and kept, so a restart mid-move lands in the same project.
        let project = remote_project(dir, &db, &thread, environment, hint)?;
        let busy: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1
                 AND status IN ('preparing','starting','running','waiting','queued'))",
                [id],
                |row| row.get(0),
            )
            .map_err(failed)?;
        let mut next = json!({"handoffId":crate::provider_jobs::id().replace('-', ""),
            "environmentId":environment,"label":label,"projectId":project});
        if let Some(prompt) = request
            .as_ref()
            .and_then(|request| request["continuationPrompt"].as_str())
        {
            next["continuationPrompt"] = prompt.into();
        }
        if busy {
            // The agent that asked is still in its turn; anything else the user stops first.
            let Some(card) = card else {
                return Err(refused(
                    "The thread is running a turn. Stop it, then move it.",
                ));
            };
            next["state"] = "pending".into();
            next["acceptedAt"] = now().into();
            set_handoff(dir, id, current, Some(next), Some(card))?;
            // The turn may have ended while the other machine was asked about its projects.
            settle(dir, id);
            let (_, settled) = read_thread(dir, id)?;
            return match &settled["handoff"] {
                Value::Null => Err(refused(
                    "A message sent in the meantime keeps this thread here.",
                )),
                handoff => Ok(handoff.clone()),
            };
        }
        if subagents_still_work(&db, id) {
            return Err(refused(SUBAGENTS_STILL_WORK));
        }
        next["state"] = "departing".into();
        set_handoff(dir, id, current, Some(next.clone()), card)?;
        if card.is_none() {
            let close = || -> Result<()> {
                let mut db = open(dir)?;
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                close_requests(&tx, id, &now())?;
                tx.commit()?;
                publish_projection(id);
                Ok(())
            };
            if let Err(error) = close() {
                eprintln!("Closing a thread's move requests failed: {error}");
            }
        }
        Ok(depart(dir, id)?.unwrap_or(next))
    };
    Some(run())
}

/// A pending move whose turn ended departs; one a restart cut short is finished.
fn settle(dir: &Path, id: &str) {
    let run = || -> Answer<()> {
        let (db, thread) = read_thread(dir, id)?;
        let handoff = thread["handoff"].clone();
        if handoff["state"] == "pending" {
            let mut read = db
                .prepare(
                    "SELECT status,json_extract(payload_json,'$.requestedAt')
                     FROM orchestration_v2_projection_runs WHERE thread_id=?1 ORDER BY ordinal",
                )
                .map_err(failed)?;
            let runs: Vec<(String, Option<String>)> = read
                .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))
                .and_then(|rows| rows.collect())
                .map_err(failed)?;
            let is = |wanted: &[&str]| {
                runs.iter()
                    .any(|(status, _)| wanted.contains(&status.as_str()))
            };
            if is(&["preparing", "starting", "running", "waiting"]) {
                return Ok(());
            }
            // Someone wrote after the user accepted: new instructions win.
            let asked = handoff["acceptedAt"]
                .as_str()
                .or_else(|| runs.last().and_then(|(_, at)| at.as_deref()));
            let written: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_messages
                     WHERE thread_id=?1 AND role='user'
                       AND julianday(json_extract(payload_json,'$.createdAt'))>julianday(?2))",
                    params![id, asked],
                    |row| row.get(0),
                )
                .map_err(failed)?;
            if written || is(&["queued"]) {
                return set_handoff(dir, id, Some("pending"), None, None);
            }
            let mut next = handoff.clone();
            let Some(fields) = next.as_object_mut() else {
                return Ok(());
            };
            fields.remove("acceptedAt");
            if subagents_still_work(&db, id) {
                fields.remove("projectId");
                fields.remove("continuationPrompt");
                next["state"] = "failed".into();
                next["lastError"] = SUBAGENTS_STILL_WORK.into();
                return set_handoff(dir, id, Some("pending"), Some(next), None);
            }
            next["state"] = "departing".into();
            set_handoff(dir, id, Some("pending"), Some(next), None)?;
        }
        depart(dir, id).map(|_| ())
    };
    if let Err(error) = run() {
        eprintln!("Moving thread {id} failed: {}", error["message"]);
    }
}

/// The threads whose move waits for its turn, or was cut short before it settled.
fn unsettled(dir: &Path, restart: bool, retry: bool) -> Result<Vec<String>> {
    let db = open(dir)?;
    let mut read = db.prepare(
        "SELECT thread_id FROM orchestration_v2_projection_threads
         WHERE json_extract(payload_json,'$.handoff.state')='pending'
            OR (json_extract(payload_json,'$.handoff.state')='departing'
                AND (?1 OR (?2 AND json_extract(payload_json,'$.handoff.confirmingImport') IS 1)))",
    )?;
    let ids = read
        .query_map(params![restart, retry], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

/// Runs moves whose turn ended, and settles any a restart cut short. An import whose reply was
/// lost is asked again every 30 seconds.
pub(crate) async fn run(dir: PathBuf) {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut count = 0_u64;
    loop {
        tick.tick().await;
        let dir = dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            match unsettled(&dir, count == 0, count.is_multiple_of(15)) {
                Ok(ids) => ids.iter().for_each(|id| settle(&dir, id)),
                Err(error) => eprintln!("Reading moving threads failed: {error}"),
            }
        })
        .await;
        count += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The thread there counts text in UTF-16 units, as Node does.
    #[test]
    fn a_long_message_is_cut_to_the_units_the_import_accepts() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT,role TEXT,payload_json TEXT)",
        )
        .unwrap();
        // The odd first unit puts the limit inside a two-unit character.
        let text = format!("a{}", "😀".repeat(100_000));
        db.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES('t','assistant',?1)",
            [json!({"role":"assistant","text":text,"createdAt":"2026-01-01T00:00:00Z"}).to_string()],
        )
        .unwrap();
        let sent = conversation(&db, "t").unwrap();
        let sent = sent[0]["text"].as_str().unwrap();
        assert_eq!(sent.encode_utf16().count(), 199_999);
        assert!(text.starts_with(sent));
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        step(dir, None, args).unwrap()
    }

    fn checkout() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "--quiet", "--initial-branch=work"]);
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.invalid"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            git(dir, &["config", key, value]);
        }
        fs::write(dir.join(".gitignore"), "secret\n").unwrap();
        git(dir, &["add", ".gitignore"]);
        git(dir, &["commit", "--quiet", "-m", "initial"]);
        tmp
    }

    #[test]
    fn a_move_carries_uncommitted_work_without_touching_the_checkout() {
        let tmp = checkout();
        let dir = tmp.path();
        fs::write(dir.join("note"), "unfinished").unwrap();
        fs::write(dir.join("secret"), "stays").unwrap();
        let before = git(dir, &["status", "--porcelain"]);
        let packed = pack(dir, "abc").unwrap().unwrap();
        assert_eq!(packed.branch.as_deref(), Some("work"));
        assert_eq!(packed.tip, git(dir, &["rev-parse", "HEAD"]));
        assert!(!packed.bundle.is_empty());
        let files = git(dir, &["ls-tree", "--name-only", &packed.snapshot]);
        assert_eq!(files.lines().collect::<Vec<_>>(), [".gitignore", "note"]);
        assert_eq!(git(dir, &["status", "--porcelain"]), before);
        assert_eq!(git(dir, &["for-each-ref", "refs/t3code"]), "");
        assert!(!dir.join(".git/t3-handoff-index-abc").exists());
    }

    #[test]
    fn a_moved_checkout_arrives_with_its_uncommitted_work_and_leaves_nothing_on_failure() {
        use super::super::arrival::{Bundle, apply};
        let tmp = checkout();
        let source = tmp.path();
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--quiet", "--bare"]);
        git(source, &["remote", "add", "origin", &remote.path().to_string_lossy()]);
        git(source, &["push", "--quiet", "origin", "work"]);
        // The other machine has what `origin` has, and nothing else.
        let elsewhere = tempfile::tempdir().unwrap();
        let target = elsewhere.path().join("repo");
        git(elsewhere.path(), &["clone", "--quiet", &remote.path().to_string_lossy(), "repo"]);
        git(&target, &["config", "core.autocrlf", "false"]);
        git(&target, &["checkout", "--quiet", "-b", "other"]);
        fs::write(source.join("committed"), "unpushed").unwrap();
        git(source, &["add", "committed"]);
        git(source, &["commit", "--quiet", "-m", "unpushed"]);
        fs::write(source.join("note"), "unfinished").unwrap();
        let packed = pack(source, "abc").unwrap().unwrap();
        let file = elsewhere.path().join("work.bundle");
        fs::write(&file, &packed.bundle).unwrap();
        let worktrees = elsewhere.path().join("worktrees");
        let bundle = |snapshot| Bundle {
            attachment: "",
            branch: Some("work"),
            tip: &packed.tip,
            snapshot,
        };
        let heads = || git(&target, &["for-each-ref", "--format=%(refname) %(objectname)"]);
        let before = heads();

        let refused = apply(&target, &worktrees, "abc", &file, &bundle(packed.tip.as_str()));
        assert_eq!(
            refused.err().unwrap(),
            "The bundle does not hold the snapshot it was sent with."
        );
        assert_eq!(heads(), before);

        // Not kept: the checkout and the branch move are taken back.
        let applied = apply(&target, &worktrees, "abc", &file, &bundle(&packed.snapshot)).unwrap();
        let checkout = PathBuf::from(&applied.worktree);
        assert_eq!(applied.branch.as_deref(), Some("work"));
        assert_eq!(fs::read_to_string(checkout.join("note")).unwrap(), "unfinished");
        drop(applied);
        assert!(!checkout.exists());
        assert_eq!(heads(), before);

        let applied = apply(&target, &worktrees, "abc", &file, &bundle(&packed.snapshot)).unwrap();
        applied.keep();
        assert_eq!(checkout, worktrees.join("repo").join("work"));
        assert_eq!(git(&checkout, &["rev-parse", "HEAD"]), packed.tip);
        assert_eq!(git(&checkout, &["status", "--porcelain"]), "?? note");
        assert_eq!(
            fs::read_to_string(checkout.join("committed")).unwrap(),
            "unpushed"
        );
    }

    #[test]
    fn a_move_leaves_git_out_of_a_plain_directory_and_refuses_lfs_files() {
        let plain = tempfile::tempdir().unwrap();
        assert!(pack(plain.path(), "abc").unwrap().is_none());
        let tmp = checkout();
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 3\n",
            "a".repeat(64)
        );
        fs::write(tmp.path().join("large"), pointer).unwrap();
        assert_eq!(
            pack(tmp.path(), "abc").err().unwrap(),
            "Thread moves do not support repositories with Git LFS files."
        );
    }

    #[test]
    fn a_message_sent_after_accepting_keeps_the_thread_here() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let mut db = open(dir).unwrap();
        let tx = db.transaction().unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5"});
        projection::create_thread(
            &tx,
            "local",
            "project",
            "Thread",
            &selection,
            "codex",
            "approval-required",
            "default",
            "web",
            None,
            None,
            None,
            None,
            &now(),
        )
        .unwrap();
        tx.commit().unwrap();
        let pending = json!({"state":"pending","handoffId":"h","environmentId":"there",
            "label":"There","acceptedAt":"2026-01-02T03:00:00.000Z"});
        set_handoff(dir, "local", None, Some(pending.clone()), None).unwrap();
        assert_eq!(
            set_handoff(dir, "local", None, Some(pending), None).unwrap_err()["message"],
            "This thread's move is pending, not absent."
        );
        db.execute(
            "INSERT INTO orchestration_v2_projection_messages
             (message_id,thread_id,role,streaming,created_at,updated_at,payload_json,search_text)
             VALUES ('m','local','user',0,?1,?1,?2,'wait')",
            params![
                "2026-01-02T03:00:00.001Z",
                json!({"role":"user","text":"wait","createdAt":"2026-01-02T03:00:00.001Z"})
                    .to_string()
            ],
        )
        .unwrap();
        settle(dir, "local");
        let (_, thread) = read_thread(dir, "local").unwrap();
        assert!(thread.get("handoff").is_none());
    }
}
