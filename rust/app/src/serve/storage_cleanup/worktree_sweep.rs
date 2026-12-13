//! Node's `cleanWorktrees`: which folders a sweep removes and why the rest stay. Not here:
//! measuring sizes, and sweeping again when a session stops.

use super::{
    leftovers, orphans,
    runtime_guards::{activity, busy_reason, thread_idle},
    task_folder_removal::{self, Verdict},
    worktree_checks::{
        branch_changed, holds_any, key, local_changes, managed_roots, nested_repository, output,
        path_reason, real, resolve_path, run, submodules,
    },
    worktree_owner::{owner, settlement_chain},
    worktree_removal::{
        self, Candidate, Checkout, blocked, evidence, has_git_file, path_key, project_roots,
    },
    worktree_rules::{self, Facts, Rules},
    worktree_shipped::{Remotes, Worktree, shipped},
};
use crate::serve::{layout_commands::Asked, shell, terminal::Manager};
use chrono::DateTime;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

const SETTLE_SCRIPT_GRACE_MS: i64 = 60_000;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Reads a branch's pull request from a checkout, told the default branch.
pub(super) type PullRequest<'a> =
    &'a mut dyn FnMut(&Path, &str, &str) -> std::result::Result<Value, String>;

/// A thread that stores a worktree path, deleted ones included.
struct Stored {
    thread: Value,
    deleted: bool,
    project: String,
    project_root: Option<PathBuf>,
    path: String,
}

enum Outcome {
    /// Nothing to say: no rule applies, the folder is gone, or its entries are already written.
    Silent,
    Kept(String),
    Removed(String),
}

struct Sweep<'a> {
    state: &'a Path,
    terminals: &'a Manager,
    settings: Value,
    roots: Vec<PathBuf>,
    scratch: Option<PathBuf>,
    remotes: Remotes,
    entries: Vec<Value>,
    now_ms: i64,
}

fn id(thread: &Value) -> &str {
    thread["id"].as_str().unwrap_or("")
}

fn millis(value: &Value) -> Option<i64> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|at| at.timestamp_millis())
}

fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn stored(db: &Connection) -> Result<Vec<Stored>> {
    let mut statement = db.prepare(
        "SELECT t.thread_id, t.project_id, t.title, t.payload_json, t.deleted_at IS NOT NULL,
                (SELECT p.workspace_root FROM projection_projects p
                 WHERE p.project_id=t.project_id
                   AND (t.deleted_at IS NOT NULL OR p.deleted_at IS NULL))
         FROM orchestration_v2_projection_threads t
         WHERE json_extract(t.payload_json,'$.worktreePath') IS NOT NULL
         ORDER BY t.created_at, t.thread_id",
    )?;
    let mut rows = statement.query([])?;
    let mut threads = Vec::new();
    while let Some(row) = rows.next()? {
        let mut thread: Value = serde_json::from_str(&row.get::<_, String>(3)?)?;
        let project: String = row.get(1)?;
        thread["id"] = row.get::<_, String>(0)?.into();
        thread["projectId"] = project.clone().into();
        thread["title"] = row.get::<_, String>(2)?.into();
        let Some(path) = thread["worktreePath"].as_str().map(str::to_owned) else {
            continue;
        };
        threads.push(Stored {
            thread,
            deleted: row.get(4)?,
            project,
            project_root: row.get::<_, Option<String>>(5)?.map(PathBuf::from),
            path,
        });
    }
    Ok(threads)
}

fn column(db: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut statement = db.prepare(sql)?;
    let values = statement
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(values)
}

/// The folders worktrees are cleaned up in, and restored into.
pub(crate) fn managed_worktree_roots(state: &Path) -> Result<Vec<PathBuf>> {
    let settings = worktree_rules::settings(state)?;
    let base = state.parent().ok_or("the state folder has no parent")?;
    let configured: Vec<&str> = std::iter::once(&settings["worktreesDirectory"])
        .chain(
            settings["previousWorktreesDirectories"]
                .as_array()
                .into_iter()
                .flatten(),
        )
        .filter_map(Value::as_str)
        .collect();
    let home = std::env::home_dir().ok_or("there is no home directory")?;
    Ok(managed_roots(
        &base.join("worktrees"),
        &configured,
        &home,
        base,
    ))
}

/// The folders a sweep removes or keeps, as report entries. `state` is the server's state folder.
pub(super) fn worktrees(
    state: &Path,
    terminals: &Manager,
    pull_request: PullRequest,
    now_ms: i64,
) -> Result<Vec<Value>> {
    let settings = worktree_rules::settings(state)?;
    if !worktree_rules::any_enabled(&settings) {
        return Ok(Vec::new());
    }
    let base = state.parent().ok_or("the state folder has no parent")?;
    let roots = managed_worktree_roots(state)?;
    let db = shell::open(state)?;
    let threads = stored(&db)?;
    let mut sweep = Sweep {
        state,
        terminals,
        roots,
        scratch: real(&base.join("scratch")).ok(),
        remotes: Remotes::default(),
        entries: Vec::new(),
        now_ms,
        settings,
    };

    let mut live: BTreeMap<PathBuf, Vec<&Stored>> = BTreeMap::new();
    let mut deleted: BTreeMap<PathBuf, Vec<&Stored>> = BTreeMap::new();
    for thread in &threads {
        let at = path_key(&thread.path);
        if !thread.deleted {
            live.entry(at).or_default().push(thread);
        } else if thread.project_root.is_some()
            // A deleted thread without a branch owns only a scratch folder.
            && (thread.thread["branch"].is_string() || sweep.in_scratch(&at))
        {
            deleted.entry(at).or_default().push(thread);
        }
    }
    let mut candidates: Vec<(&Stored, &[&Stored])> = Vec::new();
    for (at, group) in &live {
        let shells: Vec<&Value> = group.iter().map(|member| &member.thread).collect();
        // A deleted thread still owns the worktree its remaining subagents share.
        let gone = deleted.get(at).and_then(|gone| {
            gone.iter().find(|gone| {
                let mut members = shells.clone();
                members.push(&gone.thread);
                worktree_rules::resolve(&sweep.settings, Some(&gone.project)).on_delete
                    && owner(&members).is_some_and(|owner| id(owner) == id(&gone.thread))
            })
        });
        let picked = gone.copied().unwrap_or_else(|| {
            let owner = owner(&shells).map(id);
            group
                .iter()
                .find(|member| Some(id(&member.thread)) == owner)
                .copied()
                .unwrap_or(group[0])
        });
        candidates.push((picked, group));
    }
    for (at, gone) in &deleted {
        if !live.contains_key(at) {
            candidates.extend(gone.iter().map(|gone| (*gone, [].as_slice())));
        }
    }

    for (picked, group) in candidates {
        let mut entry = json!({"kind":"worktree","outcome":"kept","reason":"",
            "path":resolve_path(Path::new(&picked.path), ""),"projectPath":picked.project_root,
            "threadId":picked.thread["id"],"threadTitle":picked.thread["title"],
            "bytes":null,"files":null});
        let (outcome, reason) = match sweep.consider(&db, picked, group, &entry, &mut *pull_request)
        {
            Ok(Outcome::Silent) => continue,
            Ok(Outcome::Kept(reason)) => ("kept", reason),
            Ok(Outcome::Removed(reason)) => ("removed", reason),
            Err(error) => ("failed", error.to_string()),
        };
        entry["outcome"] = outcome.into();
        // Node reports a failure's text as the error gave it.
        entry["reason"] = if outcome == "failed" {
            reason.into()
        } else {
            sentence(&reason).into()
        };
        sweep.entries.push(entry);
    }

    let referenced: Vec<PathBuf> = threads.iter().map(|thread| (&thread.path).into()).collect();
    let projects: Vec<PathBuf> = column(&db, "SELECT workspace_root FROM projection_projects")?
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let unused = orphans::report(
        &sweep.roots,
        sweep.scratch.as_deref(),
        &referenced,
        &projects,
        SystemTime::now(),
    );
    sweep
        .entries
        .extend(unused.into_iter().map(|(path, reason)| {
            json!({"kind":"worktree","outcome":"kept","reason":reason,"path":path,
            "projectPath":null,"threadId":null,"threadTitle":null,"bytes":null,"files":null})
        }));
    Ok(sweep.entries)
}

impl Sweep<'_> {
    /// Whether the folder `at` sits directly in the scratch root.
    fn in_scratch(&self, at: &Path) -> bool {
        self.scratch.as_ref().is_some_and(|scratch| {
            at.parent()
                .is_some_and(|parent| key(parent) == key(scratch))
        })
    }

    fn consider(
        &mut self,
        db: &Connection,
        picked: &Stored,
        group: &[&Stored],
        entry: &Value,
        pull_request: PullRequest,
    ) -> Result<Outcome> {
        let (state, now_ms) = (self.state, self.now_ms);
        let rules = worktree_rules::resolve(&self.settings, Some(&picked.project));
        if !rules.enabled() {
            return Ok(Outcome::Silent);
        }
        let worktree = resolve_path(Path::new(&picked.path), "");
        let record = crate::project_cli::task_folder(db, &worktree)?;
        // Terminals, sessions and projects anywhere in a task folder protect all of it.
        let guarded = record["root"]
            .as_str()
            .map_or_else(|| worktree.clone(), PathBuf::from);
        match guarded.try_exists() {
            Ok(true) => {}
            Ok(false) => return Ok(Outcome::Silent),
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
                return Ok(Outcome::Silent);
            }
            Err(error) => return Err(error.into()),
        }
        let keep = |reason: &str| Ok(Outcome::Kept(reason.to_owned()));
        if picked.deleted && !rules.on_delete {
            return keep("no rules apply");
        }

        // Read before the threads, so whatever changes after this point cancels the removal.
        let evidence = evidence(state, &worktree, id(&picked.thread), picked.deleted, now_ms)?;
        let ids = column(
            db,
            "SELECT thread_id FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL",
        )?;
        let rows = shell::activity_rows(db, &ids)?;
        let by_id: HashMap<&str, &Value> = rows.iter().map(|row| (id(row), row)).collect();
        let bound: Vec<&Value> = group
            .iter()
            .filter_map(|member| by_id.get(id(&member.thread)).copied())
            .collect();
        let thread = if picked.deleted {
            Some(&picked.thread)
        } else {
            by_id.get(id(&picked.thread)).copied()
        };
        // The age, idle and branch checks below read `group`, listed when the sweep began.
        let listed: Vec<&str> = group.iter().map(|member| id(&member.thread)).collect();
        let complete = bound.len() == group.len() && evidence.lists(&listed);
        let Some(thread) = thread.filter(|_| complete) else {
            return keep("thread activity or shared worktree changed since check");
        };
        let mut members = bound.clone();
        if picked.deleted {
            members.push(thread);
        }
        if members.len() > 1 && owner(&members).is_none() {
            return keep(&format!("shared by {} threads", members.len()));
        }
        let Some(project_root) = picked.project_root.as_deref() else {
            return keep("project is unavailable");
        };
        let auto_resume = self.settings["autoResumeLimitedThreads"] == true;
        let snooze = self.settings["snoozeLimitedThreads"] == true;
        if !bound
            .iter()
            .all(|member| thread_idle(member, now_ms, auto_resume, snooze))
        {
            return keep("thread is running or has pending work");
        }
        let branch = thread["branch"].as_str();
        let scratch = branch.is_none() && self.in_scratch(&path_key(&picked.path));
        if branch.is_none() && !scratch {
            return keep("thread has no branch");
        }
        if bound
            .iter()
            .any(|member| member["branch"] != thread["branch"])
        {
            return keep("a subagent thread's branch differs from this worktree's branch");
        }
        if let Some(reason) = busy_reason(state, &guarded, self.terminals, now_ms) {
            return keep(&reason);
        }

        let chain = if picked.deleted {
            Vec::new()
        } else {
            settlement_chain(thread, &by_id, now_ms, auto_resume, snooze)
        };
        let activity_ms = bound.iter().filter_map(|member| activity(member)).max();
        if bound.iter().chain(chain.iter().skip(1)).any(|member| {
            !member["settledAt"].is_null()
                && millis(&member["updatedAt"])
                    .max(activity_ms)
                    .is_none_or(|at| now_ms - at < SETTLE_SCRIPT_GRACE_MS)
        }) {
            return keep("settled moments ago");
        }
        let settled = chain.last().copied();
        let facts = Facts {
            deleted: picked.deleted,
            archived: !thread["archivedAt"].is_null(),
            activity_ms: activity_ms.unwrap_or(0),
            settled_at_ms: settled.and_then(|thread| millis(&thread["settledAt"])),
        };
        let due = worktree_rules::due(&rules, &facts, now_ms);
        let mut candidate = Candidate {
            thread: id(thread).to_owned(),
            project: picked.project.clone(),
            deleted: picked.deleted,
            worktree: worktree.clone(),
            git: None,
            rules,
            evidence,
        };

        // The merge and unchanged rules read Git, which a scratch folder does not have.
        if scratch {
            let Some(reason) = due.removal else {
                let timed = rules.after_days.is_some() || rules.settled_after_days.is_some();
                return keep(if timed {
                    &due.not_due
                } else {
                    "no rules apply"
                });
            };
            let kept =
                worktree_removal::remove(state, self.terminals, &self.roots, &candidate, now_ms)?;
            return Ok(kept.map_or(Outcome::Removed(reason), Outcome::Kept));
        }
        if due.removal.is_none() && !due.unchanged_applies && !rules.on_merge {
            return keep(&due.not_due);
        }
        if !record.is_null() {
            if let Some(reason) = &due.removal {
                return self.task_folder(&record, &candidate, thread, entry, None, reason);
            }
            // The merge and unchanged rules read the thread's branch in the project checkout.
            if record["projectIsWorktree"] != true {
                return keep(&due.not_due);
            }
        }
        let branch = branch.ok_or("thread has no branch")?;
        if let Some(reason) = path_reason(&worktree, &self.roots)? {
            return keep(reason);
        }
        if holds_any(&worktree, &project_roots(state, &picked.project)?) {
            return keep("contains a project checkout");
        }
        if branch_changed(&worktree, Some(branch))? {
            // A deleted owner cannot follow, so its remaining subagents stay on its branch.
            if !picked.deleted
                && let Err(error) = follow_branch(state, &worktree)
            {
                eprintln!(
                    "Failed to reconcile worktree branch at {}: {error}",
                    worktree.display()
                );
            }
            return keep("repository or branch changed");
        }
        let head = run(&worktree, &["rev-parse", "HEAD"])?.trim().to_owned();
        let removal = match due.removal {
            Some(reason) => reason,
            None => {
                let finished =
                    thread["lineage"]["relationshipToParent"] == "subagent" && settled.is_some();
                let parents = finished.then(|| parent_branches(thread, &by_id));
                let subject = Worktree {
                    project_root,
                    path: &worktree,
                    head: &head,
                    branch,
                    unchanged_applies: due.unchanged_applies,
                    parents: parents.as_deref(),
                };
                let lookup = |branch: &str, base: &str| pull_request(&worktree, branch, base);
                match shipped(&subject, &rules, &due.not_due, &mut self.remotes, lookup)? {
                    Ok(reason) => reason.to_owned(),
                    Err(reason) => return Ok(Outcome::Kept(reason)),
                }
            }
        };
        if !record.is_null() {
            return self.task_folder(&record, &candidate, thread, entry, Some(&head), &removal);
        }
        // A full status walks the whole checkout, so only a removable worktree pays for it.
        if let Some(reason) = local_changes(&worktree, rules.keep_when)? {
            return keep(&reason);
        }
        candidate.git = Some(Checkout {
            branch: branch.to_owned(),
            head,
        });
        let admin = leftovers::admin_dir(&worktree)?;
        match worktree_removal::remove(state, self.terminals, &self.roots, &candidate, now_ms) {
            Ok(kept) => Ok(kept.map_or(Outcome::Removed(removal), Outcome::Kept)),
            Err(error) => {
                leftovers::note(state, &admin, entry)?;
                Err(error)
            }
        }
    }

    /// Why anything now protects the task folder at `root`.
    fn held(&self, root: &Path, candidate: &Candidate) -> Result<Option<String>> {
        if holds_any(root, &project_roots(self.state, &candidate.project)?) {
            return Ok(Some("contains a project checkout".into()));
        }
        if let Some(reason) = busy_reason(self.state, root, self.terminals, self.now_ms) {
            return Ok(Some(reason));
        }
        blocked(self.state, self.terminals, candidate, self.now_ms)
    }

    /// `head` is the project checkout's commit the merge or unchanged rule passed; `None` when
    /// age, settling or deletion removes the folder whatever its commits.
    fn task_folder(
        &mut self,
        record: &Value,
        candidate: &Candidate,
        thread: &Value,
        entry: &Value,
        head: Option<&str>,
        removal: &str,
    ) -> Result<Outcome> {
        let root = PathBuf::from(record["root"].as_str().ok_or("task folder has no root")?);
        if let Some(reason) = self.held(&root, candidate)? {
            return Ok(Outcome::Kept(reason));
        }
        let _lease = crate::workspace_lease::acquire(&candidate.worktree);
        if let Some(reason) = self.held(&root, candidate)? {
            return Ok(Outcome::Kept(reason));
        }
        let db = Connection::open_with_flags(
            self.state.join("statev2.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let origin = &thread["linkOrigin"];
        let fenced =
            !origin.is_null() && origin["access"] != "full-access" && origin["adopted"] != true;
        let asked = if fenced {
            Asked::RequestNotPermitted
        } else {
            Asked::Permitted
        };
        let project_path = record["projectPath"].as_str().map(PathBuf::from);
        let mut admins = HashMap::new();
        let result = task_folder_removal::remove(
            &db,
            record,
            candidate.deleted,
            asked,
            |worktree, repository| {
                // Read before anything goes, for a removal that leaves Git's metadata behind.
                if let Ok(admin) = leftovers::admin_dir(worktree) {
                    admins.insert(worktree.to_owned(), admin);
                }
                let shipped_at = head.map(|head| (head, project_path.as_deref() == Some(worktree)));
                self.checkout(worktree, repository, candidate, shipped_at)
                    .unwrap_or_else(|error| Verdict {
                        keep: Some(error.to_string()),
                        force: false,
                    })
            },
        )?;
        for path in result.removed {
            let mut removed = entry.clone();
            removed["path"] = json!(path);
            removed["outcome"] = "removed".into();
            removed["reason"] = sentence(removal).into();
            self.entries.push(removed);
        }
        for (path, reason) in result.kept {
            let mut kept = entry.clone();
            kept["path"] = json!(path);
            kept["reason"] = sentence(&reason).into();
            if let Some(admin) = admins.get(&path) {
                leftovers::note(self.state, admin, &kept)?;
            }
            self.entries.push(kept);
        }
        Ok(Outcome::Silent)
    }

    /// The checks a single worktree passes before removal, for one checkout of a task folder.
    fn checkout(
        &self,
        worktree: &Path,
        repository: &Path,
        candidate: &Candidate,
        shipped_at: Option<(&str, bool)>,
    ) -> Result<Verdict> {
        let rules: &Rules = &candidate.rules;
        let keep = |reason: String| {
            Ok(Verdict {
                keep: Some(reason),
                force: false,
            })
        };
        if let Some(reason) = path_reason(worktree, &self.roots)? {
            return keep(reason.into());
        }
        if branch_changed(worktree, None)? {
            return keep("repository or branch changed".into());
        }
        if let Some(reason) = local_changes(worktree, rules.keep_when)? {
            return keep(reason);
        }
        if let Some((project_head, is_project)) = shipped_at
            && let Some(reason) = unshipped(worktree, repository, project_head, is_project)?
        {
            return keep(reason.into());
        }
        if let Some(reason) = nested_repository(worktree, false)? {
            return keep(reason.into());
        }
        // What follows deletes ignored files under these rules.
        let settings = worktree_rules::settings(self.state)?;
        if worktree_rules::resolve(&settings, Some(&candidate.project)) != *rules {
            return keep("settings changed since check".into());
        }
        let (force, reason) = submodules(worktree, rules.keep_when);
        if reason.is_some() {
            return Ok(Verdict {
                keep: reason,
                force,
            });
        }
        if rules.keep_when == "tracked-changes" && !force && has_git_file(worktree) {
            run(worktree, &["clean", "-ffdx"])?;
        }
        Ok(Verdict {
            keep: if force {
                local_changes(worktree, rules.keep_when)?
            } else {
                None
            },
            force,
        })
    }
}

/// The project checkout passed the rule at `project_head`; any other checkout's commits must be
/// on a remote or on its repository's own branch, or removing it loses them.
fn unshipped(
    worktree: &Path,
    repository: &Path,
    project_head: &str,
    is_project: bool,
) -> Result<Option<&'static str>> {
    let head = run(worktree, &["rev-parse", "HEAD"])?;
    let head = head.trim();
    if is_project {
        return Ok((head != project_head).then_some("commit changed since check"));
    }
    let pushed = run(
        worktree,
        &[
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "--contains",
            head,
            "refs/remotes",
        ],
    )?;
    if !pushed.trim().is_empty() {
        return Ok(None);
    }
    let args = ["merge-base", "--is-ancestor", head, "HEAD"];
    let merged = output(repository, &args, None)?.status.success();
    Ok((!merged).then_some("has commits that are not merged or pushed"))
}

/// Node's `reconcileBranch`: nothing watches an idle worktree, so its threads still record the
/// branch it left. Record the one checked out so the next sweep applies the rules to it.
fn follow_branch(state: &Path, worktree: &Path) -> Result<()> {
    let cwd = std::fs::canonicalize(worktree)?;
    let current = || -> Result<Option<String>> {
        let args = ["symbolic-ref", "--quiet", "--short", "HEAD"];
        let head = output(&cwd, &args, None)?;
        Ok(head
            .status
            .success()
            .then(|| String::from_utf8_lossy(&head.stdout).trim().to_owned()))
    };
    let Some(branch) = current()? else {
        return Ok(());
    };
    let sharing: Vec<Stored> = stored(&shell::open(state)?)?
        .into_iter()
        .filter(|held| {
            !held.deleted
                && held.thread["branch"] != branch.as_str()
                && std::fs::canonicalize(&held.path).is_ok_and(|path| path == cwd)
        })
        .collect();
    if sharing.is_empty() || current()?.as_deref() != Some(branch.as_str()) {
        return Ok(());
    }
    for held in sharing {
        let update = json!({"type":"thread.metadata.update",
            "commandId":format!("storage-cleanup-{}", uuid::Uuid::new_v4()),
            "threadId":held.thread["id"],"branch":branch,
            "expectedBranch":held.thread["branch"],"expectedWorktreePath":held.path});
        if let Err(error) = crate::provider_jobs::dispatch_browser_command(state, &update, || true)
        {
            eprintln!(
                "Worktree branch update was rejected for {}: {error}",
                held.project
            );
        }
    }
    Ok(())
}

/// The branches of the subagent chain above `thread`, nearest first.
fn parent_branches(thread: &Value, by_id: &HashMap<&str, &Value>) -> Vec<String> {
    let mut branches = Vec::new();
    let mut seen = HashSet::from([id(thread)]);
    let mut child = thread;
    while child["lineage"]["relationshipToParent"] == "subagent" {
        let parent = child["lineage"]["parentThreadId"]
            .as_str()
            .and_then(|parent| by_id.get(parent).copied());
        let Some(parent) = parent.filter(|parent| seen.insert(id(parent))) else {
            break;
        };
        child = parent;
        branches.extend(parent["branch"].as_str().map(str::to_owned));
    }
    branches
}

#[cfg(test)]
mod tests {
    use super::super::worktree_checks::AFTER_WALK;
    use super::super::worktree_removal::tests::{NOW, State};
    use super::*;

    fn sweep(state: &State) -> Vec<(String, String)> {
        let base = state.base();
        let mut none = |_: &Path, _: &str, _: &str| Ok(Value::Null);
        worktrees(&base, &Manager::new(&base), &mut none, NOW)
            .unwrap()
            .into_iter()
            .map(|entry| {
                let text = |name: &str| entry[name].as_str().unwrap_or("").to_owned();
                (text("outcome"), text("reason"))
            })
            .collect()
    }

    fn one(outcome: &str, reason: &str) -> Vec<(String, String)> {
        vec![(outcome.to_owned(), reason.to_owned())]
    }

    // The default worktrees folder is beside the state folder, which here is the temp folder.
    fn state() -> State {
        let state = State::new();
        let settings = json!({"storageCleanup":{"worktreeAfterDays":1},
            "worktreesDirectory":state.roots[0]});
        std::fs::write(state.base().join("settings.json"), settings.to_string()).unwrap();
        state
    }

    #[test]
    fn an_old_clean_worktree_goes_and_a_changed_one_stays() {
        let state = state();
        assert_eq!(sweep(&state), one("kept", "Project is unavailable"));
        state.project();
        std::fs::write(state.tree.join("notes"), "x").unwrap();
        assert_eq!(
            sweep(&state),
            one("kept", "Has uncommitted changes (1 file)")
        );
        assert!(state.tree.exists());
        std::fs::remove_file(state.tree.join("notes")).unwrap();
        let removed = sweep(&state);
        assert!(removed[0].1.starts_with("Inactive for "), "{removed:?}");
        assert_eq!(removed[0].0, "removed");
        assert!(!state.tree.exists());
        assert_eq!(sweep(&state), []);
    }

    #[test]
    fn a_thread_that_joins_during_the_sweep_keeps_its_worktree() {
        let state = state();
        state.project();
        let base = state.base();
        let later = state.roots[0].join("zlater");
        let add = [
            "worktree",
            "add",
            "-q",
            "-b",
            "later",
            later.to_str().unwrap(),
        ];
        run(&state.repo, &add).unwrap();
        let payload = json!({"branch":"later","worktreePath":later,"lineage":{"rootThreadId":"u"}});
        State::insert(&base, "u", &payload);
        // A side chat opens and finishes on the second worktree while the first is walked.
        let (side_base, side_tree) = (base.clone(), later.clone());
        AFTER_WALK.set(Some(Box::new(move || {
            let payload = json!({"branch":"later","worktreePath":side_tree,
                "lineage":{"rootThreadId":"u","parentThreadId":"u",
                    "relationshipToParent":"fork","sideChat":true}});
            State::insert(&side_base, "side", &payload);
        })));
        let entries = sweep(&state);
        assert!(later.exists(), "{entries:?}");
        assert_eq!(
            entries[1],
            one(
                "kept",
                "Thread activity or shared worktree changed since check"
            )[0],
            "{entries:?}"
        );
    }

    #[test]
    fn a_task_folder_goes_with_its_checkout_unless_that_has_changes() {
        let state = state();
        state.project();
        let root = state.roots[0].join("folder");
        let (tree, links) = (root.join("app"), root.join("links"));
        std::fs::create_dir_all(&links).unwrap();
        let moved = ["worktree", "move", state.tree.to_str().unwrap()];
        run(
            &state.repo,
            &[&moved[..], &[tree.to_str().unwrap()]].concat(),
        )
        .unwrap();
        let db = Connection::open(state.base().join("statev2.sqlite")).unwrap();
        db.execute(
            "UPDATE orchestration_v2_projection_threads
             SET payload_json=json_set(payload_json,'$.worktreePath',?1)",
            [root.to_str().unwrap()],
        )
        .unwrap();
        let repositories = json!([{"worktreePath":tree,"repositoryPath":state.repo}]);
        db.execute(
            "INSERT INTO task_folders (root,real_root,project_id,project_root,anchor,
               project_path,project_is_worktree,repositories_json,created_at)
             VALUES (?1,?1,'p',?2,?2,?3,0,?4,'2026-12-10T00:00:00.000Z')",
            [
                root.to_str().unwrap(),
                state.repo.to_str().unwrap(),
                links.to_str().unwrap(),
                &repositories.to_string(),
            ],
        )
        .unwrap();
        std::fs::write(tree.join("notes"), "x").unwrap();
        let kept = sweep(&state);
        assert!(
            kept.contains(&one("kept", "Has uncommitted changes (1 file)")[0]),
            "{kept:?}"
        );
        assert!(tree.join("notes").exists());
        std::fs::remove_file(tree.join("notes")).unwrap();
        let removed = sweep(&state);
        assert!(
            removed.iter().all(|(outcome, _)| outcome == "removed"),
            "{removed:?}"
        );
        assert!(!root.exists(), "{removed:?}");
    }

    #[test]
    fn a_worktree_on_another_branch_is_kept_until_its_thread_follows() {
        let state = state();
        state.project();
        // The thread update goes through the provider job tables a server creates at start.
        let _workers = crate::provider_jobs::prepare(&state.base(), None).unwrap();
        run(&state.tree, &["checkout", "-q", "-b", "renamed"]).unwrap();
        assert_eq!(sweep(&state), one("kept", "Repository or branch changed"));
        let branch: String = Connection::open(state.base().join("statev2.sqlite"))
            .unwrap()
            .query_row(
                "SELECT json_extract(payload_json,'$.branch')
                 FROM orchestration_v2_projection_threads WHERE thread_id='t'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(branch, "renamed");
        assert!(state.tree.exists());
        assert_eq!(sweep(&state)[0].0, "removed");
        assert!(!state.tree.exists());
    }

    #[test]
    fn a_merged_pull_request_removes_its_worktree_only_at_the_merged_head() {
        let state = state();
        state.project();
        let base = state.base();
        let settings = json!({"storageCleanup":{"worktreeOnMerge":true},
            "worktreesDirectory":state.roots[0]});
        std::fs::write(base.join("settings.json"), settings.to_string()).unwrap();
        let origin = base.join("origin.git");
        let origin = origin.to_str().unwrap();
        run(&state.repo, &["init", "-q", "--bare", "-b", "main", origin]).unwrap();
        run(&state.repo, &["remote", "add", "origin", origin]).unwrap();
        run(&state.repo, &["push", "-q", "origin", "main"]).unwrap();
        run(&state.repo, &["remote", "set-head", "origin", "main"]).unwrap();
        let commit = |message: &str| {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@t"];
            let args = ["commit", "-q", "--allow-empty", "-m", message];
            run(&state.tree, &[&identity[..], &args].concat()).unwrap();
            run(&state.tree, &["rev-parse", "HEAD"])
                .unwrap()
                .trim()
                .to_owned()
        };
        let merged = commit("merged");
        let lookup = |head: &str, state_name: &str| {
            let found =
                json!({"state":state_name,"headRef":"task","baseRef":"main","headSha":head});
            let mut fake = move |_: &Path, _: &str, _: &str| Ok(found.clone());
            let entries = worktrees(&base, &Manager::new(&base), &mut fake, NOW).unwrap();
            entries[0]["reason"].as_str().unwrap().to_owned()
        };
        assert_eq!(lookup(&merged, "open"), "Not merged");
        // A commit after the merge is not part of it.
        let later = commit("later");
        assert_eq!(lookup(&merged, "merged"), "Not merged");
        assert!(state.tree.exists());
        assert_eq!(lookup(&later, "merged"), "Pull request was merged");
        assert!(!state.tree.exists());
    }

    #[test]
    fn the_served_sweep_retries_leftovers_and_removes_due_worktrees() {
        let state = state();
        state.project();
        let base = state.base();
        let gone = state.repo.join(".git").join("worktrees").join("gone");
        std::fs::create_dir_all(&gone).unwrap();
        std::fs::write(
            gone.join("gitdir"),
            base.join("gone").join(".git").to_str().unwrap(),
        )
        .unwrap();
        let entry = json!({"kind":"worktree","outcome":"kept","reason":"","path":base.join("gone"),
            "threadId":"old"});
        leftovers::note(&base, &gone, &entry).unwrap();
        let report = super::super::sweep(&base, "manual", &Manager::new(&base));
        assert_eq!(
            report["counts"],
            json!({"removed":2,"kept":0,"failed":0}),
            "{report}"
        );
        assert!(!gone.exists() && !state.tree.exists(), "{report}");
    }
}
