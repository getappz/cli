//! `git.runStackedAction`. So far only `commit`, of everything, with the client's own message;
//! any other request fails before it changes the repository.

use super::git_vcs::{git_cmd, git_cmd_env, git_cmd_timeout, git_error};
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

const COMMIT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const SHORT_SHA_LENGTH: usize = 7;
const TOAST_DESCRIPTION_MAX: usize = 72;
const PROGRESS_TEXT_MAX: usize = 500;

fn refused(cwd: &str, detail: &str) -> Value {
    json!({"_tag":"GitManagerError","operation":"runStackedAction","cwd":cwd,"detail":detail})
}

/// The `message` getter of the error's class, which `action_failed` carries.
fn message_of(error: &Value) -> String {
    let text = |key: &str| error[key].as_str().unwrap_or("");
    if error["_tag"] == "GitCommandError" {
        let reason = error["reason"]
            .as_str()
            .map_or_else(String::new, |reason| format!(" ({reason})"));
        format!(
            "Git command failed in {} ({}): {}{reason}",
            text("operation"),
            text("cwd"),
            text("detail")
        )
    } else {
        format!(
            "Git manager failed in {}: {}",
            text("operation"),
            text("detail")
        )
    }
}

/// Runs the action, handing `publish` each progress event. An error returned here has already
/// been reported as `action_failed`.
pub(super) fn run(payload: &Value, publish: &mut dyn FnMut(Value)) -> Result<(), Value> {
    let mut emit = |mut event: Value| {
        for key in ["actionId", "cwd", "action"] {
            event[key] = payload[key].clone();
        }
        publish(event);
    };
    let mut phase = Value::Null;
    stacked(payload, &mut emit, &mut phase).inspect_err(|error| {
        emit(json!({"kind":"action_failed","phase":phase,"message":message_of(error)}));
    })
}

fn stacked(payload: &Value, emit: &mut dyn FnMut(Value), phase: &mut Value) -> Result<(), Value> {
    let cwd = payload["cwd"].as_str().map_or("", str::trim);
    let message = payload["commitMessage"]
        .as_str()
        .map(|message| message.replace("\r\n", "\n").trim().to_owned())
        .unwrap_or_default();
    if payload["action"] != "commit"
        || payload["featureBranch"] == true
        || !payload["filePaths"].is_null()
        || message.is_empty()
    {
        return Err(refused(
            cwd,
            "This server can only commit all changes with a message you write. Pushing, pull \
             requests, feature branches, chosen files and generated messages are not ported yet.",
        ));
    }
    let dir = Path::new(cwd);
    let inside = git(
        dir,
        &["rev-parse", "--is-inside-work-tree"],
        "GitVcsDriver.statusDetails",
    )?;
    if inside.0 != 0 {
        return Err(failed("GitVcsDriver.statusDetails", cwd, &inside));
    }
    emit(json!({"kind":"action_started","phases":["commit"]}));
    require_branch(dir, cwd, payload)?;
    *phase = "commit".into();
    emit(json!({"kind":"phase_started","phase":"commit","label":"Committing..."}));
    let (subject, body) = message.split_once('\n').unwrap_or((message.as_str(), ""));
    let (subject, body) = (subject.trim(), body.trim());
    let sha = commit(dir, cwd, payload, subject, body, emit)?;
    let commit = match &sha {
        Some(sha) => json!({"status":"created","commitSha":sha,"subject":subject}),
        None => json!({"status":"skipped_no_changes"}),
    };
    let toast = match &sha {
        Some(sha) => json!({
            "title": format!("Committed {}", &sha[..sha.len().min(SHORT_SHA_LENGTH)]),
            "description": truncated(subject),
            "cta": {"kind":"run_action","label":"Push","action":{"kind":"push"}},
        }),
        None => json!({"title":"Done","cta":{"kind":"none"}}),
    };
    let skipped = json!({"status":"skipped_not_requested"});
    emit(json!({"kind":"action_finished","result":{
        "action":"commit","branch":skipped,"commit":commit,"push":skipped,"pr":skipped,"toast":toast,
    }}));
    Ok(())
}

fn truncated(subject: &str) -> String {
    if subject.chars().count() <= TOAST_DESCRIPTION_MAX {
        return subject.to_owned();
    }
    let cut: String = subject.chars().take(TOAST_DESCRIPTION_MAX - 3).collect();
    format!("{}...", cut.trim_end())
}

type Output = (i32, String, String);

fn git(dir: &Path, args: &[&str], operation: &str) -> Result<Output, Value> {
    git_cmd(dir, args).map_err(|e| git_error(operation, "git", &dir.to_string_lossy(), &e, None))
}

fn failed(operation: &str, cwd: &str, output: &Output) -> Value {
    let detail = if output.2.trim().is_empty() {
        &output.1
    } else {
        &output.2
    };
    git_error(operation, "git", cwd, detail, Some(output.0))
}

fn require_branch(dir: &Path, cwd: &str, payload: &Value) -> Result<(), Value> {
    let Some(expected) = payload["expectedBranch"].as_str() else {
        return Ok(());
    };
    let head = git(
        dir,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        "GitVcsDriver.commit",
    )?;
    if head.0 == 0 && head.1.trim() == expected {
        return Ok(());
    }
    Err(refused(
        cwd,
        &format!("{expected} is no longer checked out at {cwd}. Nothing was changed."),
    ))
}

/// The new commit's id, or `None` when there was nothing to commit.
fn commit(
    dir: &Path,
    cwd: &str,
    payload: &Value,
    subject: &str,
    body: &str,
    emit: &mut dyn FnMut(Value),
) -> Result<Option<String>, Value> {
    const STAGE: &str = "GitVcsDriver.commit.addSelected";
    let unmerged = git(dir, &["diff", "--name-only", "--diff-filter=U"], STAGE)?;
    if !unmerged.1.trim().is_empty() {
        // `add -A` would mark these resolved, conflict markers and all.
        return Err(refused(
            cwd,
            "Resolve and stage the conflicted files before committing.",
        ));
    }
    let merging = git(
        dir,
        &["rev-parse", "--quiet", "--verify", "MERGE_HEAD"],
        STAGE,
    )?
    .0 == 0;
    let staged = |output: Output| output.0 != 0;
    // Staging an empty result would overwrite what is already staged, so try a scratch index.
    if !merging
        && staged(git(dir, &["diff", "--cached", "--quiet"], STAGE)?)
        && !stages_anything(dir, cwd)?
    {
        return Ok(None);
    }
    let added = git(dir, &["add", "-A"], STAGE)?;
    if added.0 != 0 {
        return Err(failed(STAGE, cwd, &added));
    }
    if !merging && !staged(git(dir, &["diff", "--cached", "--quiet"], STAGE)?) {
        return Ok(None);
    }
    // Staging can take a while, and another client may switch the checkout meanwhile.
    require_branch(dir, cwd, payload)?;
    let mut args = vec!["commit", "-m", subject];
    if !body.is_empty() {
        args.extend(["-m", body]);
    }
    const COMMIT: &str = "GitVcsDriver.commit.commit";
    let committed = git_cmd_timeout(dir, &args, COMMIT_TIMEOUT)
        .map_err(|e| git_error(COMMIT, "git commit", cwd, &e, None))?;
    // Node reports every line the commit prints, hooks' and Git's own alike.
    for (stream, output) in [("stderr", &committed.2), ("stdout", &committed.1)] {
        for line in output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            let text: String = line.chars().take(PROGRESS_TEXT_MAX).collect();
            emit(json!({"kind":"hook_output","hookName":null,"stream":stream,"text":text}));
        }
    }
    if committed.0 != 0 {
        return Err(failed(COMMIT, cwd, &committed));
    }
    let head = git(dir, &["rev-parse", "--verify", "HEAD"], COMMIT)?;
    if head.0 != 0 {
        return Err(failed(COMMIT, cwd, &head));
    }
    Ok(Some(head.1.trim().to_owned()))
}

fn stages_anything(dir: &Path, cwd: &str) -> Result<bool, Value> {
    const SCRATCH: &str = "GitVcsDriver.prepareCommitContext";
    let io = |e: std::io::Error| git_error(SCRATCH, "git", cwd, &e.to_string(), None);
    let path = git(dir, &["rev-parse", "--git-path", "index"], SCRATCH)?;
    let index = dir.join(path.1.trim());
    let scratch = tempfile::tempdir().map_err(io)?;
    let copy = scratch.path().join("index");
    fs::copy(&index, &copy).map_err(io)?;
    // Git trusts file stats older than its index, so the copy keeps the original's time.
    let modified = fs::metadata(&index)
        .and_then(|m| m.modified())
        .map_err(io)?;
    fs::File::options()
        .write(true)
        .open(&copy)
        .and_then(|file| file.set_modified(modified))
        .map_err(io)?;
    let run = |args: &[&str]| {
        git_cmd_env(dir, args, None, Some(&copy))
            .map_err(|e| git_error(SCRATCH, "git", cwd, &e, None))
    };
    let added = run(&["-c", "core.splitIndex=false", "add", "-A"])?;
    if added.0 != 0 {
        return Err(failed(SCRATCH, cwd, &added));
    }
    Ok(run(&["diff", "--cached", "--quiet"])?.0 != 0)
}
