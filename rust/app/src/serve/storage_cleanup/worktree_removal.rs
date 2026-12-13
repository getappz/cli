//! Node's removal of one worktree or scratch folder: every check again under the workspace
//! lease, then Git's own refusals before anything is deleted. Nothing calls this yet.

use super::{
    runtime_guards::{activity, busy_reason},
    worktree_checks::{
        branch_changed, holds_any, key, local_changes, nested_repository, output, path_reason,
        real, resolve_path, run, same_path, submodules,
    },
    worktree_owner::{owner, settlement_chain},
    worktree_rules::{self, Rules, scratch_keep_reason},
};
use crate::serve::{shell, terminal::Manager};
use chrono::DateTime;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};

const SETTLE_SCRIPT_GRACE_MS: i64 = 60_000;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// What a sweep read about a worktree's threads; a later difference cancels removal.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Evidence {
    threads: Vec<Value>,
    owner: Option<String>,
    /// The ancestors that settle the owner, nearest first.
    settlement: Vec<Value>,
    auto_resume: bool,
    snooze_limited: bool,
}

impl Evidence {
    /// Whether exactly these threads are bound; one that joined after they were listed is not.
    pub(super) fn lists(&self, ids: &[&str]) -> bool {
        self.threads.len() == ids.len()
            && self
                .threads
                .iter()
                .all(|thread| thread["id"].as_str().is_some_and(|id| ids.contains(&id)))
    }
}

pub(super) struct Candidate {
    /// The thread the sweep acts for. A deleted one owns alongside its remaining subagents.
    pub(super) thread: String,
    pub(super) project: String,
    pub(super) deleted: bool,
    pub(super) worktree: PathBuf,
    /// `None` for a scratch folder, which has no Git.
    pub(super) git: Option<Checkout>,
    pub(super) rules: Rules,
    pub(super) evidence: Evidence,
}

pub(super) struct Checkout {
    pub(super) branch: String,
    /// The commit the rules passed.
    pub(super) head: String,
}

pub(super) fn path_key(path: &str) -> PathBuf {
    let path = Path::new(path);
    key(&real(path).unwrap_or_else(|_| resolve_path(path, "")))
}

fn stamp(thread: &Value) -> Value {
    let settled = !thread["settledAt"].is_null();
    json!({
        "id": thread["id"], "branch": thread["branch"], "settledAt": thread["settledAt"],
        "updatedAt": if settled { &thread["updatedAt"] } else { &Value::Null },
        "activity": activity(thread),
    })
}

/// Reads the threads bound to exactly this folder, and what settles their owner.
pub(super) fn evidence(
    state: &Path,
    worktree: &Path,
    thread: &str,
    deleted: bool,
    now_ms: i64,
) -> Result<Evidence> {
    let settings = worktree_rules::settings(state)?;
    let auto_resume = settings["autoResumeLimitedThreads"] == true;
    let snooze_limited = settings["snoozeLimitedThreads"] == true;
    let db = shell::open(state)?;
    let tx = db.unchecked_transaction()?;
    let wanted = key(&real(worktree)?);
    let mut bound = Vec::new();
    let mut all = Vec::new();
    let mut statement = tx.prepare(
        "SELECT thread_id, json_extract(payload_json,'$.worktreePath'), deleted_at IS NOT NULL
         FROM orchestration_v2_projection_threads",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let path: Option<String> = row.get(1)?;
        let gone: bool = row.get(2)?;
        let here = path.is_some_and(|path| path_key(&path) == wanted);
        if here && !gone {
            bound.push(id.clone());
        }
        // A deleted thread still counts as the owner it is being removed for.
        if !gone || (deleted && id == thread) {
            all.push(id);
        }
    }
    let rows = shell::activity_rows(&tx, &all)?;
    let by_id: HashMap<&str, &Value> = rows
        .iter()
        .filter_map(|row| Some((row["id"].as_str()?, row)))
        .collect();
    let group: Vec<&Value> = bound
        .iter()
        .filter_map(|id| by_id.get(id.as_str()).copied())
        .collect();
    let mut members = group.clone();
    if deleted {
        members.extend(by_id.get(thread).copied());
    }
    let owner = owner(&members);
    let settlement = match by_id.get(thread) {
        Some(&thread) if !deleted => {
            settlement_chain(thread, &by_id, now_ms, auto_resume, snooze_limited)
        }
        _ => Vec::new(),
    };
    let mut threads: Vec<Value> = group.iter().map(|thread| stamp(thread)).collect();
    threads.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(Evidence {
        threads,
        owner: owner.and_then(|owner| owner["id"].as_str().map(str::to_owned)),
        settlement: settlement.into_iter().skip(1).map(stamp).collect(),
        auto_resume,
        snooze_limited,
    })
}

pub(super) fn project_roots(state: &Path, project: &str) -> Result<Vec<PathBuf>> {
    let db = shell::open(state)?;
    let mut statement = db.prepare(
        "SELECT workspace_root FROM projection_projects
         WHERE deleted_at IS NULL OR project_id=?1",
    )?;
    let roots = statement
        .query_map([project], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(roots.into_iter().map(PathBuf::from).collect())
}

/// Why the threads, projects, terminals, sessions or settings no longer allow removal.
pub(super) fn blocked(
    state: &Path,
    terminals: &Manager,
    candidate: &Candidate,
    now_ms: i64,
) -> Result<Option<String>> {
    let worktree = &candidate.worktree;
    if holds_any(worktree, &project_roots(state, &candidate.project)?) {
        return Ok(Some("contains a project checkout".into()));
    }
    if let Some(reason) = busy_reason(state, worktree, terminals, now_ms) {
        return Ok(Some(reason));
    }
    let latest = evidence(
        state,
        worktree,
        &candidate.thread,
        candidate.deleted,
        now_ms,
    )?;
    let settings = worktree_rules::settings(state)?;
    if worktree_rules::resolve(&settings, Some(&candidate.project)) != candidate.rules
        || latest.auto_resume != candidate.evidence.auto_resume
        || latest.snooze_limited != candidate.evidence.snooze_limited
    {
        return Ok(Some("settings changed since check".into()));
    }
    // Ownership must still be the one checked, and the candidate's. A deleted thread that no one
    // else is bound to has no live owner to compare.
    let alone = candidate.deleted && latest.threads.is_empty();
    if latest.threads != candidate.evidence.threads
        || latest.owner != candidate.evidence.owner
        || (!alone && latest.owner.as_deref() != Some(candidate.thread.as_str()))
    {
        return Ok(Some(
            "thread activity or shared worktree changed since check".into(),
        ));
    }
    if latest.settlement != candidate.evidence.settlement {
        return Ok(Some("parent settlement changed since check".into()));
    }
    let fresh = latest.settlement.iter().any(|ancestor| {
        let millis = |value: &Value| {
            DateTime::parse_from_rfc3339(value.as_str()?)
                .ok()
                .map(|at| at.timestamp_millis())
        };
        !ancestor["settledAt"].is_null()
            && millis(&ancestor["updatedAt"])
                .max(ancestor["activity"].as_i64())
                .is_none_or(|at| now_ms - at < SETTLE_SCRIPT_GRACE_MS)
    });
    Ok(fresh.then(|| "settled moments ago".into()))
}

/// Removes the candidate's folder, or says why it stays. The workspace lease is held from the
/// first check to the last deletion, so no provider can start in the folder between them.
pub(super) fn remove(
    state: &Path,
    terminals: &Manager,
    roots: &[PathBuf],
    candidate: &Candidate,
    now_ms: i64,
) -> Result<Option<String>> {
    let worktree = &candidate.worktree;
    let _lease = crate::workspace_lease::acquire(worktree);
    let Some(checkout) = &candidate.git else {
        return remove_scratch(state, terminals, candidate, now_ms);
    };
    if let Some(reason) = path_reason(worktree, roots)? {
        return Ok(Some(reason.into()));
    }
    // The walk takes time, so it runs before the checks of what can change during it.
    if let Some(reason) = nested_repository(worktree, false)? {
        return Ok(Some(reason.into()));
    }
    if let Some(reason) = blocked(state, terminals, candidate, now_ms)? {
        return Ok(Some(reason));
    }
    if branch_changed(worktree, Some(&checkout.branch))? {
        return Ok(Some("repository or branch changed since check".into()));
    }
    if run(worktree, &["rev-parse", "HEAD"])?.trim() != checkout.head {
        return Ok(Some("commit changed since check".into()));
    }
    let keep_when = candidate.rules.keep_when;
    if let Some(reason) = local_changes(worktree, keep_when)? {
        return Ok(Some(reason));
    }
    let (force, reason) = submodules(worktree, keep_when);
    if reason.is_some() {
        return Ok(reason);
    }
    if force && let Some(reason) = local_changes(worktree, keep_when)? {
        return Ok(Some(reason));
    }
    // Forced removal already discards local files; do not widen its final-check window.
    if keep_when == "tracked-changes" && !force && has_git_file(worktree) {
        run(worktree, &["clean", "-ffdx"])?;
    }
    remove_linked_worktree(worktree, force)?;
    Ok(None)
}

fn remove_scratch(
    state: &Path,
    terminals: &Manager,
    candidate: &Candidate,
    now_ms: i64,
) -> Result<Option<String>> {
    let folder = &candidate.worktree;
    let held = || -> Result<Option<String>> {
        let threads: Vec<&str> = candidate
            .evidence
            .threads
            .iter()
            .filter_map(|thread| thread["id"].as_str())
            .collect();
        let db = shell::open(state)?;
        let keep_when = candidate.rules.keep_when;
        if let Some(reason) = scratch_keep_reason(&db, folder, &threads, keep_when)? {
            return Ok(Some(reason));
        }
        blocked(state, terminals, candidate, now_ms)
    };
    if let Some(reason) = held()? {
        return Ok(Some(reason));
    }
    // A repository deleted with the folder is gone for good.
    if folder.join(".git").try_exists()? {
        return Ok(Some("contains a nested Git repository".into()));
    }
    if let Some(reason) = nested_repository(folder, true)? {
        return Ok(Some(reason.into()));
    }
    // The walk takes time, so the cheap checks run again right before removal.
    if let Some(reason) = held()? {
        return Ok(Some(reason));
    }
    fs::remove_dir_all(folder)?;
    Ok(None)
}

fn refuse<T>(message: impl std::fmt::Display) -> Result<T> {
    Err(format!("git worktree remove: fatal: {message}").into())
}

/// git-annex's symlinked `.git` is refused by the removal, so nothing may be cleaned first.
pub(super) fn has_git_file(worktree: &Path) -> bool {
    fs::symlink_metadata(worktree.join(".git")).is_ok_and(|metadata| metadata.is_file())
}

/// Node's `removeLinkedWorktree`: Git drops a worktree's metadata even when it fails partway, so
/// mirror its refusals, delete without following links, and only then let Git drop the metadata.
/// git-annex's symlinked `.git` is refused here; Node rewrites it first.
pub(super) fn remove_linked_worktree(worktree: &Path, force: bool) -> Result<()> {
    let worktree = &real(worktree)?;
    let shown = worktree.display();
    let git_file = worktree.join(".git");
    if !fs::symlink_metadata(&git_file)?.is_file() {
        return refuse(format!("'{shown}' is not a working tree"));
    }
    let git_path = |args: &[&str]| -> Result<PathBuf> {
        let text = run(worktree, args)?;
        Ok(resolve_path(worktree, text.trim_end_matches(['\r', '\n'])))
    };
    let admin = git_path(&["rev-parse", "--absolute-git-dir"])?;
    let common = git_path(&["rev-parse", "--git-common-dir"])?;
    let points_back = fs::read_to_string(admin.join("gitdir")).is_ok_and(|gitdir| {
        let back = resolve_path(&admin, gitdir.trim());
        back.file_name().is_some_and(|name| name == ".git")
            && back
                .parent()
                .is_some_and(|parent| same_path(parent, worktree))
    });
    let registered = admin
        .parent()
        .is_some_and(|parent| same_path(parent, &common.join("worktrees")));
    if !points_back || !registered {
        return refuse(format!("'{shown}' is not a working tree"));
    }
    // Git counts the file's existence as a lock; only a confirmed absence passes.
    if admin.join("locked").try_exists()? {
        return refuse("cannot remove a locked working tree;");
    }
    if !force {
        // Bound like Git's own check, so `core.worktree` cannot point it elsewhere.
        let git_dir = format!("--git-dir={}", git_file.display());
        let work_tree = format!("--work-tree={shown}");
        let bound = |args: &[&str]| run(worktree, &[&[&git_dir[..], &work_tree], args].concat());
        let submodules = "working trees containing submodules cannot be moved or removed";
        if admin.join("modules").try_exists()? {
            return refuse(submodules);
        }
        for entry in bound(&["ls-files", "--stage", "-z"])?.split('\0') {
            if let Some((meta, file)) = entry.split_once('\t')
                && meta.starts_with("160000 ")
                && worktree.join(file).join(".git").try_exists()?
            {
                return refuse(submodules);
            }
        }
        // `status.showUntrackedFiles=no` would otherwise delete untracked files.
        let status = bound(&[
            "-c",
            "status.showUntrackedFiles=normal",
            "status",
            "--porcelain",
            "--ignore-submodules=none",
        ])?;
        if !status.is_empty() {
            return refuse(format!(
                "'{shown}' contains modified or untracked files, use --force to delete it"
            ));
        }
    }
    // A file held open can stop the delete partway, so `.git` goes last and a retry still
    // finds the worktree.
    let contents = fs::read(&git_file)?;
    for entry in fs::read_dir(worktree)? {
        let entry = entry?;
        if entry.file_name() != ".git" {
            delete(&entry.path())?;
        }
    }
    fs::remove_file(&git_file)?;
    if let Err(error) = fs::remove_dir(worktree) {
        let _ = fs::write(&git_file, contents);
        return refuse(format!("failed to delete '{shown}': {error}"));
    }
    let git_dir = format!("--git-dir={}", common.display());
    let path = worktree.to_string_lossy();
    let mut args = vec![&git_dir[..], "worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.extend(["--", &path]);
    let result = output(&common, &args, None)?;
    if !result.status.success() {
        return refuse(String::from_utf8_lossy(&result.stderr).trim());
    }
    Ok(())
}

/// Deletes one entry; a link or junction is unlinked, never followed.
fn delete(path: &Path) -> io::Result<()> {
    let kind = fs::symlink_metadata(path)?.file_type();
    if kind.is_dir() {
        fs::remove_dir_all(path)
    } else if kind.is_symlink() {
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    } else {
        fs::remove_file(path)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::worktree_checks::AFTER_WALK;
    use super::*;
    use rusqlite::{Connection, params};
    use std::process::Command;

    const BEFORE: &str = "2026-12-10T00:00:00.000Z";
    pub(in super::super) const NOW: i64 = 1_900_000_000_000;

    fn git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(cwd)
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(args)
            .output()
            .unwrap()
            .status;
        assert!(status.success(), "{args:?}");
    }

    pub(in super::super) struct State {
        temp: tempfile::TempDir,
        pub(in super::super) repo: PathBuf,
        pub(in super::super) roots: Vec<PathBuf>,
        pub(in super::super) tree: PathBuf,
    }

    impl State {
        pub(in super::super) fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            // Sweeps look beside the state folder, which must stay inside the temp folder.
            let base = real(temp.path()).unwrap().join("userdata");
            fs::create_dir(&base).unwrap();
            let database = base.join("statev2.sqlite");
            drop(Connection::open(&database).unwrap());
            for id in 1..=400 {
                let _ = crate::migrations::apply(&database, std::ffi::OsStr::new(&id.to_string()));
            }
            fs::write(
                base.join("settings.json"),
                r#"{"storageCleanup":{"worktreeAfterDays":1}}"#,
            )
            .unwrap();
            let repo = base.join("repo");
            fs::create_dir(&repo).unwrap();
            git(&repo, &["init", "-q", "-b", "main"]);
            git(&repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
            let tree = base.join("trees").join("task");
            git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "task",
                    tree.to_str().unwrap(),
                ],
            );
            let state = Self {
                temp,
                repo,
                roots: vec![base.join("trees")],
                tree,
            };
            state.thread("t");
            state
        }

        pub(in super::super) fn project(&self) {
            Connection::open(self.base().join("statev2.sqlite"))
                .unwrap()
                .execute(
                    "INSERT INTO projection_projects
                       (project_id,title,workspace_root,scripts_json,created_at,updated_at)
                     VALUES ('p','p',?1,'[]',?2,?2)",
                    params![self.repo.to_str().unwrap(), BEFORE],
                )
                .unwrap();
        }

        pub(in super::super) fn base(&self) -> PathBuf {
            real(self.temp.path()).unwrap().join("userdata")
        }

        fn thread(&self, id: &str) {
            let payload = json!({"modelSelection":{"model":"m"}, "branch":"task",
                "worktreePath": self.tree, "lineage":{"rootThreadId": id}});
            Self::insert(&self.base(), id, &payload);
        }

        pub(in super::super) fn insert(base: &Path, id: &str, payload: &Value) {
            Connection::open(base.join("statev2.sqlite"))
                .unwrap()
                .execute(
                    "INSERT INTO orchestration_v2_projection_threads
                       (thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,
                        created_at,updated_at,payload_json)
                     VALUES (?1,'p','Task','codex','full-access','default',?2,?2,?3)",
                    params![id, BEFORE, payload.to_string()],
                )
                .unwrap();
        }

        fn candidate(&self) -> Candidate {
            let settings = worktree_rules::settings(&self.base()).unwrap();
            Candidate {
                thread: "t".into(),
                project: "p".into(),
                deleted: false,
                worktree: self.tree.clone(),
                git: Some(Checkout {
                    branch: "task".into(),
                    head: run(&self.tree, &["rev-parse", "HEAD"])
                        .unwrap()
                        .trim()
                        .into(),
                }),
                rules: worktree_rules::resolve(&settings, Some("p")),
                evidence: evidence(&self.base(), &self.tree, "t", false, NOW).unwrap(),
            }
        }

        fn remove(&self, candidate: &Candidate) -> Option<String> {
            let manager = Manager::new(&self.base());
            remove(&self.base(), &manager, &self.roots, candidate, NOW).unwrap()
        }
    }

    #[test]
    fn removes_a_clean_idle_worktree_and_keeps_its_branch() {
        let state = State::new();
        assert_eq!(state.remove(&state.candidate()), None);
        assert!(!state.tree.exists());
        let list = run(&state.repo, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(!list.contains("trees/task"), "{list}");
        run(&state.repo, &["rev-parse", "--verify", "task"]).unwrap();
    }

    #[test]
    fn anything_that_changed_since_the_check_keeps_it() {
        let state = State::new();
        let candidate = state.candidate();
        let kept = |expected: &str| {
            assert_eq!(state.remove(&candidate).as_deref(), Some(expected));
            assert!(state.tree.join(".git").is_file());
        };

        fs::write(state.tree.join("new"), "x").unwrap();
        kept("has uncommitted changes (1 file)");
        fs::remove_file(state.tree.join("new")).unwrap();

        git(&state.tree, &["commit", "-q", "--allow-empty", "-m", "b"]);
        kept("commit changed since check");
        git(&state.tree, &["reset", "-q", "--hard", "HEAD~1"]);

        fs::write(
            state.base().join("settings.json"),
            r#"{"storageCleanup":{"worktreeAfterDays":2}}"#,
        )
        .unwrap();
        kept("settings changed since check");
        fs::write(
            state.base().join("settings.json"),
            r#"{"storageCleanup":{"worktreeAfterDays":1}}"#,
        )
        .unwrap();

        state.thread("other");
        kept("thread activity or shared worktree changed since check");
    }

    fn settings(state: &State, cleanup: Value) {
        let settings = json!({"storageCleanup": cleanup}).to_string();
        fs::write(state.base().join("settings.json"), settings).unwrap();
    }

    /// Moves thread `t` to a scratch folder and reads it as a sweep does.
    fn scratch(state: &State) -> Candidate {
        settings(
            state,
            json!({"worktreeAfterDays":1,"worktreeKeepWhen":"tracked-changes"}),
        );
        let folder = state.base().join("scratch").join("t");
        fs::create_dir_all(&folder).unwrap();
        Connection::open(state.base().join("statev2.sqlite"))
            .unwrap()
            .execute(
                "UPDATE orchestration_v2_projection_threads
                 SET payload_json=json_remove(json_set(payload_json,'$.worktreePath',?1),'$.branch')",
                [folder.to_str().unwrap()],
            )
            .unwrap();
        let resolved = worktree_rules::settings(&state.base()).unwrap();
        Candidate {
            thread: "t".into(),
            project: "p".into(),
            deleted: false,
            git: None,
            rules: worktree_rules::resolve(&resolved, Some("p")),
            evidence: evidence(&state.base(), &folder, "t", false, NOW).unwrap(),
            worktree: folder,
        }
    }

    #[test]
    fn a_bare_repository_at_the_root_of_a_scratch_folder_stays() {
        let state = State::new();
        let candidate = scratch(&state);
        git(&candidate.worktree, &["init", "-q", "--bare", "."]);
        assert_eq!(
            state.remove(&candidate).as_deref(),
            Some("contains a nested Git repository")
        );
        assert!(candidate.worktree.join("HEAD").is_file());
    }

    #[test]
    fn a_file_written_during_the_folder_walk_keeps_the_worktree() {
        let state = State::new();
        settings(
            &state,
            json!({"worktreeAfterDays":1,"worktreeKeepWhen":"any-local-files"}),
        );
        fs::write(state.repo.join(".git/info/exclude"), "secret\n").unwrap();
        let candidate = state.candidate();
        let secret = state.tree.join("secret");
        AFTER_WALK.set(Some(Box::new(move || fs::write(secret, "x").unwrap())));
        assert_eq!(
            state.remove(&candidate).as_deref(),
            Some("has ignored files (secret)")
        );
        assert!(state.tree.join("secret").exists());
    }

    #[test]
    fn a_thread_bound_during_the_folder_walk_keeps_the_worktree() {
        let state = State::new();
        let candidate = state.candidate();
        let (base, tree) = (state.base(), state.tree.clone());
        AFTER_WALK.set(Some(Box::new(move || {
            let payload = json!({"branch":"task","worktreePath":tree,
                "lineage":{"rootThreadId":"late"}});
            State::insert(&base, "late", &payload);
        })));
        assert_eq!(
            state.remove(&candidate).as_deref(),
            Some("thread activity or shared worktree changed since check")
        );
        assert!(state.tree.join(".git").is_file());
    }

    #[test]
    fn the_owner_must_be_the_candidate_even_when_alone() {
        let state = State::new();
        let mut candidate = state.candidate();
        candidate.thread = "someone-else".into();
        assert_eq!(
            state.remove(&candidate).as_deref(),
            Some("thread activity or shared worktree changed since check")
        );
        assert!(state.tree.exists());
    }

    #[test]
    fn a_deleted_thread_with_no_one_left_on_it_loses_its_worktree() {
        let state = State::new();
        Connection::open(state.base().join("statev2.sqlite"))
            .unwrap()
            .execute(
                "UPDATE orchestration_v2_projection_threads SET deleted_at=?1",
                [BEFORE],
            )
            .unwrap();
        let mut candidate = state.candidate();
        candidate.deleted = true;
        candidate.evidence = evidence(&state.base(), &state.tree, "t", true, NOW).unwrap();
        assert_eq!(state.remove(&candidate), None);
    }

    // Git on Windows does not follow a linked `.git`, so the branch check already keeps it there.
    #[cfg(unix)]
    #[test]
    fn a_linked_git_folder_is_refused_before_anything_is_cleaned() {
        let state = State::new();
        settings(
            &state,
            json!({"worktreeAfterDays":1,"worktreeKeepWhen":"tracked-changes"}),
        );
        fs::write(state.repo.join(".git/info/exclude"), "secret\n").unwrap();
        fs::write(state.tree.join("secret"), "x").unwrap();
        let candidate = state.candidate();
        // git-annex replaces the `.git` file with a link to the worktree's Git folder.
        let git_file = state.tree.join(".git");
        let admin = run(&state.tree, &["rev-parse", "--absolute-git-dir"]).unwrap();
        let admin = resolve_path(&state.tree, admin.trim());
        fs::remove_file(&git_file).unwrap();
        std::os::unix::fs::symlink(&admin, &git_file).unwrap();
        let manager = Manager::new(&state.base());
        let result = remove(&state.base(), &manager, &state.roots, &candidate, NOW);
        assert!(state.tree.join("secret").exists(), "{result:?}");
        let said = format!("{result:?}");
        assert!(said.contains("not a working tree"), "{said}");
    }

    #[test]
    fn a_locked_worktree_is_refused_with_nothing_deleted() {
        let state = State::new();
        git(
            &state.repo,
            &["worktree", "lock", state.tree.to_str().unwrap()],
        );
        fs::write(state.tree.join("file"), "x").unwrap();
        let error = remove_linked_worktree(&state.tree, true).unwrap_err();
        assert!(error.to_string().contains("locked"), "{error}");
        assert!(state.tree.join("file").exists());
    }

    #[test]
    fn a_link_out_of_the_worktree_is_unlinked_not_followed() {
        let state = State::new();
        let outside = state.base().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("precious"), "x").unwrap();
        let link = state.tree.join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        // A junction needs no privilege, unlike a symbolic link.
        #[cfg(windows)]
        assert!(
            Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .output()
                .unwrap()
                .status
                .success()
        );
        remove_linked_worktree(&state.tree, true).unwrap();
        assert!(!state.tree.exists());
        assert!(outside.join("precious").exists());
    }
}
