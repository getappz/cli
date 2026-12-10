//! A launch into a worktree runs the project's setup script there, as Node's `ThreadLaunchService`
//! does through `ProjectSetupScriptRunner`. Rust runs it without a terminal, as it does settle
//! scripts, and writes its output to `logs/setup-scripts`.
use super::settlement::script::{saved_settings, shells};
use super::*;
use std::process::Stdio;

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS native_provider_setup_waits(
    run_id TEXT PRIMARY KEY,thread_id TEXT NOT NULL);";
pub(super) const RESTART_NOTICE: &str =
    "The server stopped before this thread's setup script finished, so the turn was not started.";

/// What a launch leaves to do once it has committed.
#[derive(Default)]
pub(super) struct Launch {
    pub(super) checkout: Option<launch_worktree::Checkout>,
    pub(super) setup: Option<Setup>,
}

impl Launch {
    pub(super) fn keep(self, dir: &Path) {
        if let Some(checkout) = self.checkout {
            checkout.keep();
        }
        if let Some(setup) = self.setup {
            start(dir, setup);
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
            self.run = Some(run.to_owned());
        }
        Ok(())
    }
}

fn start(dir: &Path, setup: Setup) {
    let dir = dir.to_owned();
    let run = setup.run.clone();
    let spawned = std::thread::Builder::new()
        .name("setup-script".into())
        // fire-and-forget: the thread records the script's outcome in the database itself.
        .spawn({
            let dir = dir.clone();
            move || {
                let outcome = execute(&dir, &setup);
                if let Err(error) = &outcome {
                    eprintln!("Setup script for thread {} failed: {error}", setup.thread);
                }
                if let Some(run) = &setup.run {
                    let failure = match outcome {
                        Ok(Some(0)) => None,
                        Ok(Some(code)) => Some(format!("Setup script exited with {code}.")),
                        _ => Some("Setup script exited with no exit code.".to_owned()),
                    };
                    finish(&dir, run, failure.as_deref());
                }
            }
        });
    if spawned.is_err()
        && let Some(run) = run
    {
        finish(&dir, &run, Some("Setup script exited with no exit code."));
    }
}

fn finish(dir: &Path, run: &str, failure: Option<&str>) {
    if let Err(error) = release(dir, run, failure) {
        eprintln!("Could not record the setup script for run {run}: {error}");
    }
    worker::notify();
}

/// Runs the script to its end. A thread a link below full access started runs none, as Node's
/// runner skips it (`skipped-for-link`); that counts as a success.
fn execute(dir: &Path, setup: &Setup) -> Result<Option<i32>> {
    let db = open(dir)?;
    let fenced: bool = db
        .query_row(
            "SELECT json_extract(payload_json,'$.linkOrigin') IS NOT NULL
                AND json_extract(payload_json,'$.linkOrigin.access') IS NOT 'full-access'
                AND json_type(payload_json,'$.linkOrigin.adopted') IS NOT 'true'
             FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [&setup.thread],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(true);
    drop(db);
    if fenced {
        return Ok(Some(0));
    }
    let logs = dir.join("logs").join("setup-scripts");
    fs::create_dir_all(&logs)?;
    let (log, _) = tempfile::Builder::new()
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
            Ok(mut tree) => return Ok(tree.child_mut().wait()?.code()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => last_error = Some(error),
            Err(error) => return Err(error.into()),
        }
    }
    Err(last_error.ok_or("No setup script shell candidates")?.into())
}

fn release(dir: &Path, run: &str, failure: Option<&str>) -> Result<()> {
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let removed = tx.execute(
        "DELETE FROM native_provider_setup_waits WHERE run_id=?1",
        [run],
    )?;
    if removed == 1
        && let Some(failure) = failure
    {
        fail(&tx, run, failure)?;
    }
    tx.commit()?;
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
