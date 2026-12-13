//! A launch into a worktree runs the project's setup script there, as Node's `ThreadLaunchService`
//! does through `ProjectSetupScriptRunner`. Rust runs it without a terminal, as it does settle
//! scripts, and writes its output to `logs/setup-scripts`.
use super::settlement::script::{saved_settings, shells};
use super::*;
use crate::worktree_setup;
use std::process::Stdio;

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS native_provider_setup_waits(
    run_id TEXT PRIMARY KEY,thread_id TEXT NOT NULL);";
/// Node's failure for a run whose setup was cancelled.
const CANCELLED: &str = "Workspace preparation failed: Worktree setup cancelled.";
pub(super) const RESTART_NOTICE: &str =
    "The server stopped before this thread's setup script finished, so the turn was not started.";

/// What a launch leaves to do once it has committed.
#[derive(Default)]
pub(super) struct Launch {
    pub(super) checkout: Option<launch_worktree::Checkout>,
    pub(super) setup: Option<Setup>,
    /// The thread whose setup progress this launch reports.
    pub(super) tracked: Option<String>,
}

/// A launch that never committed leaves no setup running.
impl Drop for Launch {
    fn drop(&mut self) {
        if let Some(thread) = self.tracked.take() {
            worktree_setup::finish(&thread, "failed", None);
        }
    }
}

impl Launch {
    /// Takes the launch's script before it commits. Only one the launch waits for can still be
    /// cancelled; otherwise the chance ends here, as at Node's `markUncancellable`.
    pub(super) fn ready(&mut self, setup: Option<Setup>) -> Result<()> {
        if !setup.as_ref().is_some_and(|setup| setup.holds)
            && let Some(thread) = &self.tracked
            && worktree_setup::seal(thread)
        {
            return Err("Worktree setup cancelled.".into());
        }
        self.setup = setup;
        Ok(())
    }

    pub(super) fn keep(mut self, dir: &Path) {
        let created = self.checkout.take().map(launch_worktree::Checkout::keep);
        let tracked = self.tracked.take();
        if let Some(mut setup) = self.setup.take() {
            setup.created = created.filter(|_| setup.holds);
            start(dir, setup);
        } else if let Some(thread) = tracked {
            worktree_setup::settle(&thread, "setup-script");
            worktree_setup::stage(&thread, "agent", "done", None);
            worktree_setup::finish(&thread, "done", None);
        }
    }
}

pub(super) struct Setup {
    thread: String,
    run: Option<String>,
    root: String,
    worktree: PathBuf,
    command: String,
    holds: bool,
    /// The launch made this worktree, so stopping its run stops the script, as in Node.
    observed: bool,
    /// The worktree this launch made, while a cancel can still take it back.
    created: Option<launch_worktree::Created>,
}

/// The project's setup script for a launch into `worktree`, if it has one. Only a launch that
/// prepared the worktree itself (`observed`) waits for a script that is not `async`, as in Node,
/// where any other launch starts the script and moves on.
pub(super) fn plan(
    tx: &Transaction,
    dir: &Path,
    project: &str,
    thread: &str,
    worktree: &Path,
    observed: bool,
) -> Result<Option<Setup>> {
    let (root, stored): (String, String) = tx.query_row(
        "SELECT workspace_root, coalesce(scripts_json,'[]') FROM projection_projects WHERE project_id=?1",
        [project], |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let settings = saved_settings(dir)?;
    let stored: Value = serde_json::from_str(&stored)?;
    let Some(script) = crate::project_scripts::setup_script(&settings, project, &stored) else {
        return Ok(None);
    };
    let Some(command) = script["command"].as_str() else {
        return Ok(None);
    };
    Ok(Some(Setup {
        thread: thread.to_owned(),
        run: None,
        root,
        worktree: worktree.to_owned(),
        command: command.to_owned(),
        holds: observed && script["async"] == false,
        observed,
        created: None,
    }))
}

impl Setup {
    /// Keeps the run's agent from starting until the script ends. The hold is written with the
    /// launch, so a server that stops first finds it on restart.
    pub(super) fn hold(&mut self, tx: &Transaction, run: &str) -> Result<()> {
        if self.holds {
            tx.execute(
                "INSERT INTO native_provider_setup_waits(run_id,thread_id) VALUES(?1,?2)",
                params![run, self.thread],
            )?;
        }
        self.run = Some(run.to_owned());
        Ok(())
    }

    /// Whether the run this script prepares was interrupted or cancelled, which Node treats as a
    /// setup cancel, for an `async` script too.
    fn run_stopped(&self, db: &Connection) -> bool {
        let Some(run) = self.run.as_deref().filter(|_| self.observed) else {
            return false;
        };
        db.query_row(
            "SELECT status IN ('interrupted','cancelled') FROM orchestration_v2_projection_runs
             WHERE run_id=?1",
            [run],
            |row| row.get(0),
        )
        .unwrap_or(false)
    }
}

/// Runs the script again in a restored worktree. As at launch, one that is not `async` keeps the
/// turn back, its failure fails the turn, and stopping the run stops it.
pub(super) fn rerun(
    db: &Connection,
    dir: &Path,
    project: &str,
    thread: &str,
    worktree: &Path,
    run: &str,
) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    let setup = plan(&tx, dir, project, thread, worktree, true)?;
    drop(tx);
    let Some(mut setup) = setup else {
        return Ok(());
    };
    if !setup.holds {
        start(dir, setup);
        return Ok(());
    }
    setup.run = Some(run.to_owned());
    let outcome = execute(dir, &setup)?;
    // An error keeps the pending marker, so a stopped script runs again next turn.
    if setup.run_stopped(db) {
        return Err("Setup script was stopped.".into());
    }
    match outcome {
        None | Some(Some(0)) => Ok(()),
        Some(Some(code)) => Err(format!("Setup script exited with {code}.").into()),
        Some(None) => Err("Setup script exited with no exit code.".into()),
    }
}

fn start(dir: &Path, setup: Setup) {
    let dir = dir.to_owned();
    let run = setup.run.clone();
    let thread = setup.thread.clone();
    worktree_setup::stage(&thread, "setup-script", "running", None);
    // Only a script the launch waits for keeps the agent back.
    if !setup.holds {
        worktree_setup::stage(&thread, "agent", "done", None);
    }
    let spawned = std::thread::Builder::new()
        .name("setup-script".into())
        // fire-and-forget: the thread records the script's outcome in the database itself.
        .spawn({
            let dir = dir.clone();
            move || {
                let outcome = execute(&dir, &setup);
                let stopped = open(&dir).is_ok_and(|db| setup.run_stopped(&db));
                // A cancel that got in before the script's end stops the launch, as in Node.
                if setup.holds && (worktree_setup::seal(&setup.thread) || stopped) {
                    abandon(&dir, setup);
                    return;
                }
                if stopped {
                    worktree_setup::finish(&setup.thread, "cancelled", None);
                    return;
                }
                if let Err(error) = &outcome {
                    eprintln!("Setup script for thread {} failed: {error}", setup.thread);
                }
                let failure = match &outcome {
                    Ok(None | Some(Some(0))) => None,
                    Ok(Some(Some(code))) => Some(format!("Setup script exited with {code}.")),
                    _ => Some("Setup script exited with no exit code.".to_owned()),
                };
                if let Some(run) = &setup.run {
                    finish(&dir, run, failure.as_deref());
                }
                report(&setup, outcome.ok(), failure.as_deref());
            }
        });
    if spawned.is_err()
        && let Some(run) = run
    {
        finish(&dir, &run, Some("Setup script exited with no exit code."));
        worktree_setup::finish(
            &thread,
            "failed",
            Some("Setup script exited with no exit code."),
        );
    }
}

/// Records how the script ended in the launch's progress. `Some(None)` is a skipped script.
fn report(setup: &Setup, outcome: Option<Option<Option<i32>>>, failure: Option<&str>) {
    let thread = &setup.thread;
    if outcome == Some(None) {
        worktree_setup::stage(thread, "setup-script", "skipped", None);
    } else {
        let code = outcome.flatten().flatten();
        let code = code.map_or_else(|| "no exit code".to_owned(), |code| code.to_string());
        let status = if failure.is_none() { "done" } else { "failed" };
        worktree_setup::stage(
            thread,
            "setup-script",
            status,
            Some(&format!("exited with {code}")),
        );
    }
    if setup.holds {
        if let Some(failure) = failure {
            worktree_setup::finish(thread, "failed", Some(failure));
            return;
        }
        worktree_setup::stage(thread, "agent", "done", None);
    }
    worktree_setup::finish(thread, "done", None);
}

/// A setup cancelled while its script ran, left as Node's `ThreadLaunchService` leaves it: the
/// progress ends cancelled, the worktree this launch made goes, and the held run fails.
fn abandon(dir: &Path, setup: Setup) {
    worktree_setup::finish(&setup.thread, "cancelled", None);
    let thread = setup.thread;
    let run = setup.run.as_deref();
    if let Err(error) = discard(dir, &thread, run, &setup.worktree, setup.created) {
        eprintln!("Could not record the cancelled setup of thread {thread}: {error}");
    }
    worker::notify();
    publish_projection(&thread);
}

fn discard(
    dir: &Path,
    thread: &str,
    run: Option<&str>,
    worktree: &Path,
    created: Option<launch_worktree::Created>,
) -> Result<()> {
    let mut db = open(dir)?;
    // Another thread may have been launched into the new worktree while the script ran.
    let removed = created
        .filter(|created| !shared(&db, thread, &created.folder).unwrap_or(true))
        .and_then(|created| {
            let folder = created.folder.clone();
            let removed = created.remove();
            if !removed {
                eprintln!(
                    "Could not remove abandoned thread worktree at {}",
                    folder.display()
                );
            }
            removed.then_some(folder)
        });
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(folder) = removed {
        tx.execute("DELETE FROM task_folders WHERE root=?1", [folder.to_str()])?;
        // A thread deleted while its script ran keeps no record to clear, and one since moved
        // to another workspace keeps that one, as Node's `expectedWorktreePath` has it.
        if let Ok(mut record) = organize::read_thread(&tx, thread)
            && record["worktreePath"].as_str() == Some(&*worktree.to_string_lossy())
        {
            let at = now();
            record["worktreePath"] = Value::Null;
            record["branch"] = Value::Null;
            record["updatedAt"] = at.clone().into();
            organize::save_thread(&tx, thread, "thread.metadata-updated", &record, &at)?;
        }
    }
    if let Some(run) = run {
        release_tx(&tx, run, Some(CANCELLED))?;
    }
    tx.commit()?;
    Ok(())
}

/// Whether a thread other than `owner` works inside `folder`.
fn shared(db: &Connection, owner: &str, folder: &Path) -> Result<bool> {
    let folder = fs::canonicalize(folder)?;
    let paths = db
        .prepare(
            "SELECT json_extract(payload_json,'$.worktreePath')
             FROM orchestration_v2_projection_threads
             WHERE thread_id<>?1 AND json_extract(payload_json,'$.worktreePath') IS NOT NULL
               AND json_extract(payload_json,'$.deletedAt') IS NULL",
        )?
        .query_map([owner], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(paths
        .iter()
        .any(|path| fs::canonicalize(path).is_ok_and(|path| path.starts_with(&folder))))
}

fn finish(dir: &Path, run: &str, failure: Option<&str>) {
    if let Err(error) = release(dir, run, failure) {
        eprintln!("Could not record the setup script for run {run}: {error}");
    }
    worker::notify();
}

/// Whether a link below full access started the thread and nobody has adopted it since.
pub(super) fn link_fenced(db: &Connection, thread: &str) -> Result<bool> {
    let fenced = db
        .query_row(
            "SELECT json_extract(payload_json,'$.linkOrigin') IS NOT NULL
                AND json_extract(payload_json,'$.linkOrigin.access') IS NOT 'full-access'
                AND json_type(payload_json,'$.linkOrigin.adopted') IS NOT 'true'
             FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [thread],
            |row| row.get(0),
        )
        .optional()?;
    Ok(fenced.unwrap_or(true))
}

/// Runs the script to its end, for its exit code. A thread a link below full access started runs
/// none, as Node's runner skips it (`skipped-for-link`); that is `None` and counts as a success.
fn execute(dir: &Path, setup: &Setup) -> Result<Option<Option<i32>>> {
    let db = open(dir)?;
    if link_fenced(&db, &setup.thread)? {
        return Ok(None);
    }
    if worktree_setup::cancelled(&setup.thread) || setup.run_stopped(&db) {
        return Ok(None);
    }
    let logs = dir.join("logs").join("setup-scripts");
    fs::create_dir_all(&logs)?;
    let (log, log_path) = tempfile::Builder::new()
        .prefix("setup-")
        .suffix(".log")
        .tempfile_in(logs)?
        .keep()?;
    let mut last_error = None;
    for mut shell in shells(&setup.command) {
        shell
            .current_dir(&setup.worktree)
            .env("T3CODE_PROJECT_ROOT", &setup.root)
            .env("T3CODE_WORKTREE_PATH", &setup.worktree)
            .env("COLORTERM", "")
            .env("T3CODE_TERMINAL_SHELL", "")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?);
        match provider_run::Tree::new(&mut shell) {
            Ok(mut tree) => {
                let mut shown = Vec::new();
                loop {
                    let ended = tree.try_wait()?;
                    let lines = last_lines(&log_path);
                    if lines != shown {
                        worktree_setup::tail(&setup.thread, "setup-script", &lines);
                        shown = lines;
                    }
                    if let Some(status) = ended {
                        return Ok(Some(status.code()));
                    }
                    if worktree_setup::cancelled(&setup.thread) || setup.run_stopped(&db) {
                        tree.stop();
                        return Ok(None);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => last_error = Some(error),
            Err(error) => return Err(error.into()),
        }
    }
    Err(last_error.ok_or("No setup script shell candidates")?.into())
}

/// The script's latest output, for the lines shown while it runs.
fn last_lines(log: &Path) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut bytes = Vec::new();
    let read = fs::File::open(log).and_then(|mut file| {
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(4096)))?;
        file.read_to_end(&mut bytes)
    });
    if read.is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(worktree_setup::TAIL_LINES)
        .map(|line| line.trim_end().to_owned())
        .collect();
    lines.reverse();
    lines
}

fn release(dir: &Path, run: &str, failure: Option<&str>) -> Result<()> {
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    release_tx(&tx, run, failure)?;
    tx.commit()?;
    Ok(())
}

fn release_tx(tx: &Transaction, run: &str, failure: Option<&str>) -> Result<()> {
    let removed = tx.execute(
        "DELETE FROM native_provider_setup_waits WHERE run_id=?1",
        [run],
    )?;
    if removed == 1
        && let Some(failure) = failure
    {
        fail(tx, run, failure)?;
    }
    Ok(())
}

/// Fails a run its setup script held, as Node fails the launch.
pub(super) fn fail(tx: &Transaction, run: &str, message: &str) -> Result<()> {
    let changed = tx.execute(
        "UPDATE native_provider_jobs SET state='failed',error=?2 WHERE run_id=?1 AND state='queued'",
        params![run, message],
    )?;
    if changed == 1 {
        let at = now();
        projection::status(tx, run, "failed", &at)?;
        worker::notice(tx, run, message, &at)?;
    }
    Ok(())
}

/// Runs whose setup script was still running when the server stopped. Their script's outcome is
/// unknown, so they fail rather than start an agent the script may not have prepared for.
pub(super) fn recover(tx: &Transaction) -> Result<()> {
    let held = tx
        .prepare("SELECT run_id FROM native_provider_setup_waits")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for run in held {
        fail(tx, &run, RESTART_NOTICE)?;
    }
    tx.execute("DELETE FROM native_provider_setup_waits", [])?;
    Ok(())
}
