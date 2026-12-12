//! `git.runStackedAction`: commits everything or the chosen files with the client's message or a
//! generated one, on a new feature branch if asked, then pushes and opens a GitHub pull request.
//! Any other request fails before it changes the repository.

use super::git_message::{self, Staged};
use super::git_vcs::{
    default_branch, git_cmd, git_cmd_env, git_cmd_input, git_error, git_run, vcs_refresh_status,
};
use super::{git_branch_name, git_create_pr, git_pr, git_push};
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

const COMMIT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const SHORT_SHA_LENGTH: usize = 7;
const TOAST_DESCRIPTION_MAX: usize = 72;
const PROGRESS_TEXT_MAX: usize = 500;
const PATHSPEC_STDIN: [&str; 2] = ["--pathspec-from-file=-", "--pathspec-file-nul"];
const INDEX_SYNC_FAILED: &str =
    "Git could not update its index after the commit. Check git status before your next commit.";

/// The files the client chose to commit.
struct Selection(Vec<String>);

impl Selection {
    /// Input for `PATHSPEC_STDIN`. Status paths are repository-relative, while the working
    /// directory can be a subdirectory.
    fn pathspecs<'a>(files: impl Iterator<Item = &'a String>) -> Vec<u8> {
        files
            .flat_map(|file| format!(":(top,literal){file}\0").into_bytes())
            .collect()
    }

    fn stdin(&self) -> Vec<u8> {
        Self::pathspecs(self.0.iter())
    }

    /// Whether `file` is chosen itself or sits under a chosen directory.
    fn holds(&self, file: &str) -> bool {
        let chosen = |path: &str| self.0.iter().any(|chosen| chosen == path);
        chosen(file) || parents(file).any(chosen)
    }
}

fn parents(file: &str) -> impl Iterator<Item = &str> {
    file.match_indices('/').map(|(slash, _)| &file[..slash])
}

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
    } else if error["_tag"] == "TextGenerationError" {
        format!(
            "Text generation failed in {}: {}",
            text("operation"),
            text("detail")
        )
    } else if error["_tag"] == "SourceControlProviderError" {
        format!(
            "Source control provider {} failed in {}: {}",
            text("provider"),
            text("operation"),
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
pub(super) fn run(
    state: &Path,
    project: Option<&str>,
    payload: &Value,
    publish: &mut dyn FnMut(Value),
) -> Result<(), Value> {
    let mut emit = |mut event: Value| {
        for key in ["actionId", "cwd", "action"] {
            event[key] = payload[key].clone();
        }
        publish(event);
    };
    let mut phase = Value::Null;
    let mut created = None;
    let writer = Writer { state, project };
    stacked(&writer, payload, &mut emit, &mut phase, &mut created).inspect_err(|error| {
        let mut event = json!({"kind":"action_failed","phase":phase,"message":message_of(error)});
        if let Some(branch) = &created {
            event["createdBranch"] = branch.as_str().into();
        }
        emit(event);
    })
}

/// Where generated messages get their settings.
struct Writer<'a> {
    state: &'a Path,
    project: Option<&'a str>,
}

fn stacked(
    writer: &Writer,
    payload: &Value,
    emit: &mut dyn FnMut(Value),
    phase: &mut Value,
    created: &mut Option<String>,
) -> Result<(), Value> {
    let cwd = payload["cwd"].as_str().map_or("", str::trim);
    let mut message = payload["commitMessage"]
        .as_str()
        .map(|message| message.replace("\r\n", "\n").trim().to_owned())
        .unwrap_or_default();
    let action = payload["action"].as_str().unwrap_or("");
    let wants_commit = matches!(action, "commit" | "commit_push" | "commit_push_pr");
    let wants_pr = matches!(action, "create_pr" | "commit_push_pr");
    let mut wants_push = matches!(action, "push" | "commit_push" | "commit_push_pr");
    if !(wants_commit || wants_push || wants_pr) {
        return Err(refused(cwd, "Unknown git action."));
    }
    let selection = match &payload["filePaths"] {
        Value::Null => None,
        files => Some(Selection(
            serde_json::from_value::<Vec<String>>(files.clone())
                .ok()
                .filter(|files| !files.is_empty() && files.iter().all(|file| !file.is_empty()))
                .ok_or_else(|| refused(cwd, "Choose at least one file to commit."))?,
        )),
    };
    let dir = Path::new(cwd);
    let inside = git(
        dir,
        &["rev-parse", "--is-inside-work-tree"],
        "GitVcsDriver.statusDetails",
    )?;
    if inside.0 != 0 {
        return Err(failed("GitVcsDriver.statusDetails", cwd, &inside));
    }
    if wants_pr {
        if !git_create_pr::supported(dir) {
            return Err(refused(
                cwd,
                "This server can only open pull requests on GitHub.",
            ));
        }
        wants_push = wants_push
            || git_create_pr::needs_push(dir, head(dir, "GitVcsDriver.statusDetails")?);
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
        wants_pr.then_some("pr"),
    ]
    .into_iter()
    .flatten()
    .collect();
    emit(json!({"kind":"action_started","phases":phases}));
    if wants_push && !feature && head(dir, "GitVcsDriver.statusDetails")?.is_none() {
        return Err(refused(cwd, "Cannot push from detached HEAD."));
    }
    if wants_pr && !feature && head(dir, "GitVcsDriver.statusDetails")?.is_none() {
        return Err(refused(
            cwd,
            "Cannot create a pull request from detached HEAD.",
        ));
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
        let generate = message.is_empty();
        let mut suggest = |current: Option<&str>, staged: &Staged| -> Result<String, Value> {
            if !generate {
                return Ok(message.lines().next().unwrap_or("").trim().to_owned());
            }
            let Writer { state, project } = *writer;
            let written = git_message::generate(state, project, dir, current, staged, true)?;
            message = formatted(&written);
            Ok(written.branch.unwrap_or(written.subject))
        };
        let name = feature_branch(
            dir,
            cwd,
            selection.as_ref(),
            generate,
            &mut suggest,
            created,
        )?;
        branch = json!({"status":"created","name":name});
    }
    let current = head(dir, "GitVcsDriver.statusDetails")?;
    // A stale or missing origin/HEAD hides the default branch, so check before anything is
    // committed or pushed to it.
    if wants_pr
        && !feature
        && let Some(current) = current.as_deref()
    {
        git_create_pr::require_head_is_not_base(writer.state, dir, cwd, current)?;
    }
    let mut committed = skipped.clone();
    let mut sync_failed = false;
    if wants_commit {
        *phase = "commit".into();
        let mut ready = true;
        if message.is_empty() {
            emit(json!({
                "kind":"phase_started","phase":"commit","label":"Generating commit message...",
            }));
            match staged_changes(dir, cwd, selection.as_ref(), true)? {
                Some(staged) => {
                    let current = head(dir, "GitVcsDriver.statusDetails")?;
                    let Writer { state, project } = *writer;
                    let current = current.as_deref();
                    let written =
                        git_message::generate(state, project, dir, current, &staged, false)?;
                    message = formatted(&written);
                }
                None => ready = false,
            }
        }
        committed = json!({"status":"skipped_no_changes"});
        if ready {
            emit(json!({"kind":"phase_started","phase":"commit","label":"Committing..."}));
            let (subject, body) = message.split_once('\n').unwrap_or((message.as_str(), ""));
            let (subject, body) = (subject.trim(), body.trim());
            let text = (subject, body);
            if let Some((sha, failed)) = commit(dir, cwd, expected, text, selection.as_ref(), emit)?
            {
                sync_failed = failed;
                committed = json!({"status":"created","commitSha":sha,"subject":subject});
            }
        }
    }
    let mut push = skipped.clone();
    if wants_push {
        emit(json!({"kind":"phase_started","phase":"push","label":"Pushing..."}));
        *phase = "push".into();
        // The request is opened for the pushed branch, so push it by name.
        let pushed = expected.or(current.as_deref().filter(|_| wants_pr));
        push = git_push::push_current_branch(dir, pushed)?;
    }
    let mut pr = skipped.clone();
    if wants_pr {
        emit(json!({"kind":"phase_started","phase":"pr","label":"Preparing PR..."}));
        *phase = "pr".into();
        let Writer { state, project } = *writer;
        pr = git_create_pr::open(state, project, dir, cwd, current.as_deref(), &push, emit)?;
    }
    let mut toast = toast(dir, action, &committed, &push, &pr);
    if sync_failed {
        toast["description"] = INDEX_SYNC_FAILED.into();
    }
    emit(json!({"kind":"action_finished","result":{
        "action":action,"branch":branch,"commit":committed,"push":push,"pr":pr,
        "toast":toast,
    }}));
    Ok(())
}

fn formatted(message: &git_message::Message) -> String {
    if message.body.is_empty() {
        message.subject.clone()
    } else {
        format!("{}\n\n{}", message.subject, message.body)
    }
}

/// Node's completion toast: what happened, and the next step to offer.
fn toast(dir: &Path, action: &str, commit: &Value, push: &Value, pr: &Value) -> Value {
    let sha = commit["commitSha"]
        .as_str()
        .map(|sha| &sha[..sha.len().min(SHORT_SHA_LENGTH)]);
    let pushed = push["status"] == "pushed";
    if pr["status"] == "created" || pr["status"] == "opened_existing" {
        return pr_toast(pr);
    }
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

fn pr_toast(pr: &Value) -> Value {
    let number = pr["number"]
        .as_u64()
        .map_or_else(String::new, |number| format!(" #{number}"));
    let verb = if pr["status"] == "created" {
        "Created"
    } else {
        "Opened"
    };
    let mut toast = json!({"title":format!("{verb} PR{number}"),"cta":{"kind":"none"}});
    if let Some(title) = pr["title"].as_str() {
        toast["description"] = truncated(title).into();
    }
    if let Some(url) = pr["url"].as_str() {
        toast["cta"] = json!({"kind":"open_pr","label":"View PR","url":url});
    }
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

/// Stages the chosen files, or everything; false when that leaves nothing to commit.
fn stage(dir: &Path, cwd: &str, selection: Option<&Selection>) -> Result<bool, Value> {
    const STAGE: &str = "GitVcsDriver.commit.addSelected";
    let staged = |output: Output| output.0 != 0;
    if let Some(selection) = selection {
        // Staging an empty result would overwrite what is already staged, so try a scratch index.
        if staged(git(dir, &["diff", "--cached", "--quiet"], STAGE)?)
            && staged_changes(dir, cwd, Some(selection), false)?.is_none()
        {
            return Ok(false);
        }
        return stage_selected(dir, cwd, selection);
    }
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
    // Staging an empty result would overwrite what is already staged, so try a scratch index.
    if !merging
        && staged(git(dir, &["diff", "--cached", "--quiet"], STAGE)?)
        && staged_changes(dir, cwd, None, false)?.is_none()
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

/// Puts the chosen files' changes in the index; false when they hold none.
fn stage_selected(dir: &Path, cwd: &str, selection: &Selection) -> Result<bool, Value> {
    refuse_in_progress(dir, cwd)?;
    let stdin = selection.stdin();
    let run = |args: &[&str], operation: &str| {
        git_cmd_input(dir, &[args, &PATHSPEC_STDIN].concat(), Some(&stdin))
            .map_err(|e| git_error(operation, "git", cwd, &e, None))
    };
    // A deletion already staged no longer matches `git add` unless its index entry is restored.
    for (args, operation) in [
        (&["reset", "--quiet"][..], "GitVcsDriver.commit.reset"),
        (&["add", "-A"][..], "GitVcsDriver.commit.addSelected"),
    ] {
        let output = run(args, operation)?;
        if output.0 != 0 {
            return Err(failed(operation, cwd, &output));
        }
    }
    const STAGED: &str = "GitVcsDriver.commit.stagedChanges";
    let dry_run = [
        "commit",
        "--dry-run",
        "--short",
        "--untracked-files=no",
        "--only",
    ];
    let output = run(&dry_run, STAGED)?;
    match output.0 {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(failed(STAGED, cwd, &output)),
    }
}

/// Like `git commit --only`, refuses a partial commit before `reset` can discard the state of an
/// unfinished merge, cherry-pick or revert.
fn refuse_in_progress(dir: &Path, cwd: &str) -> Result<(), Value> {
    const STEP: &str = "GitVcsDriver.commit.mergeHead";
    for (head, operation) in [
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        // A conflicted `cherry-pick --no-commit` of several commits writes only the sequencer.
        ("sequencer", "cherry-pick or revert"),
    ] {
        let path = git(dir, &["rev-parse", "--git-path", head], STEP)?;
        let mut found = dir.join(path.1.trim()).exists();
        // Reftable keeps these two as refs, with no file of their own.
        if !found && matches!(head, "CHERRY_PICK_HEAD" | "REVERT_HEAD") {
            let args = [
                "-c",
                "core.warnAmbiguousRefs=false",
                "rev-parse",
                "--verify",
                "--quiet",
                "--symbolic-full-name",
                head,
            ];
            found = git(dir, &args, STEP)?.1.trim() == head;
        }
        if found {
            return Err(git_error(
                "GitVcsDriver.commit",
                "git commit",
                cwd,
                &format!(
                    "Cannot commit selected files during a {operation}. Commit all files to \
                     finish the {operation}."
                ),
                None,
            ));
        }
    }
    Ok(())
}

/// The new commit's id, and whether the index could not be brought up to date with it. `None`
/// when there was nothing to commit.
fn commit(
    dir: &Path,
    cwd: &str,
    expected: Option<&str>,
    (subject, body): (&str, &str),
    selection: Option<&Selection>,
    emit: &mut dyn FnMut(Value),
) -> Result<Option<(String, bool)>, Value> {
    if !stage(dir, cwd, selection)? {
        return Ok(None);
    }
    // Staging can take a while, and another client may switch the checkout meanwhile.
    require_branch(dir, cwd, expected)?;
    let mut args = vec!["commit", "-m", subject];
    if !body.is_empty() {
        args.extend(["-m", body]);
    }
    let stdin = selection.map(Selection::stdin);
    if selection.is_some() {
        args.splice(0..0, ["-c", "core.abbrev=no"]);
        args.push("--only");
        args.extend(PATHSPEC_STDIN);
    }
    const COMMIT: &str = "GitVcsDriver.commit.commit";
    let committed = git_run(dir, &args, stdin.as_deref(), None, COMMIT_TIMEOUT)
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
    // Git prints the commit it created even when a post-commit hook has already moved HEAD.
    let mut printed = committed.1.lines().filter_map(printed_commit);
    let created = selection
        .and(printed.next())
        .filter(|_| printed.next().is_none());
    let args: &[&str] = match created {
        Some(sha) => &["rev-list", "--parents", "-1", sha, "--"],
        None => &["rev-parse", "--verify", "HEAD"],
    };
    let head = git(dir, args, COMMIT)?;
    if head.0 != 0 {
        return Err(failed(COMMIT, cwd, &head));
    }
    let mut ids = head.1.split_whitespace();
    let sha = ids.next().unwrap_or("").to_owned();
    let parent = ids.next();
    // The commit is already recorded, so a failed sync is reported, not raised.
    let sync_failed = selection.is_some_and(|selection| {
        let created = created.map(|_| (sha.as_str(), parent));
        sync_index(dir, cwd, selection, created).is_err()
    });
    Ok(Some((sha, sync_failed)))
}

/// The full id in a `[branch <id>] subject` line.
fn printed_commit(line: &str) -> Option<&str> {
    let line = line.strip_prefix('[')?;
    line.match_indices(']').find_map(|(end, _)| {
        let id = line[..end].rsplit_once(' ')?.1;
        let rest = &line[end + 1..];
        (matches!(id.len(), 40 | 64)
            && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            && (rest.is_empty() || rest.starts_with(' ')))
        .then_some(id)
    })
}

/// `commit --only` commits from a temporary index, so the real one has to follow. A hook can add
/// files of its own to the commit; those that did not already differ in the real index follow too.
fn sync_index(
    dir: &Path,
    cwd: &str,
    selection: &Selection,
    created: Option<(&str, Option<&str>)>,
) -> Result<(), Value> {
    const SYNC: &str = "GitVcsDriver.commit.syncSelectedIndex";
    let reset = |stdin: Vec<u8>| -> Result<(), Value> {
        let args = [&["reset", "--quiet", "HEAD"][..], &PATHSPEC_STDIN].concat();
        let output = git_cmd_input(dir, &args, Some(&stdin))
            .map_err(|e| git_error(SYNC, "git", cwd, &e, None))?;
        match output.0 {
            0 => Ok(()),
            _ => Err(failed(SYNC, cwd, &output)),
        }
    };
    let Some((sha, parent)) = created else {
        return reset(selection.stdin());
    };
    let checked = |args: &[&str]| -> Result<String, Value> {
        let output = git(dir, args, SYNC)?;
        match output.0 {
            0 => Ok(output.1),
            _ => Err(failed(SYNC, cwd, &output)),
        }
    };
    let base = match parent {
        Some(parent) => parent.to_owned(),
        // `git` runs with no input, which is the empty tree.
        None => checked(&["hash-object", "-t", "tree", "--stdin"])?
            .trim()
            .to_owned(),
    };
    // Paths that differ between `from` and `to`, or between `from` and the index.
    let names = |from: &str, to: Option<&str>| -> Result<Vec<String>, Value> {
        let mut args = vec![
            "-c",
            "diff.relative=false",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--name-only",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
        ];
        if to.is_none() {
            args.push("--cached");
        }
        args.push(from);
        args.extend(to);
        args.push("--");
        Ok(checked(&args)?
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect())
    };
    let mut extra = names(&base, Some(sha))?;
    extra.retain(|file| !selection.holds(file));
    if extra.is_empty() {
        return reset(selection.stdin());
    }
    let current = checked(&["rev-parse", "--verify", "HEAD"])?;
    let current = current.trim();
    let mut excluded = Vec::new();
    if current != sha {
        if git(dir, &["merge-base", "--is-ancestor", sha, current], SYNC)?.0 != 0 {
            return reset(selection.stdin());
        }
        excluded = names(sha, Some(current))?;
    }
    let staged = names(&base, None)?;
    excluded.extend(staged.into_iter().filter(|file| !selection.holds(file)));
    // A hook can replace a directory with a file, or the other way round.
    let taken: Vec<&str> = excluded.iter().flat_map(|file| parents(file)).collect();
    extra.retain(|file| {
        !excluded.contains(file)
            && !taken.contains(&file.as_str())
            && !parents(file).any(|dir| excluded.iter().any(|other| other == dir))
    });
    reset(Selection::pathspecs(selection.0.iter().chain(&extra)))
}

/// Creates and checks out a branch named after the commit, from where the checkout stands.
fn feature_branch(
    dir: &Path,
    cwd: &str,
    selection: Option<&Selection>,
    describe: bool,
    suggest: &mut dyn FnMut(Option<&str>, &Staged) -> Result<String, Value>,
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
    let Some(staged) = staged_changes(dir, cwd, selection, describe)? else {
        return Err(step_refused(
            "Cannot create a feature branch because there are no changes to commit.".into(),
        ));
    };
    let subject = suggest(before.0.as_deref(), &staged)?;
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
    let name = git_branch_name::unused(listed.1.lines(), &subject);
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

/// What a commit would hold, tried on a scratch index; `None` when it would hold nothing.
/// `describe` asks for the summary and patch a message is written from.
fn staged_changes(
    dir: &Path,
    cwd: &str,
    selection: Option<&Selection>,
    describe: bool,
) -> Result<Option<Staged>, Value> {
    const SCRATCH: &str = "GitVcsDriver.prepareCommitContext";
    let io = |e: std::io::Error| git_error(SCRATCH, "git", cwd, &e.to_string(), None);
    let scratch = tempfile::tempdir().map_err(io)?;
    let copy = scratch.path().join("index");
    let run = |args: &[&str], stdin: Option<&[u8]>| {
        git_cmd_env(dir, args, stdin, Some(&copy))
            .map_err(|e| git_error(SCRATCH, "git", cwd, &e, None))
    };
    let checked = |args: &[&str], stdin: Option<&[u8]>| -> Result<(), Value> {
        let args = [&["-c", "core.splitIndex=false"][..], args].concat();
        let output = run(&args, stdin)?;
        match output.0 {
            0 => Ok(()),
            _ => Err(failed(SCRATCH, cwd, &output)),
        }
    };
    match selection {
        None => {
            let unmerged = git(dir, &["diff", "--name-only", "--diff-filter=U"], SCRATCH)?;
            if !unmerged.1.trim().is_empty() {
                return Err(refused(
                    cwd,
                    "Resolve and stage the conflicted files before committing.",
                ));
            }
            let path = git(dir, &["rev-parse", "--git-path", "index"], SCRATCH)?;
            let index = dir.join(path.1.trim());
            // A new repository has no index yet.
            if index.exists() {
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
            }
            checked(&["add", "-A"], None)?;
        }
        // Only the chosen files count, so start from HEAD rather than the real index.
        Some(selection) => {
            let born = git(dir, &["rev-parse", "--verify", "--quiet", "HEAD"], SCRATCH)?.0 == 0;
            checked(&["read-tree", if born { "HEAD" } else { "--empty" }], None)?;
            let add = [&["add", "-A"][..], &PATHSPEC_STDIN].concat();
            let added = run(&add, Some(&selection.stdin()))?;
            if added.0 != 0 {
                return Err(failed("GitVcsDriver.commit.addSelected", cwd, &added));
            }
        }
    }
    let diff = |args: &[&str]| -> Result<String, Value> {
        let base = ["-c", "diff.relative=false", "diff", "--cached"];
        let output = run(&[&base[..], args].concat(), None)?;
        match output.0 {
            0 => Ok(output.1),
            _ => Err(failed(SCRATCH, cwd, &output)),
        }
    };
    let summary = diff(&["--name-status"])?.trim().to_owned();
    // Like `git commit`, a merge resolved to HEAD's tree still records its merge commit.
    let merge_head = ["rev-parse", "--quiet", "--verify", "MERGE_HEAD"];
    if summary.is_empty() && git(dir, &merge_head, SCRATCH)?.0 != 0 {
        return Ok(None);
    }
    let patch = if describe {
        diff(&[
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--patch",
            "--minimal",
        ])?
    } else {
        String::new()
    };
    Ok(Some(Staged { summary, patch }))
}
