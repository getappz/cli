//! Node's cleanCheckpointRefs: a deleted thread's checkpoint refs leave the repository.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::Digest;
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

/// This server names checkpoints by run, so ownership comes from the checkpoint rows.
const RUST_REFS: &str = "refs/t3/orchestration-v2/checkpoints/rust/";

/// Exact refs, and prefixes ending in `/` whose children are checkpoint ordinals.
type Wanted = HashSet<String>;

pub(super) fn clean(dir: &Path) {
    let targets = match targets(dir) {
        Ok(targets) => targets,
        Err(error) => return eprintln!("checkpoint ref cleanup failed: {error}"),
    };
    // Worktrees of one repository share its refs.
    let mut repositories: HashMap<PathBuf, (PathBuf, Wanted)> = HashMap::new();
    for (cwd, wanted) in targets {
        // A worktree may already be gone; its refs live in the shared repository.
        let Some(common) = common_dir(&cwd) else {
            continue;
        };
        repositories
            .entry(common)
            .or_insert_with(|| (cwd, Wanted::new()))
            .1
            .extend(wanted);
    }
    for (cwd, wanted) in repositories.values() {
        if let Err(error) = delete_refs(cwd, wanted) {
            eprintln!(
                "checkpoint ref cleanup failed in {}: {error}",
                cwd.display()
            );
        }
    }
}

/// Directories of deleted threads, each with the refs those threads own.
fn targets(dir: &Path) -> rusqlite::Result<HashMap<PathBuf, Wanted>> {
    let db = rusqlite::Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    // Forks show their source history after it is deleted, so ancestors keep their refs.
    // Ownership comes from tombstones only: another T3 home can own refs in the same repository.
    // The listed effects are the ones a deletion queues here, which never touch refs.
    let mut statement = db.prepare(
        "WITH RECURSIVE retained(thread_id) AS (
           SELECT thread_id FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL
           UNION
           SELECT json_extract(t.payload_json,'$.forkedFrom.threadId')
           FROM orchestration_v2_projection_threads t
           JOIN retained r ON r.thread_id=t.thread_id
           WHERE json_extract(t.payload_json,'$.forkedFrom.type')='run')
         SELECT t.thread_id, s.scope_id, json_extract(c.payload_json,'$.ref'),
           json_extract(s.payload_json,'$.cwd'),
           json_extract(t.payload_json,'$.worktreePath'), p.workspace_root
         FROM orchestration_v2_projection_threads t
         LEFT JOIN projection_projects p ON p.project_id=t.project_id
         LEFT JOIN orchestration_v2_projection_checkpoint_scopes s ON s.thread_id=t.thread_id
         LEFT JOIN orchestration_v2_projection_checkpoints c
           ON c.scope_id=s.scope_id AND c.thread_id=t.thread_id
         WHERE t.deleted_at IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM retained WHERE thread_id=t.thread_id)
           AND NOT EXISTS (SELECT 1 FROM native_provider_jobs j
             WHERE j.thread_id=t.thread_id AND j.state IN ('queued','running'))
           AND NOT EXISTS (SELECT 1 FROM orchestration_v2_effect_outbox e
             WHERE e.thread_id=t.thread_id AND e.status IN ('pending','running')
             AND e.effect_type NOT IN ('provider-session.detach','scheduled-tasks.cleanup',
               'terminal.cleanup','preview.cleanup','attachment.cleanup','thread-content.purge'))",
    )?;
    let mut targets: HashMap<PathBuf, Wanted> = HashMap::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let thread: String = row.get(0)?;
        let mut wanted = vec![format!(
            "refs/t3/checkpoints/{}/turn/",
            URL_SAFE_NO_PAD.encode(&thread)
        )];
        // This server's baseline is taken before its scope row, which a failed turn never writes.
        let baseline_scope = format!("rust-checkpoint-scope:{thread}");
        for scope in row
            .get::<_, Option<String>>(1)?
            .into_iter()
            .chain([baseline_scope])
        {
            let key = format!("{:x}", sha2::Sha256::digest(scope.as_bytes()));
            wanted.push(format!(
                "refs/t3/orchestration-v2/checkpoints/{}/ordinal/",
                URL_SAFE_NO_PAD.encode(&key[..32])
            ));
        }
        // The payload is data: only a ref in this server's namespace may be deleted.
        wanted.extend(
            row.get::<_, Option<String>>(2)?
                .filter(|reference| reference.starts_with(RUST_REFS)),
        );
        for column in 3..6 {
            if let Some(cwd) = row.get::<_, Option<String>>(column)? {
                targets
                    .entry(cwd.into())
                    .or_default()
                    .extend(wanted.iter().cloned());
            }
        }
    }
    Ok(targets)
}

fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    command
}

fn common_dir(cwd: &Path) -> Option<PathBuf> {
    let output = git(cwd)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    fs::canonicalize(String::from_utf8(output.stdout).ok()?.trim()).ok()
}

fn succeeded(output: std::process::Output) -> io::Result<Vec<u8>> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(io::Error::other(
        String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    ))
}

fn delete_refs(cwd: &Path, wanted: &Wanted) -> io::Result<()> {
    // Few scopes can be listed by name; many would overflow the command line.
    let patterns: Vec<&str> = if wanted.len() <= 64 {
        wanted
            .iter()
            .map(|name| name.trim_end_matches('/'))
            .collect()
    } else {
        vec![
            "refs/t3/checkpoints/",
            "refs/t3/orchestration-v2/checkpoints/",
        ]
    };
    let listed = succeeded(
        git(cwd)
            .args(["for-each-ref", "--format=%(refname)"])
            .args(patterns)
            .output()?,
    )?;
    let deletions: String = String::from_utf8_lossy(&listed)
        .lines()
        .filter(|name| is_owned(name, wanted))
        .map(|name| format!("delete {name}\0\0"))
        .collect();
    if deletions.is_empty() {
        return Ok(());
    }
    // --no-deref removes a symbolic checkpoint itself, never the branch it names.
    let mut child = git(cwd)
        .args(["update-ref", "--no-deref", "-z", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(deletions.as_bytes())?;
    succeeded(child.wait_with_output()?).map(drop)
}

fn is_owned(name: &str, wanted: &Wanted) -> bool {
    wanted.contains(name)
        || name.rfind('/').is_some_and(|slash| {
            let (prefix, ordinal) = name.split_at(slash + 1);
            wanted.contains(prefix)
                && ordinal.bytes().all(|b| b.is_ascii_digit())
                && (ordinal == "0" || !ordinal.starts_with('0'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(cwd: &Path, args: &[&str]) -> String {
        String::from_utf8(succeeded(git(cwd).args(args).output().unwrap()).unwrap()).unwrap()
    }

    /// Ref names as Node builds them for these threads and the scope `scope:gone`.
    const GONE_SCOPE: &str = "refs/t3/orchestration-v2/checkpoints/N2I1ODZhYmZmMzI5ZWI3MzRlNGMzODUyMzA2ZWI1MmI/ordinal/1";
    const GONE_RUST: &str = "refs/t3/orchestration-v2/checkpoints/rust/run-gone";

    #[test]
    fn removes_only_the_refs_of_deleted_unforked_idle_threads() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        run(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        let removed = ["refs/t3/checkpoints/Z29uZQ/turn/1", GONE_SCOPE, GONE_RUST];
        let kept = [
            "refs/heads/main",
            "refs/t3/checkpoints/Z29uZQ/turn/01",
            "refs/t3/checkpoints/Z29uZQ/turn/notes",
            "refs/t3/checkpoints/bGl2ZQ/turn/1",
            "refs/t3/checkpoints/c291cmNl/turn/1",
            "refs/t3/checkpoints/YnVzeQ/turn/1",
            "refs/t3/checkpoints/d2FpdGluZw/turn/1",
        ];
        for name in removed.iter().chain(&kept[1..]) {
            run(&repo, &["update-ref", name, "HEAD"]);
        }

        let db = rusqlite::Connection::open(temp.path().join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads(
               thread_id TEXT, project_id TEXT, deleted_at TEXT, payload_json TEXT);
             CREATE TABLE projection_projects(project_id TEXT, workspace_root TEXT);
             CREATE TABLE orchestration_v2_projection_checkpoint_scopes(
               scope_id TEXT, thread_id TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_checkpoints(
               thread_id TEXT, scope_id TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_effect_outbox(thread_id TEXT, effect_type TEXT, status TEXT);
             CREATE TABLE native_provider_jobs(thread_id TEXT, state TEXT);
             INSERT INTO native_provider_jobs VALUES('busy','running');
             INSERT INTO orchestration_v2_effect_outbox VALUES
               ('gone','thread-content.purge','pending'),('waiting','checkpoint.capture','pending');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO projection_projects VALUES('p', ?1)",
            [repo.to_str().unwrap()],
        )
        .unwrap();
        for (thread, deleted, payload) in [
            ("gone", true, "{}"),
            ("live", false, "{}"),
            ("source", true, "{}"),
            (
                "fork",
                false,
                r#"{"forkedFrom":{"type":"run","threadId":"source"}}"#,
            ),
            ("busy", true, "{}"),
            ("waiting", true, "{}"),
        ] {
            db.execute(
                "INSERT INTO orchestration_v2_projection_threads VALUES(?1,'p',?2,?3)",
                (thread, deleted.then_some("2026-01-01"), payload),
            )
            .unwrap();
        }
        db.execute_batch(
            "INSERT INTO orchestration_v2_projection_checkpoint_scopes VALUES('scope:gone','gone','{}')",
        )
        .unwrap();
        // A row naming a ref outside this server's namespace must never delete it.
        for reference in [GONE_RUST, "refs/heads/main"] {
            db.execute(
                "INSERT INTO orchestration_v2_projection_checkpoints VALUES('gone','scope:gone',?1)",
                [serde_json::json!({ "ref": reference }).to_string()],
            )
            .unwrap();
        }

        clean(temp.path());

        let left = run(&repo, &["for-each-ref", "--format=%(refname)"]);
        let mut left: Vec<&str> = left.lines().collect();
        left.sort_unstable();
        let mut expected = kept.to_vec();
        expected.sort_unstable();
        assert_eq!(left, expected);
    }
}
