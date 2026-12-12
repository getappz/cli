//! `git.runStackedAction`. So far `commit`, `push` and `commit_push`, committing everything with
//! the client's own message, on a new feature branch if asked; any other request fails before it
//! changes the repository.

use super::git_vcs::{
    default_branch, git_cmd, git_cmd_env, git_cmd_timeout, git_error, vcs_refresh_status,
};
use super::{git_branch_name, git_pr, git_push};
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
    let mut created = None;
    stacked(payload, &mut emit, &mut phase, &mut created).inspect_err(|error| {
        let mut event = json!({"kind":"action_failed","phase":phase,"message":message_of(error)});
        if let Some(branch) = &created {
            event["createdBranch"] = branch.as_str().into();
        }
        emit(event);
    })
}

fn stacked(
    payload: &Value,
    emit: &mut dyn FnMut(Value),
    phase: &mut Value,
    created: &mut Option<String>,
) -> Result<(), Value> {
    let cwd = payload["cwd"].as_str().map_or("", str::trim);
    let message = payload["commitMessage"]
        .as_str()
        .map(|message| message.replace("\r\n", "\n").trim().to_owned())
        .unwrap_or_default();
    let action = payload["action"].as_str().unwrap_or("");
    let wants_commit = matches!(action, "commit" | "commit_push");
    let wants_push = matches!(action, "push" | "commit_push");
    if !(wants_commit || wants_push)
        || !payload["filePaths"].is_null()
        || (wants_commit && message.is_empty())
    {
        return Err(refused(
            cwd,
            "This server can only commit all changes with a message you write, and push. Pull \
             requests, chosen files and generated messages are not ported yet.",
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
    let feature = payload["featureBranch"] == true;
    if feature && !wants_commit {
        return Err(refused(
            cwd,
            "Feature-branch checkout is only supported for commit actions.",
        ));
    }
    let phases: Vec<&str> = [
        feature.then_some("branch"),
        wants_commit.then_some("commit"),
        wants_push.then_some("push"),
    ]
    .into_iter()
    .flatten()
    .collect();
    emit(json!({"kind":"action_started","phases":phases}));
    if wants_push && !feature && head(dir, "GitVcsDriver.statusDetails")?.is_none() {
        return Err(refused(cwd, "Cannot push from detached HEAD."));
    }
    require_branch(dir, cwd, payload["expectedBranch"].as_str())?;
    // A feature branch moves the checkout on purpose; otherwise later steps keep the same branch.
    let expected = payload["expectedBranch"].as_str().filter(|_| !feature);
    let skipped = json!({"status":"skipped_not_requested"});
    let mut branch = skipped.clone();
    if feature {
        *phase = "branch".into();
        emit(
            json!({"kind":"phase_started","phase":"branch","label":"Preparing feature branch..."}),
        );
        let subject = message.lines().next().unwrap_or("").trim();
        let name = feature_branch(dir, cwd, subject, created)?;
        branch = json!({"status":"created","name":name});
    }
    let mut committed = skipped.clone();
    if wants_commit {
        *phase = "commit".into();
        emit(json!({"kind":"phase_started","phase":"commit","label":"Committing..."}));
        let (subject, body) = message.split_once('\n').unwrap_or((message.as_str(), ""));
        let (subject, body) = (subject.trim(), body.trim());
        committed = match commit(dir, cwd, expected, subject, body, emit)? {
            Some(sha) => json!({"status":"created","commitSha":sha,"subject":subject}),
            None => json!({"status":"skipped_no_changes"}),
        };
    }
    let mut push = skipped.clone();
    if wants_push {
        emit(json!({"kind":"phase_started","phase":"push","label":"Pushing..."}));
        *phase = "push".into();
        push = git_push::push_current_branch(dir, expected)?;
    }
    let toast = toast(dir, action, &committed, &push);
    emit(json!({"kind":"action_finished","result":{
        "action":action,"branch":branch,"commit":committed,"push":push,"pr":skipped,
        "toast":toast,
    }}));
    Ok(())
}

/// Node's completion toast: what happened, and the next step to offer.
fn toast(dir: &Path, action: &str, commit: &Value, push: &Value) -> Value {
    let sha = commit["commitSha"]
        .as_str()
        .map(|sha| &sha[..sha.len().min(SHORT_SHA_LENGTH)]);
    let pushed = push["status"] == "pushed";
    let title = if pushed {
        let branch = push["upstreamBranch"].as_str().or(push["branch"].as_str());
        let sha = sha.map_or_else(String::new, |sha| format!(" {sha}"));
        let branch = branch.map_or_else(String::new, |branch| format!(" to {branch}"));
        format!("Pushed{sha}{branch}")
    } else if let Some(sha) = sha {
        format!("Committed {sha}")
    } else {
        "Done".into()
    };
    let mut toast = json!({ "title": title });
    if let Some(subject) = commit["subject"].as_str()
        && (pushed || sha.is_some())
    {
        toast["description"] = truncated(subject).into();
    }
    toast["cta"] = if action != "commit" {
        push_cta(dir, pushed)
    } else if sha.is_some() {
        json!({"kind":"run_action","label":"Push","action":{"kind":"push"}})
    } else {
        json!({"kind":"none"})
    };
    toast
}

fn push_cta(dir: &Path, pushed: bool) -> Value {
    let none = json!({"kind":"none"});
    let Ok(mut status) = vcs_refresh_status(dir, false) else {
        return none;
    };
    if !pushed || status["isDefaultRef"] == true {
        return none;
    }
    let term = match status["sourceControlProvider"]["kind"].as_str() {
        None | Some("unknown") => "change request",
        Some("gitlab") => "MR",
        _ => "PR",
    };
    if status["hasUpstream"] == true {
        git_pr::apply(dir, &mut status, default_branch(dir), true);
        if status["pr"]["state"] == "open"
            && let Some(url) = status["pr"]["url"].as_str()
        {
            return json!({"kind":"open_pr","label":format!("View {term}"),"url":url});
        }
    }
    json!({"kind":"run_action","label":format!("Create {term}"),"action":{"kind":"create_pr"}})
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

/// The checked out branch, or `None` on a detached HEAD.
fn head(dir: &Path, operation: &str) -> Result<Option<String>, Value> {
    let head = git(
        dir,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        operation,
    )?;
    Ok((head.0 == 0).then(|| head.1.trim().to_owned()))
}

fn require_branch(dir: &Path, cwd: &str, expected: Option<&str>) -> Result<(), Value> {
    let Some(expected) = expected else {
        return Ok(());
    };
    if head(dir, "GitVcsDriver.commit")?.as_deref() == Some(expected) {
        return Ok(());
    }
    Err(refused(
        cwd,
        &format!("{expected} is no longer checked out at {cwd}. Nothing was changed."),
    ))
}

/// Stages everything; false when that leaves nothing to commit.
fn stage(dir: &Path, cwd: &str) -> Result<bool, Value> {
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
        return Ok(false);
    }
    let added = git(dir, &["add", "-A"], STAGE)?;
    if added.0 != 0 {
        return Err(failed(STAGE, cwd, &added));
    }
    if !merging && !staged(git(dir, &["diff", "--cached", "--quiet"], STAGE)?) {
        return Ok(false);
    }
    Ok(true)
}

/// The new commit's id, or `None` when there was nothing to commit.
fn commit(
    dir: &Path,
    cwd: &str,
    expected: Option<&str>,
    subject: &str,
    body: &str,
    emit: &mut dyn FnMut(Value),
) -> Result<Option<String>, Value> {
    if !stage(dir, cwd)? {
        return Ok(None);
    }
    // Staging can take a while, and another client may switch the checkout meanwhile.
    require_branch(dir, cwd, expected)?;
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

/// Creates and checks out a branch named after the commit, from where the checkout stands.
fn feature_branch(
    dir: &Path,
    cwd: &str,
    subject: &str,
    created: &mut Option<String>,
) -> Result<String, Value> {
    const STEP: &str = "GitVcsDriver.createRef";
    let step_refused = |detail: String| json!({"_tag":"GitManagerError","operation":"runFeatureBranchStep","cwd":cwd,"detail":detail});
    let stands_at = || -> Result<(Option<String>, Option<String>), Value> {
        let branch = head(dir, STEP)?;
        let start = match &branch {
            Some(branch) => Some(format!("refs/heads/{branch}")),
            None => {
                let commit = git(dir, &["rev-parse", "--verify", "--quiet", "HEAD"], STEP)?;
                (commit.0 == 0).then(|| commit.1.trim().to_owned())
            }
        };
        Ok((branch, start))
    };
    let before = stands_at()?;
    if !stage(dir, cwd)? {
        return Err(step_refused(
            "Cannot create a feature branch because there are no changes to commit.".into(),
        ));
    }
    let listed = git(
        dir,
        &[
            "branch",
            "--list",
            "--no-column",
            "--format=%(refname:lstrip=2)",
        ],
        "GitVcsDriver.listLocalBranchNames",
    )?;
    let name = git_branch_name::unused(listed.1.lines(), subject);
    // Another client may switch the checkout while this one stages.
    if stands_at()? != before {
        let was = before.0.as_deref().unwrap_or("The starting commit");
        return Err(step_refused(format!(
            "{was} is no longer checked out at {cwd}. Nothing was changed."
        )));
    }
    let mut args = vec!["branch", "--", name.as_str()];
    args.extend(before.1.as_deref());
    let made = git(dir, &args, STEP)?;
    if made.0 != 0 {
        return Err(failed(STEP, cwd, &made));
    }
    const SWITCH: &str = "GitVcsDriver.switchRef.checkout";
    let switched = git(dir, &["checkout", &name], SWITCH)?;
    // A failing post-checkout hook can leave HEAD on the new branch.
    if head(dir, STEP)?.as_deref() == Some(name.as_str()) {
        *created = Some(name.clone());
    }
    if switched.0 != 0 {
        return Err(failed(SWITCH, cwd, &switched));
    }
    Ok(name)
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
