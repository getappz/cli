//! Running a project's `worktreeLayout` command, as Node's `runLayoutCommand` does.

use super::{Asked, declared, organization_policy, refusal};
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(600);
/// How every error from a command that started begins.
pub(crate) const FAILED: &str = "The project's worktree layout command failed";
const OUTPUT_LIMIT: u64 = 1_000_000;
// One at a time per project: the commands share the project folder, and its workspace files.
static TURNS: Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());

/// A command that passed every check. Only `clear` makes one, so nothing else can be run.
pub(crate) struct Cleared {
    project: String,
    project_root: PathBuf,
    kind: &'static str,
    text: String,
}

/// The checks as they stand now. `None` when the project declares no command of this kind, and
/// the reason when it declares one that may not run.
pub(crate) fn clear(
    db: &Connection,
    project: &str,
    project_root: &Path,
    kind: &'static str,
    asked: Asked,
) -> Option<Result<Cleared, String>> {
    let (_, text) = declared(project_root)
        .into_iter()
        .find(|(declared, _)| *declared == kind)?;
    Some(
        match refusal(db, project, kind, &text, asked, &organization_policy()) {
            Some(refusal) => Err(refusal),
            None => Ok(Cleared {
                project: project.into(),
                project_root: project_root.into(),
                kind,
                text,
            }),
        },
    )
}

/// The task folder a command lays out or takes apart.
pub(crate) struct Folder<'a> {
    pub root: &'a Path,
    pub project_path: &'a Path,
    pub branch: &'a str,
    pub base_branch: &'a str,
    pub repositories: &'a [PathBuf],
}

/// Runs the command once it is its turn in the project. `asked` and `wanted` are read then: the
/// wait can be long, so who asked, the file and the approval are checked again, and only the
/// text that was cleared runs. `Ok(false)` when `wanted` leaves it unrun.
pub(crate) fn run(
    db: &Connection,
    cleared: Cleared,
    folder: &Folder,
    asked: impl FnOnce() -> Asked,
    wanted: impl FnOnce() -> bool,
) -> Result<bool, String> {
    let turn = TURNS
        .lock()
        .unwrap()
        .entry(cleared.project_root.clone())
        .or_default()
        .clone();
    // A panic in another project command leaves nothing here to be inconsistent.
    let _turn = turn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !wanted() {
        return Ok(false);
    }
    let now = clear(
        db,
        &cleared.project,
        &cleared.project_root,
        cleared.kind,
        asked(),
    );
    let refused = match now {
        Some(Ok(now)) if now.text == cleared.text => None,
        Some(Err(refusal)) => Some(refusal),
        _ => Some("which changed while this request waited for its turn. Try again.".into()),
    };
    if let Some(refused) = refused {
        return Err(format!(
            "This project lays out its worktrees with its own command (worktreeLayout in t3.json), {refused}"
        ));
    }

    let mut command = shell(&cleared.text);
    command.current_dir(&cleared.project_root);
    // A `GIT_DIR` the server inherited would point the command's Git at another repository.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        command.env_remove(name);
    }
    server_git_config(&mut command, std::env::var("GIT_CONFIG_COUNT").ok());
    let repositories: Vec<_> = folder
        .repositories
        .iter()
        .map(|path| path.to_string_lossy())
        .collect();
    command
        .env("T3_PROJECT_ROOT", &cleared.project_root)
        .env("T3_WORKTREE_ROOT", folder.root)
        .env("T3_WORKTREE_PROJECT_PATH", folder.project_path)
        .env("T3_WORKTREE_BRANCH", folder.branch)
        .env("T3_WORKTREE_BASE", folder.base_branch)
        .env("T3_WORKTREE_REPOSITORIES", repositories.join("\n"));
    let failed = |why: String| format!("{FAILED}: {why}");
    let output = crate::serve::desktop_providers::capture(&mut command, TIMEOUT, OUTPUT_LIMIT)
        .map_err(|error| failed(error.to_string()))?;
    if !output.ok {
        let code = output.code.map_or("none".into(), |code| code.to_string());
        return Err(failed(format!("exit code {code}: {}", output.err.trim())));
    }
    Ok(true)
}

fn shell(text: &str) -> Command {
    if cfg!(windows) {
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let mut command = Command::new(Path::new(&system).join("System32").join("cmd.exe"));
        command.args(["/d", "/s", "/c", text]);
        command
    } else {
        let mut command = Command::new("sh");
        command.args(["-c", text]);
        command
    }
}

/// Node's `serverGitConfigEnv`, numbered after what the server inherited. A count Git would
/// reject is left alone, so Git still reports it.
fn server_git_config(command: &mut Command, inherited: Option<String>) {
    let text = inherited.unwrap_or_default();
    let number = text.trim_start_matches([' ', '\t', '\r', '\n', '\x0b', '\x0c']);
    let digits = number.strip_prefix('+').unwrap_or(number);
    let zero = number
        .strip_prefix('-')
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte == b'0'));
    let count = if text.is_empty() || zero {
        0
    } else if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        match digits.parse::<u32>() {
            Ok(count) => count,
            Err(_) => return,
        }
    } else {
        return;
    };
    let config = [
        ("safe.bareRepository", "explicit"),
        ("maintenance.auto", "false"),
        ("gc.auto", "0"),
    ];
    for (at, (key, value)) in (u64::from(count)..).zip(config) {
        command
            .env(format!("GIT_CONFIG_KEY_{at}"), key)
            .env(format!("GIT_CONFIG_VALUE_{at}"), value)
            .env("GIT_CONFIG_COUNT", (at + 1).to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::{super::approve, *};
    use serde_json::json;
    use std::{fs, sync::mpsc, thread};

    fn project(remove: &str) -> (tempfile::TempDir, tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let layout = json!({"worktreeLayout":{"create":"exit 0","remove":remove}});
        fs::write(root.path().join("t3.json"), layout.to_string()).unwrap();
        let db = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE projection_projects(project_id TEXT PRIMARY KEY, workspace_root TEXT NOT NULL, deleted_at TEXT);
             CREATE TABLE layout_command_approvals(project_id TEXT NOT NULL, kind TEXT NOT NULL, command_hash TEXT NOT NULL,
               approved_at TEXT NOT NULL, PRIMARY KEY(project_id, kind));",
        )
        .unwrap();
        db.execute(
            "INSERT INTO projection_projects(project_id,workspace_root) VALUES('p1',?1)",
            [root.path().to_str().unwrap()],
        )
        .unwrap();
        (dir, root, db)
    }

    fn approval(dir: &Path, kind: &str, text: &str) {
        let payload = json!({"projectId":"p1","approvals":[{"kind":kind,"command":text}]});
        approve(dir, &payload).unwrap();
    }

    #[test]
    fn only_an_approved_command_runs_and_it_is_told_about_the_folder() {
        let remove = if cfg!(windows) {
            "set T3_>env.txt"
        } else {
            "env | grep '^T3_' > env.txt"
        };
        let (dir, root, db) = project(remove);
        let check = |asked| clear(&db, "p1", root.path(), "remove", asked);
        // Approving `create` approves nothing else.
        approval(dir.path(), "create", "exit 0");
        let refused = check(Asked::Permitted).unwrap().err().unwrap();
        assert!(
            refused.starts_with("which nobody has approved"),
            "{refused}"
        );
        approval(dir.path(), "remove", remove);
        assert!(check(Asked::RequestNotPermitted).unwrap().is_err());
        assert!(check(Asked::AgentBelowFullAccess).unwrap().is_err());

        let repositories = [root.path().join("repo")];
        let project_path = dir.path().join("project");
        let folder = Folder {
            root: dir.path(),
            project_path: &project_path,
            branch: "feature",
            base_branch: "",
            repositories: &repositories,
        };
        let cleared = || check(Asked::Permitted).unwrap().ok().unwrap();
        let told = root.path().join("env.txt");
        let permitted = || Asked::Permitted;
        assert_eq!(run(&db, cleared(), &folder, permitted, || false), Ok(false));
        let refused = run(
            &db,
            cleared(),
            &folder,
            || Asked::RequestNotPermitted,
            || true,
        );
        assert!(
            refused
                .unwrap_err()
                .ends_with("which this request is not permitted to run.")
        );
        assert!(!told.exists());
        assert_eq!(run(&db, cleared(), &folder, permitted, || true), Ok(true));
        let told = fs::read_to_string(told).unwrap();
        assert!(told.contains("T3_WORKTREE_BRANCH=feature"), "{told}");
        assert!(told.contains("T3_WORKTREE_REPOSITORIES="), "{told}");

        // An edit after clearing is not what was cleared, approved or not.
        let held = cleared();
        let layout = json!({"worktreeLayout":{"create":"exit 0","remove":"exit 0"}});
        fs::write(root.path().join("t3.json"), layout.to_string()).unwrap();
        approval(dir.path(), "remove", "exit 0");
        let refused = run(&db, held, &folder, permitted, || true).unwrap_err();
        assert!(refused.ends_with("Try again."), "{refused}");
    }

    #[test]
    fn a_projects_commands_take_turns_and_a_failure_is_reported() {
        let (dir, root, db) = project("exit 3");
        approval(dir.path(), "remove", "exit 3");
        let cleared = || {
            let cleared = clear(&db, "p1", root.path(), "remove", Asked::Permitted);
            cleared.unwrap().ok().unwrap()
        };
        let (first, second) = (cleared(), cleared());
        let (done, wait) = mpsc::channel();
        let path = dir.path().to_owned();
        let folder = Folder {
            root: dir.path(),
            project_path: dir.path(),
            branch: "",
            base_branch: "",
            repositories: &[],
        };
        let wanted = || {
            thread::spawn(move || {
                let db = Connection::open(path.join("statev2.sqlite")).unwrap();
                let folder = Folder {
                    root: &path,
                    project_path: &path,
                    branch: "",
                    base_branch: "",
                    repositories: &[],
                };
                let ran = run(&db, second, &folder, || Asked::Permitted, || false);
                done.send(ran).unwrap();
            });
            assert!(wait.recv_timeout(Duration::from_millis(300)).is_err());
            true
        };
        let failed = run(&db, first, &folder, || Asked::Permitted, wanted);
        assert!(failed.unwrap_err().contains("exit code 3"));
    }

    #[test]
    fn server_git_settings_follow_inherited_ones() {
        let count = |inherited: Option<&str>| {
            let mut command = Command::new("git");
            server_git_config(&mut command, inherited.map(Into::into));
            command
                .get_envs()
                .find(|(name, _)| *name == "GIT_CONFIG_COUNT")
                .and_then(|(_, value)| Some(value?.to_string_lossy().into_owned()))
        };
        assert_eq!(count(None).as_deref(), Some("3"));
        assert_eq!(count(Some(" +2")).as_deref(), Some("5"));
        assert_eq!(count(Some("-0")).as_deref(), Some("3"));
        assert_eq!(count(Some("two")), None);
    }
}
