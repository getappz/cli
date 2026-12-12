use super::*;
use crate::provider_run::Tree;
use std::{
    env, io,
    process::{Command, ExitStatus, Stdio},
    sync::{Mutex, MutexGuard, PoisonError},
};
use tokio::sync::Semaphore;

static SLOT: Semaphore = Semaphore::const_new(1);
const SLOT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

// Node's PendingSettleScripts: settling closes terminals before the script gets its slot,
// so storage cleanup keeps the worktree until the script ends.
static PENDING: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn pending() -> MutexGuard<'static, Vec<String>> {
    PENDING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A script counted as queued or running until this is dropped.
pub(crate) struct Pending(String);

impl Drop for Pending {
    fn drop(&mut self) {
        let mut threads = pending();
        if let Some(at) = threads.iter().position(|id| *id == self.0) {
            threads.swap_remove(at);
        }
    }
}

pub(crate) fn track(thread_id: &str) -> Pending {
    pending().push(thread_id.to_owned());
    Pending(thread_id.to_owned())
}

pub(crate) fn is_pending(thread_id: &str) -> bool {
    pending().iter().any(|id| id == thread_id)
}

pub(super) fn enqueue(dir: PathBuf, thread_id: String, worktree: String, sequence: i64) {
    let pending = track(&thread_id);
    tokio::spawn(async move {
        let _pending = pending;
        if let Err(error) = run(dir, &thread_id, worktree, sequence).await {
            eprintln!("Settle script for thread {thread_id} failed: {error}");
        }
    });
}

async fn wait_tree(tree: &mut Tree) -> io::Result<ExitStatus> {
    loop {
        if let Some(status) = tree.child_mut().try_wait()? {
            return Ok(status);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn run(dir: PathBuf, thread_id: &str, worktree: String, sequence: i64) -> Result<()> {
    let slot = SLOT.acquire().await?;
    let id = thread_id.to_owned();
    let Some(mut tree) =
        tokio::task::spawn_blocking(move || start(&dir, &id, &worktree, sequence)).await??
    else {
        return Ok(());
    };
    let exit = match tokio::time::timeout(SLOT_TIMEOUT, wait_tree(&mut tree)).await {
        Ok(exit) => exit?,
        Err(_) => {
            eprintln!(
                "Settle script for thread {thread_id} is still running. Starting the next queued script."
            );
            drop(slot);
            wait_tree(&mut tree).await?
        }
    };
    if !exit.success() {
        return Err(exit.to_string().into());
    }
    Ok(())
}

fn start(dir: &Path, thread_id: &str, worktree: &str, sequence: i64) -> Result<Option<Tree>> {
    let db = open(dir)?;
    // Read after acquiring the slot. A queued thread may have reopened, moved, or been deleted.
    let read_thread = || {
        db.query_row(
            "SELECT thread.project_id, project.workspace_root, project.scripts_json,
                json_extract(parent.payload_json,'$.worktreePath')
         FROM orchestration_v2_projection_threads AS thread
         JOIN projection_projects AS project ON project.project_id=thread.project_id
         LEFT JOIN orchestration_v2_projection_threads AS parent
           ON parent.thread_id=json_extract(thread.payload_json,'$.lineage.parentThreadId')
         WHERE thread.thread_id=?1 AND thread.archived_at IS NULL AND thread.deleted_at IS NULL
           AND project.archived_at IS NULL AND project.deleted_at IS NULL
           AND json_extract(thread.payload_json,'$.worktreePath')=?3
           AND json_extract(thread.payload_json,'$.settledOverride')='settled'
           AND (json_extract(thread.payload_json,'$.linkOrigin') IS NULL
                OR json_extract(thread.payload_json,'$.linkOrigin.access')='full-access'
                OR json_type(thread.payload_json,'$.linkOrigin.adopted')='true')
           AND ?2=(SELECT max(sequence) FROM orchestration_events
                    WHERE aggregate_kind='thread' AND stream_id=?1 AND application_event_version=2
                    AND event_type IN ('thread.settled','thread.unsettled'))",
            params![thread_id, sequence, worktree],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
    };
    let Some(snapshot) = read_thread()? else {
        return Ok(None);
    };
    let (project, root, scripts, parent_worktree) = &snapshot;
    let worktree = Path::new(worktree);
    if !worktree.is_absolute() {
        return Ok(None);
    }
    let saved = saved_settings(dir)?;
    let scripts: Value = serde_json::from_str(scripts)?;
    let Some(command) = crate::project_scripts::settle_command(&saved, project, &scripts) else {
        return Ok(None);
    };
    let canonical_worktree = worktree.canonicalize()?;
    if !canonical_worktree.is_dir()
        || [Some(root.as_str()), parent_worktree.as_deref()]
            .into_iter()
            .flatten()
            .any(|path| {
                Path::new(path)
                    .canonicalize()
                    .is_ok_and(|path| path == canonical_worktree)
            })
    {
        return Ok(None);
    }
    let logs = dir.join("logs").join("settle-scripts");
    fs::create_dir_all(&logs)?;
    // Worktree and settings reads can outlive the settlement that queued this script.
    if read_thread()?.as_ref() != Some(&snapshot) {
        return Ok(None);
    }
    let (log, _) = tempfile::Builder::new()
        .prefix(&format!("settle-{sequence}-"))
        .suffix(".log")
        .tempfile_in(logs)?
        .keep()?;
    let mut last_error = None;
    for mut shell in shells(&command) {
        shell
            .current_dir(worktree)
            .env("T3CODE_PROJECT_ROOT", root)
            .env("T3CODE_WORKTREE_PATH", worktree)
            .env("COLORTERM", "")
            .env("T3CODE_TERMINAL_SHELL", "")
            .env("NO_COLOR", "1")
            .env("FORCE_COLOR", "0")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?);
        match Tree::new(&mut shell) {
            Ok(tree) => return Ok(Some(tree)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => last_error = Some(error),
            Err(error) => return Err(error.into()),
        }
    }
    Err(last_error
        .ok_or("No settle script shell candidates")?
        .into())
}

pub(crate) fn saved_settings(dir: &Path) -> Result<Value> {
    let mut saved = match fs::read_to_string(dir.join("settings.json")) {
        Ok(text) => crate::theme_cli::parse_settings(&text)
            .filter(Value::is_object)
            .ok_or("Invalid settings.json")?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error.into()),
    };
    crate::project_scripts::apply_policy(&mut saved)?;
    Ok(saved)
}

#[cfg(windows)]
pub(crate) fn shells(script: &str) -> impl Iterator<Item = Command> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let encoded = STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    let windows = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    [
        PathBuf::from("pwsh.exe"),
        windows.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
    ]
    .into_iter()
    .map(move |exe| {
        let mut command = Command::new(exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        command.args(["-NoLogo", "-NonInteractive", "-EncodedCommand", &encoded]);
        command
    })
}

#[cfg(not(windows))]
pub(crate) fn shells(script: &str) -> impl Iterator<Item = Command> {
    env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .into_iter()
        .map(PathBuf::from)
        .chain([PathBuf::from("/bin/bash"), PathBuf::from("/bin/sh")])
        .map(move |exe| {
            let mut command = Command::new(exe);
            command.args(["-c", script]);
            command
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_queued_script_is_pending_at_once() {
        let dir = tempfile::tempdir().unwrap();
        enqueue(dir.path().into(), "queued-thread".into(), "tree".into(), 1);
        assert!(is_pending("queued-thread"));
    }
}
