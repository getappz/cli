use super::*;
use std::collections::HashMap;
use std::process::Command;
use std::sync::{LazyLock, Mutex, PoisonError};

pub(super) fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    command
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    run_allowing(command, &[])
}

/// Runs Git, also accepting the exit codes in `allowed` (such as `add --ignore-errors`'s 1).
fn run_allowing(command: &mut Command, allowed: &[i32]) -> Result<Vec<u8>> {
    let output = command.output()?;
    if !output.status.success() && !output.status.code().is_some_and(|code| allowed.contains(&code)) {
        let detail = failure_detail(&String::from_utf8_lossy(&output.stderr));
        return Err(format!("Git checkpoint operation failed: {detail}").into());
    }
    Ok(output.stdout)
}

/// Git's errors without its warnings and hints, which can fill the whole message (one line ending
/// warning per file) and hide the error.
fn failure_detail(stderr: &str) -> String {
    let errors = stderr
        .lines()
        .filter(|line| !line.starts_with("warning:") && !line.starts_with("hint:"))
        .collect::<Vec<_>>()
        .join("\n");
    let detail = if errors.trim().is_empty() { stderr } else { &errors };
    detail.trim().chars().take(500).collect()
}

pub(super) fn root(cwd: &Path) -> Result<Option<PathBuf>> {
    let output = match git(cwd).args(["rev-parse", "--show-toplevel"]).output() {
        Ok(output) if output.status.success() => output,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let root = fs::canonicalize(String::from_utf8(output.stdout)?.trim())?;
    Ok((fs::canonicalize(cwd)? == root).then_some(root))
}

fn snapshot(root: &Path) -> Result<String> {
    let temp = tempfile::tempdir()?;
    let index = temp.path().join("index");
    let original = String::from_utf8(run(git(root).args(["rev-parse", "--git-path", "index"]))?)?;
    let original = root.join(original.trim());
    if original.is_file() {
        fs::copy(original, &index)?;
    }
    let private_git = || {
        let mut command = git(root);
        command.env("GIT_INDEX_FILE", &index);
        command
    };
    let stage = |exclusions: &[String], ignore_errors: bool| {
        let mut command = private_git();
        // safecrlf=true refuses LF files under CRLF conversion; capture them as Git's default does.
        command.args(["-c", "core.splitIndex=false", "-c", "core.safecrlf=false"]);
        if cfg!(windows) {
            command.args(["-c", "core.longpaths=true"]);
        }
        command.arg("add");
        // Unreadable files keep their indexed version and unreadable new files are left out.
        if ignore_errors {
            command.arg("--ignore-errors");
        }
        command.args(["-A", "--", "."]).args(exclusions);
        run_allowing(&mut command, if ignore_errors { &[1] } else { &[] })
    };
    if let Err(error) = stage(&[], false) {
        // Git cannot stage a nested repository with no commit; like Node, leave those out.
        let exclusions = uncommitted_nested_repositories(root, &private_git).ok_or(error)?;
        stage(&exclusions, true)?;
    }
    let tree = String::from_utf8(run(private_git().arg("write-tree"))?)?;
    Ok(tree.trim().to_owned())
}

/// Exclusion pathspecs for untracked folders that are repositories without a commit, or None when
/// there are too many candidates to check (Node's limit), so the original error stands.
fn uncommitted_nested_repositories(
    root: &Path,
    private_git: &dyn Fn() -> Command,
) -> Option<Vec<String>> {
    const MAX_CANDIDATES: usize = 64;
    let untracked = run(private_git().args(["ls-files", "--others", "--exclude-standard", "-z", "--", "."])).ok()?;
    let untracked = String::from_utf8_lossy(&untracked);
    let candidates: Vec<&str> = untracked.split('\0').filter(|entry| entry.ends_with('/')).collect();
    if candidates.len() > MAX_CANDIDATES {
        return None;
    }
    Some(
        candidates
            .into_iter()
            .filter(|entry| {
                let nested = root.join(entry);
                nested.join(".git").exists()
                    && !git(&nested)
                        .args(["rev-parse", "--verify", "HEAD"])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .is_ok_and(|status| status.success())
            })
            .map(|entry| format!(":(exclude,literal){entry}"))
            .collect(),
    )
}

fn retain(root: &Path, name: &str, tree: &str) -> Result<()> {
    run(git(root).args(["update-ref", name, tree]))?;
    Ok(())
}

fn prepare_restore(root: &Path, reference: &str) -> Result<Option<tempfile::TempDir>> {
    let target = String::from_utf8(run(git(root).args([
        "rev-parse",
        "--verify",
        &format!("{reference}^{{tree}}"),
    ]))?)?;
    let current = snapshot(root)?;
    let target = target.trim();
    if current == target {
        return Ok(None);
    }
    // Keep a recoverable copy even if Git or the server stops during application.
    let backup = format!("refs/t3/orchestration-v2/restore-backups/{}", id());
    retain(root, &backup, &current)?;
    let temp = tempfile::tempdir()?;
    let diff = temp.path().join("restore.patch");
    let output = format!("--output={}", diff.display());
    run(git(root).args([
        "diff",
        "--binary",
        "--full-index",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        &output,
        &current,
        target,
        "--",
    ]))?;
    let files = run(git(root).args(["diff", "--raw", "--no-renames", &current, target, "--"]))?;
    if String::from_utf8_lossy(&files).lines().any(|line| {
        line.split_ascii_whitespace()
            .take(2)
            .any(|mode| mode.trim_start_matches(':') == "160000")
    }) {
        return Err("Restoring a submodule checkout requires the Node backend.".into());
    }
    run(git(root).args(["apply", "--check", "--"]).arg(&diff))?;
    Ok(Some(temp))
}

fn require_isolated_worktree(tx: &Transaction, thread: &str, root: &Path) -> Result<()> {
    let git_dir = run(git(root).args(["rev-parse", "--absolute-git-dir"]))?;
    let common_dir =
        run(git(root).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
    let shared = || "File restore requires an isolated worktree. Rewind without restoring files if the workspace is shared.";
    if git_dir == common_dir {
        return Err(shared().into());
    }
    let mut query = tx.prepare(
        "SELECT coalesce(json_extract(t.payload_json,'$.worktreePath'),p.workspace_root)
         FROM orchestration_v2_projection_threads t JOIN projection_projects p ON p.project_id=t.project_id
         WHERE t.thread_id<>?1 AND t.deleted_at IS NULL AND p.deleted_at IS NULL",
    )?;
    let paths = query.query_map([thread], |row| row.get::<_, String>(0))?;
    for other in paths {
        let other = PathBuf::from(other?);
        match fs::canonicalize(&other) {
            Ok(other) if root.starts_with(&other) || other.starts_with(root) => {
                return Err(shared().into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

type FolderLocks = Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>;

fn folder_lock(root: &Path) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<FolderLocks> = LazyLock::new(Default::default);
    let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    if locks.len() > 128 {
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    locks.entry(root.to_owned()).or_default().clone()
}

pub(super) struct Capture {
    root: PathBuf,
    reference: String,
}

/// Node's checkpoint ref name for a scope's ordinal.
pub(super) fn scope_ref(scope: &str, ordinal: i64) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::Digest;
    let key = format!("{:x}", sha2::Sha256::digest(scope.as_bytes()));
    format!("refs/t3/orchestration-v2/checkpoints/{}/ordinal/{ordinal}", URL_SAFE_NO_PAD.encode(&key[..32]))
}

fn commit(root: &Path, tree: &str) -> Result<String> {
    let commit = String::from_utf8(run(git(root).args([
        "-c",
        "user.name=Appz Studio",
        "-c",
        "user.email=checkpoint@t3.local",
        "-c",
        "commit.gpgsign=false",
        "commit-tree",
        tree,
        "-m",
        "Appz Studio checkpoint",
    ]))?)?;
    Ok(commit.trim().to_owned())
}

// The provider turn waits on the baseline, so a folder too slow for this starts without one.
const BASELINE_CAPTURE_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// Node's captureBaseline: the folder as it was before the thread's first turn, which a diff from
/// turn 0 reads. Later turns start from the previous turn's checkpoint.
pub(super) fn capture_baseline(dir: &Path, rid: &str) -> Result<()> {
    let db = open(dir)?;
    // Side chats share the parent's worktree; a snapshot would capture the parent's edits.
    let first: Option<(String, String)> = db.query_row(
        "SELECT j.thread_id,coalesce(json_extract(t.payload_json,'$.worktreePath'),p.workspace_root)
         FROM native_provider_jobs j JOIN orchestration_v2_projection_threads t ON t.thread_id=j.thread_id
         JOIN projection_projects p ON p.project_id=j.project_id
         JOIN orchestration_v2_projection_runs r ON r.run_id=j.run_id
         WHERE j.run_id=?1 AND r.ordinal=1
           AND coalesce(json_extract(t.payload_json,'$.lineage.sideChat'),0)=0",
        [rid], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
    let Some((thread, workspace)) = first else {
        return Ok(());
    };
    let Some(root) = root(Path::new(&workspace))? else {
        return Ok(());
    };
    let reference = scope_ref(&format!("rust-checkpoint-scope:{thread}"), 0);
    // A requeued run keeps the snapshot taken before it first started.
    if git(&root).args(["rev-parse", "--verify", "--quiet", &reference]).output()?.status.success() {
        return Ok(());
    }
    let lock = folder_lock(&root);
    let (sender, receiver) = std::sync::mpsc::channel();
    let folder = root.clone();
    std::thread::spawn(move || {
        let _held = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = sender.send(None);
        let _ = sender.send(Some(snapshot(&folder)));
    });
    // Waiting for the folder's lock does not spend the budget.
    receiver.recv()?;
    let tree = receiver
        .recv_timeout(BASELINE_CAPTURE_BUDGET)?
        .ok_or("Checkpoint baseline was not captured")??;
    retain(&root, &reference, &commit(&root, &tree)?)
}

pub(super) fn capture(dir: &Path, rid: &str) -> Result<Option<Capture>> {
    let db = open(dir)?;
    let workspace: String = db.query_row(
        "SELECT coalesce(json_extract(t.payload_json,'$.worktreePath'),p.workspace_root)
         FROM native_provider_jobs j JOIN orchestration_v2_projection_threads t ON t.thread_id=j.thread_id
         JOIN projection_projects p ON p.project_id=j.project_id WHERE j.run_id=?1",
        [rid], |row| row.get(0))?;
    let Some(root) = root(Path::new(&workspace))? else {
        return Ok(None);
    };
    if uuid::Uuid::parse_str(rid).is_err() {
        return Err("Invalid native checkpoint run identifier".into());
    }
    let reference = format!("refs/t3/orchestration-v2/checkpoints/rust/{rid}");
    // Turns sharing a folder run at once, as in Node; their captures queue on the folder's lock.
    let lock = folder_lock(&root);
    let _held = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let tree = snapshot(&root)?;
    retain(&root, &reference, &commit(&root, &tree)?)?;
    Ok(Some(Capture { root, reference }))
}

pub(super) fn record_boundary(tx: &Transaction, rid: &str, turn: &provider_run::Completed) -> Result<()> {
    if let Some(cursor) = &turn.cursor {
        tx.execute(
            "INSERT OR REPLACE INTO native_provider_boundaries(run_id,session,cursor) VALUES (?1,?2,?3)",
            params![rid, turn.session_id, cursor],
        )?;
    }
    Ok(())
}

pub(super) fn record(tx: &Transaction, rid: &str, capture: &Capture, at: &str) -> Result<()> {
    let (tid, ordinal): (String, i64) = tx.query_row(
        "SELECT thread_id,ordinal FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [rid],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let scope = format!("rust-checkpoint-scope:{tid}");
    let node = format!("node:{rid}");
    let scope_value = json!({"id":scope,"threadId":tid,"runId":null,"nodeId":node,"parentScopeId":null,
        "providerThreadId":null,"kind":"root_run","ordinalWithinParent":0,"advancesAppRunCount":true,
        "cwd":capture.root,"createdAt":at});
    let created = tx.execute(
        "INSERT OR IGNORE INTO orchestration_v2_projection_checkpoint_scopes
         (scope_id,thread_id,node_id,kind,ordinal_within_parent,advances_app_run_count,created_at,payload_json)
         VALUES (?1,?2,?3,'root_run',0,1,?4,?5)", params![scope,tid,node,at,scope_value.to_string()])?;
    if created > 0 {
        projection::event(
            tx,
            &tid,
            Some(rid),
            "checkpoint-scope.created",
            &scope_value,
            at,
        )?;
    }
    let previous: Option<String> = tx
        .query_row(
            "SELECT c.checkpoint_id FROM orchestration_v2_projection_checkpoints c
         JOIN orchestration_v2_projection_runs r ON r.run_id=c.run_id
         WHERE c.scope_id=?1 AND c.app_run_ordinal<?2 AND c.status='ready' AND r.status='completed'
         ORDER BY c.app_run_ordinal DESC LIMIT 1",
            params![scope, ordinal],
            |row| row.get(0),
        )
        .optional()?;
    let checkpoint = format!("rust-checkpoint:{rid}");
    let payload = json!({"id":checkpoint,"threadId":tid,"scopeId":scope,"runId":rid,"nodeId":node,
        "parentCheckpointId":previous,"ordinalWithinScope":ordinal,"appRunOrdinal":ordinal,
        "ref":capture.reference,"status":"ready","files":[],"capturedAt":at});
    tx.execute(
        "INSERT INTO orchestration_v2_projection_checkpoints
         (checkpoint_id,thread_id,scope_id,run_id,node_id,parent_checkpoint_id,ordinal_within_scope,
          app_run_ordinal,status,captured_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?7,'ready',?8,?9)",
        params![
            checkpoint,
            tid,
            scope,
            rid,
            node,
            previous,
            ordinal,
            at,
            payload.to_string()
        ],
    )?;
    tx.execute("UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.checkpointId',?2)
        WHERE run_id=?1",params![rid,checkpoint])?;
    projection::event(tx, &tid, Some(rid), "checkpoint.captured", &payload, at)?;
    let position: i64 = tx.query_row(
        "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
        [&tid], |row| row.get(0))?;
    let item = format!("item:{checkpoint}");
    let turn_item = json!({"id":item,"threadId":tid,"runId":rid,"nodeId":node,"providerThreadId":null,
        "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":position,"status":"completed",
        "title":null,"startedAt":at,"completedAt":at,"updatedAt":at,"type":"checkpoint",
        "scopeId":scope,"checkpointId":checkpoint,"files":[]});
    tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items
         (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,'checkpoint','completed',?6,?7)",
        params![item, tid, rid, node, position, at, turn_item.to_string()],
    )?;
    projection::event(tx, &tid, Some(rid), "turn-item.updated", &turn_item, at)
}

pub(super) fn rollback(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    let field = |name: &str| {
        input[name]
            .as_str()
            .filter(|value| valid_browser_id(value))
            .ok_or("Invalid checkpoint command")
    };
    let (thread, scope, checkpoint, command) = (
        field("threadId")?,
        field("scopeId")?,
        field("checkpointId")?,
        field("commandId")?,
    );
    let restore_files = match input.get("restoreFiles") {
        Some(value) => value.as_bool().ok_or("Invalid restoreFiles option")?,
        None => true,
    };
    let mut db = open(dir)?;
    // Storage cleanup removes worktrees under the same lease. Taken before the write transaction,
    // which its holder may need.
    let _lease = db
        .query_row(
            "SELECT json_extract(payload_json,'$.worktreePath') FROM orchestration_v2_projection_threads
             WHERE thread_id=?1",
            [thread],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .map(|path| crate::workspace_lease::acquire(Path::new(&path)));
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = serde_json::to_string(&("browser.dispatch", command))?;
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    let (project,workspace,captured,reference,ordinal,run_id): (String,String,String,String,i64,Option<String>) = tx.query_row(
        "SELECT t.project_id,coalesce(json_extract(t.payload_json,'$.worktreePath'),p.workspace_root),
                json_extract(s.payload_json,'$.cwd'),json_extract(c.payload_json,'$.ref'),c.app_run_ordinal,c.run_id
         FROM orchestration_v2_projection_checkpoints c
         JOIN orchestration_v2_projection_checkpoint_scopes s ON s.scope_id=c.scope_id AND s.thread_id=c.thread_id
         JOIN orchestration_v2_projection_threads t ON t.thread_id=c.thread_id
         JOIN projection_projects p ON p.project_id=t.project_id
         WHERE c.thread_id=?1 AND c.scope_id=?2 AND c.checkpoint_id=?3 AND c.status='ready'
           AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs r WHERE r.run_id=c.run_id AND r.status='rolled_back')
           AND t.archived_at IS NULL AND t.deleted_at IS NULL AND p.archived_at IS NULL AND p.deleted_at IS NULL",
        params![thread,scope,checkpoint], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?)))
        .optional()?.ok_or("Checkpoint is not available for this thread")?;
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_provider_jobs WHERE project_id=?1 AND state IN ('queued','running'))",
        [&project], |row| row.get::<_,bool>(0))? {
        return Err("Finish active project runs and clear their queues before restoring a checkpoint.".into());
    }
    let files = if restore_files {
        let root =
            root(Path::new(&workspace))?.ok_or("Checkpoint workspace is no longer a Git root")?;
        if root != fs::canonicalize(captured)?
            || !reference.starts_with("refs/t3/orchestration-v2/checkpoints/")
            || git(&root)
                .args(["check-ref-format", &reference])
                .status()?
                .success()
                == false
        {
            return Err("Checkpoint workspace or reference changed".into());
        }
        require_isolated_worktree(&tx, thread, &root)?;
        prepare_restore(&root, &reference)?.map(|patch| (root, patch))
    } else {
        None
    };
    let at = now();
    let mut query = tx.prepare(
        "SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND ordinal>?2
         AND status IN ('completed','failed','interrupted','cancelled') ORDER BY ordinal",
    )?;
    let newer = query
        .query_map(params![thread, ordinal], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(query);
    let codex_rewound = !newer.is_empty()
        && match cursor_session(&tx, thread)? {
            Some((session, instance)) => {
                rewind_cursor(&tx, dir, thread, Path::new(&workspace), ordinal, &session, &instance)?
            }
            None => rewind_conversation(&tx, dir, thread, Path::new(&workspace), run_id.as_deref())?,
        };
    let mut restore_error = None;
    if let Some((root, patch)) = files {
        if let Err(error) = run(
            git(&root).args(["apply", "--binary", "--"]).arg(patch.path().join("restore.patch")),
        ) {
            if !codex_rewound {
                return Err(error);
            }
            restore_error = Some(error);
        }
    }
    for rid in &newer {
        projection::rollback_run(&tx, rid, &at)?;
    }
    if let Some(error) = restore_error {
        // Codex already discarded those turns. Keep the projection aligned and allow retrying files.
        tx.commit()?;
        return Err(format!("Conversation rolled back; files could not be restored: {error}").into());
    }
    let result = command_result(&tx, thread)?;
    save_receipt(&tx, &key, input, &result)?;
    tx.commit()?;
    Ok(result)
}

fn rewind_conversation(
    tx: &Transaction,
    dir: &Path,
    thread: &str,
    workspace: &Path,
    run: Option<&str>,
) -> Result<bool> {
    let boundary: Option<(String, String, String)> = tx.query_row(
        "SELECT b.session,b.cursor,owner.instance
         FROM native_provider_boundaries b
         JOIN orchestration_v2_projection_runs r ON r.run_id=b.run_id
         JOIN native_provider_threads n ON n.thread_id=r.thread_id AND n.native_session=b.session
         JOIN native_provider_owner owner ON owner.thread_id=n.thread_id AND owner.instance=r.provider_instance_id
         WHERE r.thread_id=?1 AND b.run_id=?2",
        params![thread, run],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    tx.execute("DELETE FROM native_provider_resume_cursors WHERE thread_id=?1", [thread])?;
    tx.execute("DELETE FROM native_provider_context WHERE thread_id=?1", [thread])?;
    if let Some((session, cursor, instance)) = boundary {
        let settings_lock = crate::serve::provider_configuration::lock_settings();
        // Node resolves the thread's runtime policy and opens the instance as the registry hydrates
        // it, so the policy's mode ceiling, driver allow-list and pins apply as they do at dispatch.
        let policy = ExecutionPolicy::read(dir)?;
        let mode: String = tx.query_row(
            "SELECT runtime_mode FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [thread],
            |row| row.get(0),
        )?;
        policy
            .check_mode(&mode)
            .map_err(|error| format!("{error} Switch this thread's mode to continue."))?;
        let (provider, executable, item) = policy.driver(&instance)?;
        match provider {
            Provider::LocalAcp | Provider::Cursor | Provider::OpenCode | Provider::Pi | Provider::Muse => return Err("Conversation rollback is unavailable for this provider".into()),
            Provider::Codex => {
                let item = &item;
                let environment = crate::serve::provider_configuration::environment(dir, &instance, item)?;
                drop(settings_lock);
                let broker = crate::codex_managed::Broker::default();
                let (executable, environment, launch_args, _runtime_lease) = if crate::codex_managed::managed(item) {
                    let launch = broker.prepare(dir, &instance, item, environment)?;
                    (launch.executable, launch.environment, launch.launch_args, Some(launch.runtime_lease))
                } else {
                    let args = provider_run::launch_args(provider, &item["config"], &environment, true)?;
                    (executable, environment, args, None)
                };
                provider_run::rewind_codex(&executable, workspace, &environment, &launch_args, &session, &cursor)?;
                return Ok(true);
            }
            // Node replaces an ACP session on rollback (`startReplacementAcpRuntime`): the next
            // turn starts a new one.
            Provider::Kiro | Provider::Fx | Provider::Antigravity => {
                tx.execute("UPDATE native_provider_threads SET native_session=NULL WHERE thread_id=?1", [thread])?;
            }
            Provider::Claude => {
                // Claude retains the transcript and opens a new branch on the next same-session resume.
                tx.execute(
                    "INSERT INTO native_provider_resume_cursors(thread_id,session,cursor) VALUES (?1,?2,?3)",
                    params![thread, session, cursor],
                )?;
            }
        }
    } else {
        tx.execute("UPDATE native_provider_threads SET native_session=NULL WHERE thread_id=?1", [thread])?;
    }
    Ok(false)
}

/// The Grok Build agent the thread talks to, with its instance.
fn cursor_session(tx: &Transaction, thread: &str) -> Result<Option<(String, String)>> {
    Ok(tx.query_row(
        "SELECT n.native_session,owner.instance FROM native_provider_threads n
         JOIN native_provider_owner owner ON owner.thread_id=n.thread_id
         JOIN orchestration_v2_projection_provider_threads p ON p.thread_id=n.thread_id
           AND p.provider_thread_id='provider-thread:provider:cursor:native-thread:'||n.native_session
         WHERE n.thread_id=?1",
        [thread], |row| Ok((row.get(0)?, row.get(1)?))).optional()?)
}

/// Node's Grok Build rollback: the agent keeps everything through the last kept turn, and a
/// rollback past its first turn starts a new agent.
fn rewind_cursor(
    tx: &Transaction,
    dir: &Path,
    thread: &str,
    workspace: &Path,
    ordinal: i64,
    session: &str,
    instance: &str,
) -> Result<bool> {
    let kept: Option<(Option<String>, String)> = tx.query_row(
        "SELECT b.cursor,r.payload_json FROM orchestration_v2_projection_runs r
          LEFT JOIN native_provider_boundaries b ON b.run_id=r.run_id AND b.session=?2
         WHERE r.thread_id=?1 AND r.ordinal<=?3 AND r.status<>'rolled_back' AND r.provider_instance_id=?4
            AND json_extract(r.payload_json,'$.providerThreadId')='provider-thread:provider:cursor:native-thread:'||?2
         ORDER BY r.ordinal DESC LIMIT 1",
        params![thread, session, ordinal, instance],
        |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
    let Some((run, payload)) = kept else {
        tx.execute("UPDATE native_provider_threads SET native_session=NULL WHERE thread_id=?1", [thread])?;
        return Ok(false);
    };
    let run = run.ok_or("Grok Build did not record where this checkpoint ends in its conversation, so it cannot be rolled back.")?;
    let selection = serde_json::from_str::<Value>(&payload)?["modelSelection"].clone();
    let settings_lock = crate::serve::provider_configuration::lock_settings();
    let policy = ExecutionPolicy::read(dir)?;
    let mode: String = tx.query_row(
        "SELECT runtime_mode FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [thread], |row| row.get(0))?;
    policy
        .check_mode(&mode)
        .map_err(|error| format!("{error} Switch this thread's mode to continue."))?;
    let (_, _, item) = policy.driver(instance)?;
    let environment = crate::serve::provider_configuration::environment(dir, instance, &item)?;
    drop(settings_lock);
    let launch = provider_run::cursor::Launch::new(dir, instance, thread, &selection, &environment)?;
    provider_run::cursor::rewind(&launch, workspace, &mode, session, &run)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_repairs_or_repeats_the_streamed_boundary() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE native_provider_boundaries(run_id TEXT PRIMARY KEY,session TEXT NOT NULL,cursor TEXT NOT NULL)").unwrap();
        let tx = db.transaction().unwrap();
        let completed = provider_run::Completed {
            session_id: "agent".into(), cursor: Some("run".into()), text: String::new(),
            completed_at: None, context_tokens: None, prompt_cache_expires_at: None,
        };
        for _ in 0..2 {
            record_boundary(&tx, "app-run", &completed).unwrap();
            let boundary: (String, String) = tx.query_row(
                "SELECT session,cursor FROM native_provider_boundaries WHERE run_id='app-run'", [],
                |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
            assert_eq!(boundary, ("agent".into(), "run".into()));
        }
    }

    #[test]
    fn rollback_waits_out_whatever_holds_the_worktree() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().to_owned();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = worker::prepare(&dir, None).unwrap();
        let tree = dir.join("tree");
        let mut db = open(&dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5","options":[]});
        projection::create_thread(
            &tx, "thread", "project", "Thread", &selection, "codex", "full-access",
            "default", "web", None, None, None, None, &at,
        )
        .unwrap();
        tx.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.worktreePath',?1)",
            [tree.to_str()],
        )
        .unwrap();
        tx.commit().unwrap();
        drop(db);

        let lease = crate::workspace_lease::acquire(&tree);
        let (done, wait) = std::sync::mpsc::channel();
        let restoring = std::thread::spawn(move || {
            let input = json!({"threadId":"thread","scopeId":"scope","checkpointId":"checkpoint",
                "commandId":"command"});
            done.send(rollback(&dir, &input, || true).unwrap_err().to_string()).unwrap();
        });
        assert!(wait.recv_timeout(std::time::Duration::from_millis(500)).is_err());
        drop(lease);
        assert_eq!(
            wait.recv_timeout(std::time::Duration::from_secs(10)).unwrap(),
            "Checkpoint is not available for this thread"
        );
        restoring.join().unwrap();
    }

    /// Rewind applies the managed policy as dispatch does (Node resolves the thread's runtime policy).
    #[test]
    fn rollback_rewind_follows_the_managed_policy() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = worker::prepare(dir, None).unwrap();
        fs::write(
            dir.join("settings.json"),
            json!({"providerInstances":{"codex":{"driver":"codex","enabled":true}}}).to_string(),
        )
        .unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5","options":[]});
        projection::create_thread(
            &tx, "thread", "project", "Thread", &selection, "codex", "full-access",
            "default", "web", None, None, None, None, &at,
        )
        .unwrap();
        for run in ["first", "second"] {
            projection::create_run(
                &tx, "thread", run, &format!("{run}-message"), &selection, "codex", "completed",
                false, None, &at,
            )
            .unwrap();
        }
        tx.execute("INSERT INTO orchestration_v2_projection_checkpoint_scopes
            (scope_id,thread_id,node_id,kind,ordinal_within_parent,advances_app_run_count,created_at,payload_json)
            VALUES('scope','thread','node:first','root_run',0,1,?1,'{}')", [&at]).unwrap();
        tx.execute("INSERT INTO orchestration_v2_projection_checkpoints
            (checkpoint_id,thread_id,scope_id,run_id,node_id,ordinal_within_scope,app_run_ordinal,status,captured_at,payload_json)
            SELECT 'checkpoint','thread','scope','first','node:first',ordinal,ordinal,'ready',?1,
                   json_object('ref','refs/t3/orchestration-v2/checkpoints/rust/test','cwd',?2)
            FROM orchestration_v2_projection_runs WHERE run_id='first'", params![at, dir.to_str()]).unwrap();
        tx.execute("UPDATE orchestration_v2_projection_checkpoint_scopes SET payload_json=json_object('cwd',?1)", [dir.to_str()]).unwrap();
        tx.execute("INSERT INTO native_provider_threads VALUES('thread','session')", []).unwrap();
        tx.execute("INSERT INTO native_provider_owner VALUES('thread','codex')", []).unwrap();
        tx.execute("INSERT INTO native_provider_boundaries VALUES('first','session','cursor')", []).unwrap();
        tx.commit().unwrap();
        drop(db);

        let rollback_under = |policy: Value, command: &str| {
            crate::policy_cli::with_test_policy(Some(policy), || {
                rollback(dir, &json!({"threadId":"thread","scopeId":"scope","checkpointId":"checkpoint",
                    "commandId":command,"restoreFiles":false}), || true)
            })
            .unwrap_err()
            .to_string()
        };
        assert_eq!(
            rollback_under(json!({"organization":"Corp","limits":{"maxRuntimeMode":"approval-required"}}), "mode"),
            "Corp limits threads to Supervised. Switch this thread's mode to continue."
        );
        assert_eq!(
            rollback_under(json!({"organization":"Corp","limits":{"providers":{"allowedDrivers":["claudeAgent"]}}}), "driver"),
            "Corp's policy does not allow the codex provider."
        );
        let status: String = open(dir).unwrap()
            .query_row("SELECT status FROM orchestration_v2_projection_runs WHERE run_id='second'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(status, "completed");
    }

    /// A Grok Build plan turn offers "Implement plan", and a rollback rewinds its agent to the
    /// kept turn, or starts a new agent when no turn is kept.
    #[test]
    fn grok_build_proposes_plans_and_rolls_its_conversation_back() {
        crate::provider_run::cursor::signin::tests::fake_worker();
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = worker::prepare(dir, None).unwrap();
        fs::write(dir.join("environment-id"), "environment").unwrap();
        fs::write(dir.join("settings.json"), json!({"providerInstances":{
            "grok":{"driver":"cursor","enabled":true,
                "environment":[{"name":"CURSOR_API_KEY","value":"test-key","sensitive":false}]},
            "codex":{"driver":"codex","enabled":true,"config":{"binaryPath":std::env::current_exe().unwrap()}}}})
            .to_string()).unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"grok","model":"auto","options":[]});
        for thread in ["thread", "implementer"] {
            let selection = if thread == "thread" { selection.clone() }
                else { json!({"instanceId":"codex","model":"gpt-5","options":[]}) };
            projection::create_thread(&tx, thread, "project", "Thread", &selection,
                if thread == "thread" { "cursor" } else { "codex" }, "full-access",
                "default", "web", None, None, None, None, &at).unwrap();
        }
        tx.execute("INSERT INTO native_provider_threads VALUES('thread','agent-1')", []).unwrap();
        tx.execute("INSERT INTO native_provider_owner VALUES('thread','grok')", []).unwrap();
        for (run, native_run) in [("first", "run-1"), ("second", "run-2"), ("third", "run-3")] {
            projection::create_run(&tx, "thread", run, &format!("{run}-message"), &selection, "cursor",
                "completed", false, None, &at).unwrap();
            let native = provider_turn::start(&tx, run, Provider::Cursor, "grok", "agent-1", &at).unwrap();
            provider_turn::item(&tx, run, &native,
                &json!({"id":native_run,"type":"run_boundary","session":"agent-1"}), &at).unwrap();
            if run == "first" {
                for status in ["in_progress", "completed"] {
                    provider_turn::item(&tx, run, &native,
                        &json!({"id":"call-1","type":"proposed_plan","status":status,"text":"# Plan"}), &at).unwrap();
                }
            }
            if run == "second" {
                provider_turn::item(&tx, run, &native,
                    &json!({"id":"call-2","type":"proposed_plan","status":"completed","text":"# Discard me"}), &at).unwrap();
            }
        }
        tx.execute("INSERT INTO orchestration_v2_projection_checkpoint_scopes
            (scope_id,thread_id,node_id,kind,ordinal_within_parent,advances_app_run_count,created_at,payload_json)
            VALUES('scope','thread','node:first','root_run',0,1,?1,json_object('cwd',?2))", params![at, dir.to_str()]).unwrap();
        for (checkpoint, ordinal) in [("after-first", 1), ("after-second", 2), ("start", 0)] {
            tx.execute("INSERT INTO orchestration_v2_projection_checkpoints
                (checkpoint_id,thread_id,scope_id,run_id,node_id,ordinal_within_scope,app_run_ordinal,status,captured_at,payload_json)
                SELECT ?1,'thread','scope',(SELECT run_id FROM orchestration_v2_projection_runs WHERE ordinal=?2),
                       'node:first',?2,?2,'ready',?3,json_object('ref','refs/t3/orchestration-v2/checkpoints/rust/test','cwd',?4)",
                params![checkpoint, ordinal, at, dir.to_str()]).unwrap();
        }
        tx.commit().unwrap();
        drop(db);

        let plan = || -> (String, String) {
            open(dir).unwrap().query_row(
                "SELECT plan_id,status FROM orchestration_v2_projection_plans WHERE plan_id='plan:first:call-1'",
                [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap()
        };
        assert_eq!(plan(), ("plan:first:call-1".to_owned(), "active".to_owned()));
        let send = |command: &str, plan: &str| super::super::dispatch_browser_command(dir, &json!({
            "type":"message.dispatch","commandId":command,"threadId":"implementer","messageId":command,
            "createdBy":"user","creationSource":"web","text":"Implement it","attachments":[],
            "dispatchMode":{"type":"start_immediately"},
            "sourcePlanRef":{"threadId":"thread","planId":plan}}), || true);
        send("implement", "plan:first:call-1").unwrap();
        assert_eq!(plan().1, "completed");
        assert_eq!(send("again", "plan:first:call-1").unwrap_err().to_string(), "Proposed plan plan:first:call-1 is not active.");

        // A rollback waits for the project's queued work.
        open(dir).unwrap().execute("DELETE FROM native_provider_jobs", []).unwrap();
        let restore = |checkpoint: &str| rollback(dir, &json!({"threadId":"thread","scopeId":"scope",
            "checkpointId":checkpoint,"commandId":checkpoint,"restoreFiles":false}), || true).unwrap();
        let requests = || fs::read_to_string(dir.join("requests.ndjson")).unwrap_or_default()
            .lines().map(|line| serde_json::from_str::<Value>(line).unwrap()).collect::<Vec<_>>();
        let session = || open(dir).unwrap().query_row(
            "SELECT native_session FROM native_provider_threads WHERE thread_id='thread'", [],
            |row| row.get::<_, Option<String>>(0)).unwrap();
        open(dir).unwrap().execute("DELETE FROM native_provider_boundaries WHERE run_id='second'", []).unwrap();
        let missing = rollback(dir, &json!({"threadId":"thread","scopeId":"scope",
            "checkpointId":"after-second","commandId":"missing-boundary","restoreFiles":false}), || true);
        assert!(missing.unwrap_err().to_string().contains("did not record where this checkpoint ends"));
        assert!(requests().is_empty());
        assert_eq!(session().as_deref(), Some("agent-1"));
        restore("after-first");
        let db = open(dir).unwrap();
        let discarded: Value = serde_json::from_str(&db.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_plans WHERE plan_id='plan:second:call-2'",
            [], |row| row.get::<_, String>(0)).unwrap()).unwrap();
        assert_eq!(discarded["status"], "superseded");
        assert_eq!(plan().1, "completed");
        assert_eq!(send("discarded", "plan:second:call-2").unwrap_err().to_string(),
            "Proposed plan plan:second:call-2 is not active.");
        let published: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_events WHERE event_type='plan.updated'
             AND json_extract(payload_json,'$.id')='plan:second:call-2'
             AND json_extract(payload_json,'$.status')='superseded')", [], |row| row.get(0)).unwrap();
        assert!(published);
        let sent = requests();
        assert_eq!(sent[0]["operation"], "resume");
        assert_eq!(sent[0]["agentId"], "agent-1");
        assert_eq!((&sent[1]["type"], &sent[1]["runId"]), (&json!("rewindAfterRun"), &json!("run-1")));
        assert_eq!(session().as_deref(), Some("agent-1"));
        restore("start");
        assert_eq!(session(), None);
        assert_eq!(requests().len(), sent.len());
    }

    #[test]
    fn restores_a_checkpoint_and_preserves_staging_and_ignored_files() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path();
        run(git(path).arg("init")).unwrap();
        // Windows runners set core.autocrlf, which would restore the file with CRLF.
        run(git(path).args(["config", "core.autocrlf", "false"])).unwrap();
        fs::write(path.join(".gitignore"), "ignored\n").unwrap();
        fs::write(path.join("marker"), "first\n").unwrap();
        let saved = snapshot(path).unwrap();
        let reference = "refs/t3/orchestration-v2/checkpoints/rust/test";
        retain(path, reference, &saved).unwrap();
        fs::write(path.join("marker"), "second\n").unwrap();
        run(git(path).args(["add", "marker"])).unwrap();
        let index = run(git(path).args(["ls-files", "--stage"])).unwrap();
        fs::write(path.join("added"), "new\n").unwrap();
        fs::write(path.join("ignored"), "keep\n").unwrap();
        let patch = prepare_restore(path, reference).unwrap().unwrap();
        run(git(path).args(["apply", "--binary", "--"]).arg(patch.path().join("restore.patch"))).unwrap();
        assert_eq!(fs::read_to_string(path.join("marker")).unwrap(), "first\n");
        assert!(!path.join("added").exists());
        assert_eq!(fs::read_to_string(path.join("ignored")).unwrap(), "keep\n");
        assert_eq!(run(git(path).args(["ls-files", "--stage"])).unwrap(), index);
    }

    /// As in Node, a clone with no commit yet is left out of the checkpoint instead of failing it.
    #[test]
    fn snapshots_a_workspace_holding_an_uncommitted_nested_repository() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path();
        run(git(path).arg("init")).unwrap();
        run(git(path).args(["config", "core.autocrlf", "true"])).unwrap();
        fs::write(path.join("marker"), "lf\n").unwrap();
        fs::create_dir(path.join("empty-clone")).unwrap();
        run(git(&path.join("empty-clone")).arg("init")).unwrap();
        let tree = snapshot(path).unwrap();
        let files = run(git(path).args(["ls-tree", "--name-only", &tree])).unwrap();
        assert_eq!(String::from_utf8(files).unwrap(), "marker\n");
    }

    /// The first turn's diff starts from the folder as it was before the provider ran.
    #[test]
    fn diffs_the_first_turn_from_its_baseline() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        let repository = tempfile::tempdir().unwrap();
        let path = repository.path();
        run(git(path).arg("init")).unwrap();
        fs::write(path.join("marker"), "before\n").unwrap();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = worker::prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![path.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5","options":[]});
        projection::create_thread(
            &tx, "thread", "project", "Thread", &selection, "codex", "full-access",
            "default", "web", None, None, None, None, &at,
        )
        .unwrap();
        let rid = uuid::Uuid::new_v4().to_string();
        projection::create_run(
            &tx, "thread", &rid, "message", &selection, "codex", "completed", false, None, &at,
        )
        .unwrap();
        tx.execute("INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
            VALUES(?1,'thread','project','{}','full-access','','completed')", [&rid]).unwrap();
        tx.commit().unwrap();

        capture_baseline(dir, &rid).unwrap();
        fs::write(path.join("marker"), "after\n").unwrap();
        // A requeued run keeps its first baseline.
        capture_baseline(dir, &rid).unwrap();
        let captured = capture(dir, &rid).unwrap().unwrap();
        let tx = db.transaction().unwrap();
        record(&tx, &rid, &captured, &at).unwrap();
        tx.commit().unwrap();

        let diff = checkpoint_diff::read(dir, &json!({"threadId":"thread","toTurnCount":1}), true).unwrap();
        let patch = diff["diff"].as_str().unwrap();
        assert!(patch.contains("-before\n+after\n"), "{patch}");
    }

    #[test]
    fn failure_detail_keeps_the_error_past_git_warnings() {
        let noise = "warning: in the working copy of 'a', CRLF will be replaced by LF\n".repeat(20);
        let detail = failure_detail(&format!("{noise}hint: x\nerror: 'child/' does not have a commit checked out\nfatal: adding files failed\n"));
        assert_eq!(detail, "error: 'child/' does not have a commit checked out\nfatal: adding files failed");
    }
}
