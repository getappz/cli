#[path = "fixtures/compiler.rs"]
mod compiler;

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    net::TcpListener,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn workflow_agents_use_native_jobs_across_restart() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let project = home.join("project");
    let definitions = home.join("workflows");
    for path in [&bin, &project, &definitions] {
        fs::create_dir(path).unwrap();
    }
    fs::write(project.join("workspace"), "Workflow").unwrap();
    let git = |cwd: &Path, args: &[&str]| {
        let output = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&project, &["init"]);
    git(&project, &["add", "workspace"]);
    git(
        &project,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "Workspace",
        ],
    );
    let base = git(&project, &["rev-parse", "HEAD"]);
    let attached = home.join("existing checkout");
    git(
        &project,
        &[
            "worktree",
            "add",
            "-b",
            "workflow-attached",
            attached.to_str().unwrap(),
        ],
    );
    fs::write(attached.join("already-here"), "user data").unwrap();
    let provider = bin.join(format!("codex{}", std::env::consts::EXE_SUFFIX));
    compiler::copy_fixture("provider", &provider);
    command(home, &bin, &["project", "add", project.to_str().unwrap()]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({
            "workflowsEnabled": true,
            "providerInstances": {"codex": {"config": {"binaryPath": provider}}}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        definitions.join("agents.ts"),
        r#"
export default T3.workflow("agent-restart", {
  version: 1,
  payload: Schema.Struct({ project: Schema.String, gate: Schema.Boolean, useDefault: Schema.Boolean, workspace: Schema.Json }),
  returns: Schema.String,
}, Effect.fn(function* ({ project, gate, useDefault, workspace }) {
  const first = yield* T3.agent("launch", {
    project, brief: workspace ? "fixture workflow checkout launch" : "fixture first",
    runtimeMode: "approval-required", workspace: workspace ?? undefined,
    model: useDefault ? undefined : { instanceId: "codex", model: "fixture-model" },
  });
  const next = yield* T3.agent.try("continue", {
    thread: first.thread, brief: gate ? "fixture design gate"
      : workspace ? "fixture workflow checkout continue" : "fixture continuation",
  });
  return next.outcome === "done" ? first.value + "/" + next.value : next.reason;
}));
"#,
    )
    .unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let start = || {
        server_with_command(home, {
            let mut host = cli(home, &bin);
            host.env("PATH", &path)
                .env("T3CODE_WORKFLOWS", &definitions);
            host
        })
    };
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let launch = |key: &str, gate| {
        let workspace = match key {
            "complete" => json!({"type":"worktree", "baseRef":base, "branch":"workflow-test"}),
            "bad-base" => {
                json!({"type":"worktree", "baseRef":"missing-workflow-base", "branch":"invalid-workflow-test"})
            }
            "recover" => json!({"type":"worktree", "baseRef":base}),
            "attached" | "attached-recover" => {
                json!({"type":"existing_worktree", "worktreePath":attached})
            }
            "missing-checkout" => {
                json!({"type":"existing_worktree", "worktreePath":home.join("missing checkout")})
            }
            "wrong-branch" => {
                json!({"type":"existing_worktree", "worktreePath":attached, "branch":"different-branch"})
            }
            _ => Value::Null,
        };
        let request = json!({"project": project, "gate": gate, "useDefault": key == "missing-model", "workspace": workspace}).to_string();
        let out = command(
            home,
            &bin,
            &[
                "workflow",
                "start",
                "agent-restart",
                "--key",
                key,
                "--input",
                &request,
                "--json",
            ],
        );
        let out: Value = serde_json::from_str(&out).unwrap();
        out["run"]["runId"].as_str().unwrap().to_owned()
    };
    let until = |check: &mut dyn FnMut() -> bool| {
        let end = Instant::now() + Duration::from_secs(20);
        while !check() {
            assert!(Instant::now() < end, "workflow agent state did not settle");
            thread::sleep(Duration::from_millis(40));
        }
    };
    let show = |run: &str| -> Value {
        serde_json::from_str(&command(home, &bin, &["workflow", "show", run, "--json"])).unwrap()
    };
    let status = |run: &str| {
        db.query_row(
            "SELECT status FROM workflow_runs WHERE run_id=?1",
            [run],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    let complete = |run: &str| {
        until(&mut || {
            let current = status(run);
            assert_ne!(current, "paused", "{}", show(run));
            current == "completed"
        });
    };
    let active_turn = |run: &str| {
        let mut turn = None;
        until(&mut || {
            if home.join("design-gate-ready").exists() {
                turn = db.query_row(
                    "SELECT s.thread_id, s.turn_id
                     FROM workflow_steps s JOIN native_provider_jobs j ON j.run_id=s.turn_id
                     JOIN workflow_waits w ON w.run_id=s.run_id AND w.signalled_at IS NULL
                     WHERE s.run_id=?1 AND s.name='continue' AND j.state='running' AND w.watch_json IS NOT NULL",
                    [run], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                ).ok();
            }
            turn.is_some()
        });
        turn.unwrap()
    };
    let host = start();
    let completed = launch("complete", false);
    complete(&completed);
    assert_eq!(
        show(&completed)["run"]["result"],
        "Codex response/Codex response"
    );

    let workspace_for = |run: &str| -> (String, String) {
        db.query_row(
            "SELECT t.thread_id, json_extract(t.payload_json, '$.worktreePath')
             FROM workflow_steps s JOIN orchestration_v2_projection_threads t USING(thread_id)
             WHERE s.run_id=?1 AND s.name='launch'",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    let (worktree_thread, worktree) = workspace_for(&completed);
    let worktree = Path::new(&worktree);
    assert_eq!(
        git(worktree, &["symbolic-ref", "--short", "HEAD"]),
        "workflow-test"
    );
    assert_eq!(git(worktree, &["rev-parse", "HEAD"]), base);
    assert_eq!(
        fs::read_to_string(worktree.join("workspace")).unwrap(),
        "Workflow"
    );
    assert_ne!(
        worktree.canonicalize().unwrap(),
        project.canonicalize().unwrap()
    );
    assert_eq!(launch("complete", false), completed);
    assert_eq!(workspace_for(&completed).0, worktree_thread);

    for turn in ["launch", "continue"] {
        assert!(worktree.join(format!("fixture-{turn}")).is_file());
        assert!(!project.join(format!("fixture-{turn}")).exists());
    }

    let borrowed = launch("attached", false);
    complete(&borrowed);
    assert_eq!(
        show(&borrowed)["run"]["result"],
        "Codex response/Codex response"
    );
    assert_eq!(Path::new(&workspace_for(&borrowed).1), attached);
    assert!(
        attached.join("fixture-launch").is_file() && attached.join("fixture-continue").is_file()
    );

    for (key, error) in [
        ("missing-checkout", "existing workflow worktree"),
        ("wrong-branch", "different-branch"),
    ] {
        let invalid = launch(key, false);
        until(&mut || status(&invalid) == "paused");
        assert!(
            show(&invalid)["run"]["detail"]
                .as_str()
                .unwrap()
                .contains(error)
        );
    }

    let bad_base = launch("bad-base", false);
    until(&mut || status(&bad_base) == "paused");
    assert!(
        !git(&project, &["branch", "--list", "invalid-workflow-test"])
            .contains("invalid-workflow-test")
    );

    let missing_model = launch("missing-model", false);
    until(&mut || status(&missing_model) == "paused");
    assert!(
        show(&missing_model)["run"]["detail"]
            .as_str()
            .unwrap()
            .contains("no default model")
    );

    let cancelled = launch("cancel", true);
    let (thread, turn) = active_turn(&cancelled);
    let sibling: Value = serde_json::from_str(&command(
        home,
        &bin,
        &["thread", "send", &thread, "fixture continuation", "--json"],
    ))
    .unwrap();
    command(home, &bin, &["workflow", "cancel", &cancelled, "--json"]);
    wait(&db, &turn, "interrupted");
    wait(&db, sibling["runId"].as_str().unwrap(), "completed");
    assert_eq!(status(&cancelled), "cancelled");

    fs::remove_file(home.join("design-gate-ready")).unwrap();
    let recovering = launch("recover", true);
    let (_, turn) = active_turn(&recovering);
    let recovering_workspace = workspace_for(&recovering);
    fs::remove_file(home.join("design-gate-ready")).unwrap();
    let attached_recovering = launch("attached-recover", true);
    let (attached_thread, attached_turn) = active_turn(&attached_recovering);
    drop(host);
    fs::write(home.join("design-gate-open"), "").unwrap();

    // A turn owned by another executor must still block replay and mutating actions.
    let update_turn = |turn: &str| {
        db.execute(
            "UPDATE workflow_steps SET turn_id=?2 WHERE run_id=?1 AND name='continue'",
            params![recovering, turn],
        )
        .unwrap();
    };
    update_turn("foreign-turn");
    let host = start();
    let refused = cli(home, &bin)
        .args(["workflow", "cancel", &recovering, "--json"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("active agent turns outside the native provider queue")
    );
    assert_eq!(status(&recovering), "waiting");
    assert_eq!(show(&recovering)["run"]["status"], "waiting");
    drop(host);
    update_turn(&turn);

    let _host = start();
    until(&mut || status(&recovering) == "completed");
    assert_eq!(workspace_for(&recovering), recovering_workspace);
    assert!(
        show(&recovering)["run"]["result"]
            .as_str()
            .unwrap()
            .contains("was stopped")
    );
    complete(&attached_recovering);
    wait(&db, &attached_turn, "interrupted");
    assert_eq!(launch("attached-recover", true), attached_recovering);
    assert!(
        show(&attached_recovering)["run"]["result"]
            .as_str()
            .unwrap()
            .contains("was stopped")
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM native_provider_jobs WHERE thread_id=?1",
            [&attached_thread],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        2,
    );
    assert_eq!(
        workspace_for(&attached_recovering),
        (attached_thread, attached.to_string_lossy().into_owned())
    );
    assert_eq!(
        fs::read_to_string(attached.join("already-here")).unwrap(),
        "user data"
    );
    assert!(
        !git(&project, &["config", "--local", "--list"]).contains("branch.workflow-attached.t3-")
    );
    let turns: (i64, i64) = db
        .query_row(
            "SELECT count(*), count(DISTINCT thread_id) FROM native_provider_jobs",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(turns, (11, 5));
}

#[test]
fn workflow_engine_recovers_crashes_after_a_wait_claim_and_inside_a_cancel() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let project = home.join("project");
    let definitions = home.join("workflows");
    for path in [&bin, &project, &definitions] {
        fs::create_dir(path).unwrap();
    }
    fs::write(project.join("workspace"), "Workflow").unwrap();
    for args in [
        &["init"][..],
        &["add", "workspace"],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "Workspace",
        ],
    ] {
        let output = Command::new("git")
            .current_dir(&project)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let provider = bin.join(format!("codex{}", std::env::consts::EXE_SUFFIX));
    compiler::copy_fixture("provider", &provider);
    command(home, &bin, &["project", "add", project.to_str().unwrap()]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({
            "workflowsEnabled": true,
            "providerInstances": {"codex": {"config": {"binaryPath": provider}}}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        definitions.join("crashes.ts"),
        r#"
const launch = (project: string, brief: string) => T3.agent("launch", {
  project, brief, runtimeMode: "approval-required",
  model: { instanceId: "codex", model: "fixture-model" },
});
const payload = Schema.Struct({ project: Schema.String });
export default [
  T3.workflow("crash-claim", { version: 1, payload, returns: Schema.String },
    Effect.fn(function* ({ project }) {
      return (yield* launch(project, "fixture first")).value;
    })),
  T3.workflow("crash-cancel", { version: 1, payload, returns: Schema.String, onEnd: () => Effect.void },
    Effect.fn(function* ({ project }) {
      return (yield* launch(project, "fixture design gate")).value;
    })),
];
"#,
    )
    .unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let start = |exit_after: Option<&str>| {
        server_with_command(home, {
            let mut host = cli(home, &bin);
            host.env("PATH", &path)
                .env("T3CODE_WORKFLOWS", &definitions);
            if let Some(at) = exit_after {
                host.env("T3CODE_TEST_WORKFLOW_EXIT_AFTER", at);
            }
            host
        })
    };
    let crashed = |mut host: Server| {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = host.0.try_wait().unwrap() {
                assert_eq!(
                    status.code(),
                    Some(86),
                    "the server ended without the injected crash"
                );
                return;
            }
            assert!(Instant::now() < end, "the injected crash did not happen");
            thread::sleep(Duration::from_millis(40));
        }
    };
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let launch = |workflow: &str| {
        let input = json!({"project": project}).to_string();
        let out = command(
            home,
            &bin,
            &[
                "workflow", "start", workflow, "--key", workflow, "--input", &input, "--json",
            ],
        );
        serde_json::from_str::<Value>(&out).unwrap()["run"]["runId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    // Past the 30 s after which a claim's lost wake is redone, plus a 15 s sweep.
    let until = |what: &str, check: &mut dyn FnMut() -> bool| {
        let end = Instant::now() + Duration::from_secs(90);
        while !check() {
            assert!(Instant::now() < end, "{what} did not settle");
            thread::sleep(Duration::from_millis(100));
        }
    };
    let one = |sql: &str, run: &str| -> i64 { db.query_row(sql, [run], |row| row.get(0)).unwrap() };
    let status = |run: &str| -> String {
        db.query_row(
            "SELECT status FROM workflow_runs WHERE run_id=?1",
            [run],
            |row| row.get(0),
        )
        .unwrap()
    };
    let jobs = |run: &str| {
        one(
            "SELECT count(*) FROM native_provider_jobs j
             JOIN workflow_steps s ON s.thread_id = j.thread_id WHERE s.run_id = ?1",
            run,
        )
    };

    // The turn's result is claimed for its wait, and the server dies before the journal hears.
    let host = start(Some("UPDATE workflow_waits SET signalled_at"));
    let claimed = launch("crash-claim");
    crashed(host);
    let job: (String, Option<String>) = db
        .query_row(
            "SELECT j.state, j.error FROM native_provider_jobs j
             JOIN workflow_steps s ON s.turn_id = j.run_id WHERE s.run_id = ?1",
            [&claimed],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(job.0, "completed", "{job:?}");
    assert_eq!(status(&claimed), "waiting");
    assert_eq!(
        one(
            "SELECT count(*) FROM workflow_waits WHERE run_id=?1 AND woke_json IS NOT NULL",
            &claimed,
        ),
        1,
    );
    let host = start(None);
    let dump = |run: &str| -> String {
        let rows = |sql: &str| -> Vec<String> {
            let mut statement = db.prepare(sql).unwrap();
            statement
                .query_map([run], |row| row.get::<_, String>(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        format!(
            "runs {:?}\nwaits {:?}\nsteps {:?}\nmessages {:?}",
            rows(
                "SELECT json_object('status',status,'detail',detail,'updated',updated_at) FROM workflow_runs WHERE run_id=?1"
            ),
            rows(
                "SELECT json_object('name',name,'token',token,'signalled',signalled_at,'woke',woke_json) FROM workflow_waits WHERE run_id=?1"
            ),
            rows(
                "SELECT json_object('name',name,'status',status,'kind',kind) FROM workflow_steps WHERE run_id=?1"
            ),
            rows(
                "SELECT json_object('id',id,'tag',tag,'processed',processed,'entity',entity_id,'reply',last_reply_id) FROM cluster_messages WHERE ?1 IS NOT NULL ORDER BY id DESC LIMIT 12"
            ),
        )
    };
    let end = Instant::now() + Duration::from_secs(90);
    while status(&claimed) != "completed" {
        assert!(
            Instant::now() < end,
            "the claimed run did not settle\n{}",
            dump(&claimed)
        );
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        jobs(&claimed),
        1,
        "a turn was dispatched again after the crash"
    );
    drop(host);

    // The run is recorded as cancelled, and the server dies before its turn is stopped.
    let host = start(Some("pauses = 0, updated_at"));
    let cancelled = launch("crash-cancel");
    until("the gated turn", &mut || {
        home.join("design-gate-ready").exists()
    });
    let _ = cli(home, &bin)
        .args(["workflow", "cancel", &cancelled, "--json"])
        .output()
        .unwrap();
    crashed(host);
    fs::write(home.join("design-gate-open"), "").unwrap();
    assert_eq!(status(&cancelled), "cancelled");
    assert_eq!(
        one(
            "SELECT count(*) FROM workflow_steps WHERE run_id=?1 AND kind='agent' AND status='running'",
            &cancelled,
        ),
        1,
    );
    let _host = start(None);
    until("the cancel cleanup", &mut || {
        one(
            "SELECT count(*) FROM workflow_steps WHERE run_id=?1 AND status='running'",
            &cancelled,
        ) == 0
            && one(
                "SELECT count(*) FROM workflow_steps WHERE run_id=?1 AND name='onEnd' AND status='completed'",
                &cancelled,
            ) == 1
    });
    let turn: String = db
        .query_row(
            "SELECT turn_id FROM workflow_steps WHERE run_id=?1 AND kind='agent'",
            [&cancelled],
            |row| row.get(0),
        )
        .unwrap();
    wait(&db, &turn, "interrupted");
    assert_eq!(status(&cancelled), "cancelled");
    assert_eq!(
        jobs(&cancelled),
        1,
        "a turn was dispatched again after the crash"
    );
    assert_eq!(
        one(
            "SELECT attempts FROM workflow_steps WHERE run_id=?1 AND name='onEnd'",
            &cancelled,
        ),
        1,
    );
}

#[test]
fn workflow_agents_launch_worktrees_like_project_threads() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let project = home.join("project");
    let tracked = home.join("tracked");
    let definitions = home.join("workflows");
    for path in [&bin, &project, &tracked, &definitions] {
        fs::create_dir(path).unwrap();
    }
    let git = |cwd: &Path, args: &[&str]| {
        let output = Command::new("git")
            .current_dir(cwd)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    for repository in [&project, &tracked] {
        fs::write(repository.join("workspace"), "Workflow").unwrap();
        git(repository, &["init", "-b", "main"]);
        git(repository, &["add", "workspace"]);
        git(repository, &["commit", "-m", "Workspace"]);
    }
    let local = git(&project, &["rev-parse", "HEAD"]);
    // The remote moves on while the project's own main stays behind it.
    let remote = home.join("remote.git");
    git(
        home,
        &["init", "--bare", "-b", "main", remote.to_str().unwrap()],
    );
    git(
        &project,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&project, &["push", "origin", "main"]);
    let upstream_clone = home.join("upstream");
    git(
        home,
        &[
            "clone",
            remote.to_str().unwrap(),
            upstream_clone.to_str().unwrap(),
        ],
    );
    fs::write(upstream_clone.join("upstream"), "Upstream").unwrap();
    git(&upstream_clone, &["add", "upstream"]);
    git(&upstream_clone, &["commit", "-m", "Upstream"]);
    git(&upstream_clone, &["push", "origin", "main"]);
    let upstream = git(&upstream_clone, &["rev-parse", "HEAD"]);
    assert_ne!(upstream, local);

    let provider = bin.join(format!("codex{}", std::env::consts::EXE_SUFFIX));
    compiler::copy_fixture("provider", &provider);
    command(home, &bin, &["project", "add", project.to_str().unwrap()]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({
            "workflowsEnabled": true,
            "providerInstances": {"codex": {"config": {"binaryPath": provider}}}
        })
        .to_string(),
    )
    .unwrap();
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "UPDATE projection_projects SET tracked_folders_json=?1",
        [json!([{"name": "tracked", "path": tracked}]).to_string()],
    )
    .unwrap();
    fs::write(
        definitions.join("launch.ts"),
        r#"
export default T3.workflow("launch-options", {
  version: 1,
  payload: Schema.Struct({ project: Schema.String, workspace: Schema.Json, interactionMode: Schema.Literals(["default", "plan"]) }),
  returns: Schema.String,
}, Effect.fn(function* ({ project, workspace, interactionMode }) {
  const first = yield* T3.agent("launch", {
    project, brief: "fixture first", runtimeMode: "approval-required", interactionMode, workspace,
    model: { instanceId: "codex", model: "fixture-model" },
  });
  return first.value;
}));
"#,
    )
    .unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let _host = server_with_command(home, {
        let mut host = cli(home, &bin);
        host.env("PATH", &path)
            .env("T3CODE_WORKFLOWS", &definitions);
        // Git refuses local-path submodule clones unless allowed; the server doesn't allow them itself.
        host.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
            .env("GIT_CONFIG_VALUE_0", "always");
        host
    });
    let launch = |key: &str, workspace: Value, mode: &str| {
        let input = json!({"project": project, "workspace": workspace, "interactionMode": mode})
            .to_string();
        let out = command(
            home,
            &bin,
            &[
                "workflow",
                "start",
                "launch-options",
                "--key",
                key,
                "--input",
                &input,
                "--json",
            ],
        );
        serde_json::from_str::<Value>(&out).unwrap()["run"]["runId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let settle = |run: &str| -> String {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let (status, detail): (String, Option<String>) = db
                .query_row(
                    "SELECT status, detail FROM workflow_runs WHERE run_id=?1",
                    [run],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            if matches!(status.as_str(), "completed" | "paused" | "failed") {
                return format!("{status}: {}", detail.unwrap_or_default());
            }
            if Instant::now() >= end {
                let steps: Vec<String> = db
                    .prepare(
                        "SELECT json_object('step', s.name, 'status', s.status, 'thread', s.thread_id,
                                'job', j.state, 'error', j.error)
                         FROM workflow_steps s LEFT JOIN native_provider_jobs j ON j.run_id = s.turn_id
                         WHERE s.run_id=?1",
                    )
                    .unwrap()
                    .query_map([run], |row| row.get(0))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                panic!("run {run} is still {status}: {steps:?}");
            }
            thread::sleep(Duration::from_millis(60));
        }
    };
    let thread_of = |run: &str| -> (String, String, String) {
        db.query_row(
            "SELECT json_extract(t.payload_json, '$.worktreePath'), json_extract(t.payload_json, '$.branch'),
                    t.interaction_mode
             FROM workflow_steps s JOIN orchestration_v2_projection_threads t USING(thread_id)
             WHERE s.run_id=?1 AND s.name='launch'",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    };

    // From origin: the fetched base, not the project's stale main.
    let origin = launch(
        "origin",
        json!({"type": "worktree", "baseRef": "main", "startFromOrigin": true}),
        "plan",
    );
    assert_eq!(settle(&origin), "completed: ");
    let (worktree, branch, mode) = thread_of(&origin);
    let worktree = Path::new(&worktree);
    assert_eq!(git(worktree, &["rev-parse", "HEAD"]), upstream);
    assert_eq!(git(worktree, &["symbolic-ref", "--short", "HEAD"]), branch);
    assert_eq!(
        fs::read_to_string(worktree.join("upstream")).unwrap(),
        "Upstream"
    );
    assert_eq!(git(&project, &["rev-parse", "main"]), local);
    assert_eq!(mode, "plan");

    // A tracked repository named by the launch gets a worktree of its own.
    let before = git(&tracked, &["worktree", "list", "--porcelain"])
        .matches("worktree ")
        .count();
    let repositories = launch(
        "repositories",
        json!({"type": "worktree", "baseRef": "main", "repositories": [{"path": tracked}]}),
        "default",
    );
    assert_eq!(settle(&repositories), "completed: ");
    let after = git(&tracked, &["worktree", "list", "--porcelain"])
        .matches("worktree ")
        .count();
    assert_eq!(after, before + 1);
    assert_eq!(thread_of(&repositories).2, "default");

    // Submodules are filled, recursively unless settings or t3.json say otherwise.
    let library = home.join("library");
    fs::create_dir(&library).unwrap();
    fs::write(library.join("lib.txt"), "Library").unwrap();
    git(&library, &["init", "-b", "main"]);
    git(&library, &["add", "lib.txt"]);
    git(&library, &["commit", "-m", "Library"]);
    git(
        &project,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            library.to_str().unwrap(),
            "lib",
        ],
    );
    git(&project, &["commit", "-m", "Submodule"]);
    let submodules = launch(
        "submodules",
        json!({"type": "worktree", "baseRef": "main"}),
        "default",
    );
    assert_eq!(settle(&submodules), "completed: ");
    let filled = thread_of(&submodules).0;
    assert_eq!(
        fs::read_to_string(Path::new(&filled).join("lib/lib.txt")).unwrap(),
        "Library"
    );
    let settings_path = home.join("userdata/settings.json");
    let mut settings: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    settings["worktreeSubmodules"] = json!("none");
    fs::write(&settings_path, settings.to_string()).unwrap();
    let skipped = launch(
        "no-submodules",
        json!({"type": "worktree", "baseRef": "main"}),
        "default",
    );
    assert_eq!(settle(&skipped), "completed: ");
    let skipped = Path::new(&thread_of(&skipped).0).to_path_buf();
    assert!(skipped.join("lib").is_dir());
    assert!(!skipped.join("lib/lib.txt").exists());
    // The remote deleted the branch it tracked: the local branch is the base, as in Node.
    git(&project, &["branch", "gone"]);
    git(&project, &["push", "-u", "origin", "gone"]);
    git(&upstream_clone, &["push", "origin", "--delete", "gone"]);
    let gone = launch(
        "remote-branch-gone",
        json!({"type": "worktree", "baseRef": "gone", "startFromOrigin": true}),
        "default",
    );
    assert_eq!(settle(&gone), "completed: ");
    assert_eq!(
        git(Path::new(&thread_of(&gone).0), &["rev-parse", "HEAD"]),
        git(&project, &["rev-parse", "gone"]),
    );
    let missing = launch(
        "missing-origin-base",
        json!({"type": "worktree", "baseRef": "no-such-branch", "startFromOrigin": true}),
        "default",
    );
    assert!(settle(&missing).starts_with("paused: "));
    let turns: i64 = db
        .query_row("SELECT count(*) FROM native_provider_jobs", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(turns, 5);
}

#[test]
fn workflow_structured_output_uses_native_jobs_and_recovers_a_waiter() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let project = home.join("project");
    let definitions = home.join("workflows");
    for path in [&bin, &project, &definitions] {
        fs::create_dir(path).unwrap();
    }
    fs::write(project.join("workspace"), "Workflow").unwrap();
    let provider = bin.join(format!("codex{}", std::env::consts::EXE_SUFFIX));
    compiler::copy_fixture("provider", &provider);
    command(home, &bin, &["project", "add", project.to_str().unwrap()]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({"workflowsEnabled":true,"providerInstances":{"codex":{"config":{"binaryPath":provider}}}}).to_string(),
    ).unwrap();
    fs::write(
        definitions.join("structured.ts"),
        r#"
const output = Schema.Struct({ count: Schema.Number });
export default T3.workflow("structured", {
  version: 1,
  payload: Schema.Struct({ project: Schema.String, mode: Schema.String }),
  returns: Schema.Number,
}, Effect.fn(function* ({ project, mode }) {
  const first = yield* T3.agent("launch", {
    project,
    model: { instanceId: "codex", model: "fixture-model" },
    runtimeMode: "approval-required",
    brief: mode === "invalid" ? "/compact" : `fixture structured ${mode}`,
    returns: output,
    quiet: mode === "defer" ? "1 minute" : undefined,
  });
  if (mode !== "direct") return first.value.count;
  const next = yield* T3.agent("continue", {
    thread: first.thread, brief: "fixture structured direct", returns: output,
  });
  return first.value.count + next.value.count;
}));
"#,
    )
    .unwrap();
    let start = || {
        let mut host = cli(home, &bin);
        host.env("T3CODE_WORKFLOWS", &definitions);
        server_with_command(home, host)
    };
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let launch = |mode| {
        let value: Value = serde_json::from_str(&command(
            home,
            &bin,
            &[
                "workflow",
                "start",
                "structured",
                "--key",
                mode,
                "--input",
                &json!({"project":project,"mode":mode}).to_string(),
                "--json",
            ],
        ))
        .unwrap();
        value["run"]["runId"].as_str().unwrap().to_owned()
    };
    let until = |check: &mut dyn FnMut() -> bool| {
        let end = Instant::now() + Duration::from_secs(30);
        while !check() {
            assert!(Instant::now() < end, "structured workflow did not settle");
            thread::sleep(Duration::from_millis(40));
        }
    };
    let workflow = |run: &str, expected: &str| {
        until(&mut || {
            let (status, detail): (String, Option<String>) = db
                .query_row(
                    "SELECT status, detail FROM workflow_runs WHERE run_id=?1",
                    [run],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert!(status != "paused" || expected == "paused", "{detail:?}");
            status == expected
        });
        let out: Value =
            serde_json::from_str(&command(home, &bin, &["workflow", "show", run, "--json"]))
                .unwrap();
        out["run"].clone()
    };
    let host = start();
    let direct = launch("direct");
    assert_eq!(workflow(&direct, "completed")["result"], 4);
    let invalid = launch("invalid");
    assert!(
        workflow(&invalid, "paused")["detail"]
            .as_str()
            .unwrap()
            .contains("A command cannot be asked for a result")
    );
    let invalid_schema = home.join("invalid-schema.json");
    fs::write(&invalid_schema, r#"{"type":"not-a-json-schema-type"}"#).unwrap();
    let refused = cli(home, &bin)
        .args([
            "thread",
            "start",
            project.to_str().unwrap(),
            "fixture structured direct",
            "--output-schema",
            invalid_schema.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("not a usable JSON Schema"));

    let deferred = launch("defer");
    let mut owed = None;
    until(&mut || {
        owed = db
            .query_row(
                "SELECT s.thread_id,s.turn_id FROM workflow_steps s
             JOIN native_provider_jobs j ON j.run_id=s.turn_id
             JOIN workflow_waits w ON w.run_id=s.run_id AND w.signalled_at IS NULL
             WHERE s.run_id=?1 AND j.state='completed' AND w.watch_json IS NOT NULL",
                [&deferred],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .ok();
        owed.is_some()
    });
    let (thread, turn) = owed.unwrap();
    drop(host);
    let _host = start();
    assert_eq!(launch("defer"), deferred);
    let wake: Value = serde_json::from_str(&command(
        home,
        &bin,
        &[
            "thread",
            "send",
            &thread,
            "fixture structured wake",
            "--json",
        ],
    ))
    .unwrap();
    wait(&db, wake["runId"].as_str().unwrap(), "completed");
    assert_eq!(workflow(&deferred, "completed")["result"], 5);
    let stored: (i64, i64) = db
        .query_row(
            "SELECT json_extract(payload_json,'$.output.value.count'),
          (SELECT count(*) FROM native_provider_jobs WHERE thread_id=?2)
         FROM orchestration_v2_projection_runs WHERE run_id=?1",
            params![turn, thread],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored, (5, 2));
    let output_events: i64 = db
        .query_row(
            "SELECT count(*) FROM orchestration_events WHERE event_type='run.output-submitted'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(output_events, 3);
    let jobs: i64 = db
        .query_row("SELECT count(*) FROM native_provider_jobs", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(jobs, 4);
}

#[test]
fn scheduled_agent_runs_native_provider_and_continues_or_refreshes_its_session() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let bin = temp.path().join("bin");
    let project = temp.path().join("project");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&project).unwrap();
    fs::write(project.join("workspace"), "Scheduled").unwrap();
    let provider = bin.join(format!("codex{}", std::env::consts::EXE_SUFFIX));
    compiler::copy_fixture("scheduled_worker", &provider);
    command(&home, &bin, &["project", "add", project.to_str().unwrap()]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({"providerInstances":{"codex":{"config":{"binaryPath":provider}}}}).to_string(),
    )
    .unwrap();
    let _server = server(&home, &bin);
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let pid: String = db
        .query_row(
            "SELECT project_id FROM projection_projects LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let stamp = || {
        chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    let due = stamp();
    db.execute("INSERT INTO scheduled_tasks(task_id,title,prompt,enabled,schedule_json,project_id,thread_id,thread_mode,workspace_strategy_json,model_selection_json,runtime_mode,interaction_mode,created_by,creation_source,created_at,updated_at,next_run_at,last_run_status,run_count) VALUES('native-schedule','Audit','Inspect the scheduled report',1,'{\"type\":\"interval\",\"everyMs\":3600000}',?1,NULL,'continue','{\"type\":\"root\"}','{\"instanceId\":\"codex\",\"model\":\"fixture-model\"}','auto-accept-edits','default','agent','mcp',?2,?2,?2,'never',0)",params![pid,due]).unwrap();
    let get_run = |expected: i64| {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let task:Option<(i64,String)>=db.query_row("SELECT run_count,thread_id FROM scheduled_tasks WHERE task_id='native-schedule'",[],|r|Ok((r.get(0)?,r.get(1)?))).ok();
            if let Some((count, tid)) = task {
                if count >= expected {
                    let rid:String=db.query_row("SELECT run_id FROM native_provider_jobs WHERE thread_id=?1 ORDER BY rowid DESC LIMIT 1",[&tid],|r|r.get(0)).unwrap();
                    return (tid, rid);
                }
            }
            assert!(Instant::now() < end, "scheduled dispatch timed out");
            thread::sleep(Duration::from_millis(60));
        }
    };
    let (tid, first) = get_run(1);
    wait(&db, &first, "completed");
    db.execute(
        "UPDATE scheduled_tasks SET next_run_at=?1 WHERE task_id='native-schedule'",
        [stamp()],
    )
    .unwrap();
    let (continued, second) = get_run(2);
    wait(&db, &second, "completed");
    assert_eq!(continued, tid);
    db.execute("UPDATE scheduled_tasks SET next_run_at=?1,thread_mode='fresh_session' WHERE task_id='native-schedule'",[stamp()]).unwrap();
    let (fresh, third) = get_run(3);
    wait(&db, &third, "completed");
    assert_eq!(fresh, tid);
    assert_eq!(
        fs::read_to_string(project.join("scheduled-runs")).unwrap(),
        "false\ntrue\nfalse\n"
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM native_provider_jobs", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        3
    );
    assert_eq!(db.query_row("SELECT count(*) FROM orchestration_v2_projection_messages WHERE role='assistant' AND json_extract(payload_json,'$.text')='Scheduled report checked'",[],|r|r.get::<_,i64>(0)).unwrap(),3);
}
fn cli(home: &Path, bin: &Path) -> Command {
    cli_with_executable(home, bin, Path::new(env!("CARGO_BIN_EXE_appz-code")))
}
fn cli_with_executable(home: &Path, bin: &Path, executable: &Path) -> Command {
    let mut cmd = Command::new(executable);
    cmd.env("T3CODE_HOME", home)
        .env("T3CODE_IGNORE_HOST_LOAD", "1")
        .env("npm_config_registry", "http://127.0.0.1:9")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", bin)
        .stdin(Stdio::null());
    cmd
}
fn command(home: &Path, bin: &Path, args: &[&str]) -> String {
    let mut child = cli(home, bin)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= end {
            let _ = child.kill();
            panic!("command timed out: {args:?}")
        }
        thread::sleep(Duration::from_millis(30));
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}
fn server(home: &Path, bin: &Path) -> Server {
    server_with_command(home, cli(home, bin))
}
fn server_with_command(home: &Path, mut command: Command) -> Server {
    let port = TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut server = Server(
        command
            .args([
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--no-browser",
            ])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(bytes) = fs::read(home.join("userdata/server-runtime.json"))
            && serde_json::from_slice::<Value>(&bytes).unwrap()["pid"] == server.0.id()
        {
            return server;
        }
        assert!(Instant::now() < end && server.0.try_wait().unwrap().is_none());
        thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn lean_context_is_scoped_to_the_first_turn_across_providers() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let project = home.join("project");
    let other = home.join("other");
    fs::create_dir(&bin).unwrap();
    for name in ["codex", "claude", "lean-ctx"] {
        compiler::copy_fixture(
            "provider",
            &bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
        );
    }
    for cwd in [&project, &other] {
        fs::create_dir(cwd).unwrap();
        fs::write(cwd.join("workspace"), "test").unwrap();
        command(home, &bin, &["project", "add", cwd.to_str().unwrap()]);
    }
    fs::write(
        home.join("userdata/settings.json"),
        json!({
            "defaultRuntimeMode": "approval-required", "leanCtxWorkspaces": [&project]
        })
        .to_string(),
    )
    .unwrap();
    let mut host = cli(home, &bin);
    host.env_remove("T3CODE_LEAN_CTX_WORKSPACES");
    let _server = server_with_command(home, host);
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let start = |cwd: &Path, provider: &str, prompt: &str| {
        let value: Value = serde_json::from_str(&command(
            home,
            &bin,
            &[
                "thread",
                "start",
                cwd.to_str().unwrap(),
                prompt,
                "--provider",
                provider,
                "--model",
                "fixture-model",
                "--json",
            ],
        ))
        .unwrap();
        wait(&db, value["runId"].as_str().unwrap(), "completed");
        value["threadId"].as_str().unwrap().to_owned()
    };
    for provider in ["codex", "claudeAgent"] {
        let tid = start(&project, provider, "fixture preflight");
        assert!(project.join("received-context").is_file());
        fs::remove_file(project.join("received-context")).unwrap();
        command(
            home,
            &bin,
            &[
                "thread",
                "send",
                &tid,
                "fixture continuation",
                "--wait",
                "--json",
            ],
        );
    }
    start(&project, "codex", "fixture failed lookup");
    start(&other, "codex", "fixture first");
    assert!(!other.join("compose.log").exists());
    assert_eq!(
        fs::read_to_string(project.join("compose.log"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            r#""fixture preflight""#,
            r#""fixture preflight""#,
            r#""fixture failed lookup""#
        ]
    );
    let stored: i64 = db
        .query_row(
            "SELECT count(*) FROM orchestration_v2_projection_messages
        WHERE role='user' AND json_extract(payload_json,'$.text')='fixture preflight'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, 2);
}

#[test]
fn managed_codex_turn_uses_private_broker_and_node_account_store() {
    use sha2::{Digest, Sha256};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("t3");
    let bin = temp.path().join("bin");
    let project = temp.path().join("project");
    let shared = temp.path().join("codex-home");
    for dir in [&bin, &project, &shared] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(shared.join("auth.json"), "ambient auth fixture").unwrap();
    fs::write(project.join("workspace"), "managed fixture").unwrap();
    command(&home, &bin, &["project", "add", project.to_str().unwrap()]);

    let tools = home.join("tools/codex");
    let version = "0.166.0";
    let release = tools.join(version);
    fs::create_dir_all(release.join("bin")).unwrap();
    fs::create_dir_all(release.join("codex-path")).unwrap();
    let suffix = std::env::consts::EXE_SUFFIX;
    let entrypoint = format!("bin/codex{suffix}");
    compiler::copy_fixture("provider", &release.join(&entrypoint));
    for path in [
        format!("bin/codex-code-mode-host{suffix}"),
        format!("codex-path/rg{suffix}"),
    ] {
        fs::hard_link(release.join(&entrypoint), release.join(path)).unwrap();
    }
    fs::write(
        tools.join("active.json"),
        json!({"version":version}).to_string(),
    )
    .unwrap();
    let target = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        ("windows", "aarch64") => "aarch64-pc-windows-msvc",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        _ => return,
    };
    fs::write(
        release.join(".install-complete.json"),
        json!({
            "version":version, "target":target, "sha256":"a".repeat(64)
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        release.join("codex-package.json"),
        json!({
            "version":version, "target":target, "layoutVersion":1, "entrypoint":entrypoint
        })
        .to_string(),
    )
    .unwrap();

    let state = home.join("userdata");
    fs::create_dir_all(state.join("secrets")).unwrap();
    let key = Sha256::digest("13:codex-chatgptcodex-managed");
    fs::write(
        state.join(format!("secrets/provider-auth-{key:x}.bin")),
        json!({
            "activeClientId":"oaiapp_fixture", "sessions":[{
                "clientId":"oaiapp_fixture", "subject":"fixture-user", "idToken":"fixture-sign-in",
                "email":null, "accessToken":"fixture-access", "refreshToken":"fixture-refresh",
                "expiresAt":4102444800000_i64, "earliestRefreshAt":null,
                "scopes":["chatgpt.tokens.use.direct"]
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(state.join("settings.json"), json!({
        "defaultRuntimeMode":"approval-required",
        "providerInstances":{
            "codex":{"driver":"codex","enabled":false},
            "codex-managed":{"driver":"codex","enabled":true,"usageAccess":"allowed",
                "config":{"setupMode":"managed","binaryPath":"ignored","launchArgs":"--oss","homePath":shared},
                "environment":[{"name":"T3_FIXTURE_MANAGED_CODEX","value":"1"},
                    {"name":"OPENAI_BASE_URL","value":"https://example.invalid"}]}
        }
    }).to_string()).unwrap();

    let mut host = cli(&home, &bin);
    host.env("OPENAI_API_KEY", "ambient-fixture")
        .env("ACCESS_TOKEN", "ambient-fixture")
        .env("T3CODE_CODEX_LAUNCH_ARGS", "--oss");
    let _server = server_with_command(&home, host);
    let reply: Value = serde_json::from_str(&command(
        &home,
        &bin,
        &[
            "thread",
            "start",
            project.to_str().unwrap(),
            "fixture first",
            "--provider",
            "codex-managed",
            "--model",
            "fixture-model",
            "--json",
        ],
    ))
    .unwrap();
    let db = Connection::open(state.join("statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    wait(&db, reply["runId"].as_str().unwrap(), "completed");
    let tokens_on_timeline: i64 = db.query_row(
        "SELECT count(*) FROM orchestration_v2_projection_messages WHERE payload_json LIKE '%fixture-access%'",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(tokens_on_timeline, 0);
}

#[test]
fn cursor_turns_discover_the_packaged_sdk_worker_and_use_instance_credentials() {
    use sha2::{Digest, Sha256};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("t3");
    let bin = temp.path().join("bin");
    let project = temp.path().join("project");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&project).unwrap();
    command(&home, &bin, &["project", "add", project.to_str().unwrap()]);
    let state = home.join("userdata");
    fs::create_dir_all(state.join("secrets")).unwrap();
    for (id, expires) in [("cursor-fixture", 1_i64), ("cursor-expired", 1)] {
        let hash = Sha256::digest(format!("6:cursor{id}"));
        fs::write(
            state.join(format!("secrets/provider-auth-{hash:x}.bin")),
            json!({
                "version":1, "backendUrl":"https://example.invalid", "createdAtMs":0,
                "apiKey":"expired-fixture-key", "apiKeyExpiresAtMs":expires,
            })
            .to_string(),
        )
        .unwrap();
    }
    fs::write(state.join("settings.json"), json!({
        "defaultRuntimeMode":"approval-required",
        "providerInstances":{
            "cursor-fixture":{"driver":"cursor","enabled":true,
                "config":{"binaryPath":"missing-cursor-cli","apiEndpoint":"https://example.invalid"},
                "environment":[{"name":"CURSOR_API_KEY","value":" fixture-cursor-key "}]},
            "cursor-expired":{"driver":"cursor","enabled":true}
        }
    }).to_string()).unwrap();
    let native = Path::new(env!("CARGO_BIN_EXE_appz-code"));
    let package = temp.path().join("package");
    fs::create_dir(&package).unwrap();
    let packaged_native = package.join(format!("t3-native{}", std::env::consts::EXE_SUFFIX));
    if fs::hard_link(native, &packaged_native).is_err() {
        fs::copy(native, &packaged_native).unwrap();
    }
    // Node stands in for the single executable and treats the private subcommand as its script.
    let node = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    assert!(node.status.success());
    let node = String::from_utf8(node.stdout).unwrap();
    let worker_name = format!("t3{}", std::env::consts::EXE_SUFFIX);
    let fixture = include_str!("cursor_sdk_worker_fixture.cjs");
    for directory in [&package, &project] {
        let worker = directory.join(&worker_name);
        if fs::hard_link(node.trim(), &worker).is_err() {
            fs::copy(node.trim(), &worker).unwrap();
        }
        fs::write(directory.join("__cursor-sdk-worker"), fixture).unwrap();
    }
    let mut host = cli_with_executable(&home, &project, &packaged_native);
    host.current_dir(&project)
        .env("CURSOR_API_KEY", "ambient-cursor-key")
        .env_remove("T3CODE_CURSOR_SDK_WORKER");
    let _server = server_with_command(&home, host);
    let db = Connection::open(state.join("statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let start = |id: &str, prompt: &str| -> Value {
        serde_json::from_str(&command(
            &home,
            &bin,
            &[
                "thread",
                "start",
                project.to_str().unwrap(),
                prompt,
                "--provider",
                id,
                "--model",
                "auto",
                "--json",
            ],
        ))
        .unwrap()
    };
    let first = start("cursor-fixture", "new turn");
    wait(&db, first["runId"].as_str().unwrap(), "completed");
    let stored = Sha256::digest("6:cursorcursor-fixture");
    fs::write(
        state.join(format!("secrets/provider-auth-{stored:x}.bin")),
        json!({
            "version":1, "backendUrl":"https://example.invalid", "createdAtMs":0,
            "apiKey":"fixture-cursor-key", "apiKeyExpiresAtMs":4102444800000_i64,
        })
        .to_string(),
    )
    .unwrap();
    let mut settings: Value =
        serde_json::from_slice(&fs::read(state.join("settings.json")).unwrap()).unwrap();
    settings["providerInstances"]["cursor-fixture"]["environment"] = json!([]);
    fs::write(state.join("settings.json"), settings.to_string()).unwrap();
    let tid = first["threadId"].as_str().unwrap();
    command(
        &home,
        &bin,
        &["thread", "send", tid, "continued turn", "--wait", "--json"],
    );
    assert_eq!(
        fs::read_to_string(project.join("cursor-sdk-operations")).unwrap(),
        "create\nresume\n"
    );
    let outputs: i64 = db.query_row(
        "SELECT count(*) FROM orchestration_v2_projection_messages WHERE role='assistant' AND json_extract(payload_json,'$.text')='early-late'",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(outputs, 2);
    for (provider, prompt, expected) in [
        (
            "cursor-expired",
            "no valid credential",
            "Sign in with Grok Build",
        ),
        (
            "cursor-fixture",
            "worker error",
            "Grok Build SDK worker rejected",
        ),
        (
            "cursor-fixture",
            "missing worker",
            "Grok Build SDK worker is missing",
        ),
    ] {
        if prompt == "missing worker" {
            fs::remove_file(package.join(&worker_name)).unwrap();
        }
        let run = start(provider, prompt);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let reason: Option<String> = db
                .query_row(
                    "SELECT error FROM native_provider_jobs WHERE run_id=?1",
                    [run["runId"].as_str().unwrap()],
                    |row| row.get(0),
                )
                .unwrap();
            if let Some(reason) = reason {
                assert!(reason.contains(expected), "{reason}");
                assert!(!reason.contains("fixture-cursor-key"), "{reason}");
                break;
            }
            assert!(Instant::now() < deadline, "Expected failed Cursor run");
            thread::sleep(Duration::from_millis(30));
        }
    }
}

#[test]
fn auto_launch_checks_quota_before_selecting_the_provider() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let bin = temp.path().join("bin");
    let cwd = temp.path().join("project");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("workspace"), "").unwrap();
    let executable = |name: &str| bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let codex = executable("codex-exhausted");
    let claude = executable("claude");
    compiler::copy_fixture("usage_codex", &codex);
    compiler::copy_fixture("provider", &claude);
    command(&home, &bin, &["project", "add", cwd.to_str().unwrap()]);
    let mut settings = json!({
        "defaultRuntimeMode":"approval-required",
        "providerInstances":{
            "codex":{"driver":"codex","usageAccess":"allowed","config":{"binaryPath":codex}},
            "codex-secondary":{"driver":"codex","usageAccess":"allowed","config":{"binaryPath":codex}},
            "claudeAgent":{"driver":"claudeAgent","config":{"binaryPath":claude}}
        },
        "fallbackModelSelection":{"instanceId":"claudeAgent","model":"haiku",
            "options":[{"id":"effort","value":"low"}]}
    });
    let save = |settings: &Value| {
        fs::write(home.join("userdata/settings.json"), settings.to_string()).unwrap()
    };
    save(&settings);
    let _server = server(&home, &bin);
    let start = [
        "thread",
        "start",
        cwd.to_str().unwrap(),
        "fixture launch",
        "--auto",
        "--json",
    ];
    let outputs = thread::scope(|scope| {
        let launch = || serde_json::from_str::<Value>(&command(&home, &bin, &start)).unwrap();
        let first = scope.spawn(launch);
        [launch(), first.join().unwrap()]
    });
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    for output in outputs {
        assert_eq!(output["modelSelection"], settings["fallbackModelSelection"]);
        wait(&db, output["runId"].as_str().unwrap(), "completed");
    }

    settings["fallbackModelSelection"] = json!({"instanceId":"codex-secondary","model":"gpt-6-luna",
        "options":[{"id":"reasoningEffort","value":"low"}]});
    save(&settings);
    let blocked = cli(&home, &bin).args(start).output().unwrap();
    assert!(!blocked.status.success());
    let error = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        error.contains("codex-secondary") && error.contains("2100-01-01"),
        "{error}"
    );

    let explicit: Value = serde_json::from_str(&command(
        &home,
        &bin,
        &[
            "thread",
            "start",
            cwd.to_str().unwrap(),
            "fixture launch",
            "--json",
            "--provider",
            "codex",
            "--model",
            "fixture-model",
        ],
    ))
    .unwrap();
    assert_eq!(explicit["modelSelection"]["model"], "fixture-model");

    settings["providerInstances"]["codex"]["usageAccess"] = "denied".into();
    save(&settings);
    let without_consent: Value = serde_json::from_str(&command(&home, &bin, &start)).unwrap();
    assert_eq!(without_consent["modelSelection"]["model"], "gpt-6.1-sol");
}

#[test]
fn original_turn_resumes_after_resolving_a_rebase_conflict() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let bin = home.join("bin");
    let remote = temp.path().join("remote");
    let repo = temp.path().join("repo");
    let worktree = temp.path().join("thread");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&remote).unwrap();
    let git = |cwd: &Path, args: &[&str]| {
        let output = Command::new("git")
            .current_dir(cwd)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "core.editor=true",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&remote, &["init", "-b", "main"]);
    fs::write(remote.join("workspace"), "original\n").unwrap();
    git(&remote, &["add", "workspace"]);
    git(&remote, &["commit", "-m", "base"]);
    git(
        temp.path(),
        &["clone", remote.to_str().unwrap(), repo.to_str().unwrap()],
    );
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "thread",
            worktree.to_str().unwrap(),
            "main",
        ],
    );
    git(
        &worktree,
        &[
            "config",
            "branch.thread.t3-merge-base-ref",
            "refs/remotes/origin/main",
        ],
    );
    let provider = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    compiler::copy_fixture("provider", &provider);
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let search = Path::new(&path);
    command(&home, search, &["project", "add", repo.to_str().unwrap()]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({
            "defaultRuntimeMode":"approval-required",
            "providerInstances":{"codex":{"config":{"binaryPath":provider}}}
        })
        .to_string(),
    )
    .unwrap();
    let mut running_server = Some(server(&home, search));
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let first: Value = serde_json::from_str(&command(
        &home,
        search,
        &[
            "thread",
            "start",
            repo.to_str().unwrap(),
            "fixture first",
            "--provider",
            "codex",
            "--model",
            "fixture-model",
            "--json",
        ],
    ))
    .unwrap();
    let tid = first["threadId"].as_str().unwrap();
    wait(&db, first["runId"].as_str().unwrap(), "completed");
    db.execute(
        "UPDATE orchestration_v2_projection_threads
         SET payload_json=json_set(payload_json,'$.worktreePath',?2,'$.branch','thread')
         WHERE thread_id=?1",
        params![tid, worktree.to_str().unwrap()],
    )
    .unwrap();
    design_worktree_turns(
        &home,
        search,
        &db,
        &repo,
        &worktree,
        tid,
        first["projectId"].as_str().unwrap(),
    );
    for scenario in ["live", "restart", "abort"] {
        for (cwd, side) in [(&worktree, "thread"), (&remote, "upstream")] {
            let edit = format!("{side} edit for {scenario}");
            fs::write(cwd.join("workspace"), &edit).unwrap();
            git(cwd, &["commit", "-am", &edit]);
        }
        let submitted: Value = serde_json::from_str(&command(
            &home,
            search,
            &["thread", "send", tid, "fixture continuation", "--json"],
        ))
        .unwrap();
        let rid = submitted["runId"].as_str().unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let (state, reason): (String, Option<String>) = db
                .query_row(
                    "SELECT state,error FROM native_provider_jobs WHERE run_id=?1",
                    [rid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            if state == "queued"
                && reason
                    .as_deref()
                    .is_some_and(|text| text.contains("resume automatically"))
            {
                break;
            }
            assert!(
                state != "failed" && Instant::now() < deadline,
                "{scenario}: {state}: {reason:?}"
            );
            thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(
            git(&worktree, &["diff", "--name-only", "--diff-filter=U"]),
            "workspace"
        );
        if scenario == "restart" {
            drop(running_server.take());
        }
        if scenario == "abort" {
            let enqueue = || {
                let response: Value = serde_json::from_str(&command(
                    &home,
                    search,
                    &["thread", "send", tid, "fixture continuation", "--json"],
                ))
                .unwrap();
                response["runId"].as_str().unwrap().to_owned()
            };
            let queued = enqueue();
            git(&worktree, &["rebase", "--abort"]);
            wait(&db, rid, "interrupted");
            let assert_held = |run_id: &str| {
                let state: (String, Option<bool>) = db
                    .query_row(
                        "SELECT status,json_extract(payload_json,'$.queueHeld')
                     FROM orchestration_v2_projection_runs WHERE run_id=?1",
                        [run_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(state, ("queued".into(), Some(true)));
            };
            assert_held(&queued);
            let later = enqueue();
            assert_held(&later);
            assert_eq!(git(&worktree, &["status", "--porcelain"]), "");

            // Integrate the base while the queue is held, then send the composer's Resume command.
            git(&worktree, &["rebase", "-X", "theirs", "FETCH_HEAD"]);
            resume_rebase_test_queue(&home, search, tid, rid);
            wait(&db, &queued, "completed");
            wait(&db, &later, "completed");
            wait(&db, rid, "interrupted");
            let starts = db.prepare(
                "SELECT json_extract(payload_json,'$.id') FROM orchestration_events
                 WHERE stream_id=?1 AND event_type='run.updated'
                   AND json_extract(payload_json,'$.status')='running'
                   AND json_extract(payload_json,'$.id') IN (?2,?3)
                 -- A run reports running again once its provider attempt starts; count each start once.
                 GROUP BY json_extract(payload_json,'$.id') ORDER BY min(sequence)"
            ).unwrap().query_map(params![tid, queued, later], |row| row.get::<_, String>(0))
                .unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
            assert_eq!(starts, [queued, later]);
            let replayed: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_messages WHERE message_id='resume-marker')",
                [], |row| row.get(0)
            ).unwrap();
            assert!(!replayed);
        } else {
            fs::write(worktree.join("workspace"), "resolved\n").unwrap();
            git(&worktree, &["add", "workspace"]);
            git(&worktree, &["rebase", "--continue"]);
            if running_server.is_none() {
                running_server = Some(server(&home, search));
            }
            wait(&db, rid, "completed");
        }
        let replies: i64 = db.query_row(
            "SELECT count(*) FROM orchestration_v2_projection_messages WHERE run_id=?1 AND role='assistant'",
            [rid], |row| row.get(0)
        ).unwrap();
        assert_eq!(replies, i64::from(scenario != "abort"));
    }
}

fn design_worktree_turns(
    home: &Path,
    search: &Path,
    db: &Connection,
    repo: &Path,
    worktree: &Path,
    tid: &str,
    project: &str,
) {
    let select = |path| {
        command(
            home,
            search,
            &["design", "select", path, "--project", project],
        );
    };
    let send = |text, design| {
        let mut args = vec!["thread", "send", tid, text, "--json"];
        if design {
            args.push("--design");
        }
        let response: Value = serde_json::from_str(&command(home, search, &args)).unwrap();
        response["runId"].as_str().unwrap().to_owned()
    };
    fs::write(repo.join("DESIGN.md"), "ROOT-RULE").unwrap();
    select("DESIGN.md");
    let start: Value = serde_json::from_str(&command(
        home,
        search,
        &[
            "thread",
            "start",
            project,
            "fixture design ROOT-RULE",
            "--provider",
            "codex",
            "--model",
            "fixture-model",
            "--design",
            "--json",
        ],
    ))
    .unwrap();
    wait(db, start["runId"].as_str().unwrap(), "completed");
    let marker = home.join("design-provider-ran");
    assert_eq!(fs::read_to_string(&marker).unwrap(), "ROOT-RULE");
    fs::write(worktree.join("DESIGN.md"), "WORKTREE-RULE").unwrap();
    wait(db, &send("fixture design WORKTREE-RULE", true), "completed");
    assert_eq!(fs::read_to_string(&marker).unwrap(), "WORKTREE-RULE");
    wait(db, &send("fixture continuation", false), "completed");
    let gate = send("fixture design gate", false);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !home.join("design-gate-ready").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(30));
    }
    let queued = send("fixture design UPDATED-RULE", true);
    fs::write(worktree.join("DESIGN.md"), "UPDATED-RULE").unwrap();
    fs::write(repo.join("other.md"), "WRONG-RULE").unwrap();
    select("other.md");
    fs::write(home.join("design-gate-open"), "").unwrap();
    wait(db, &gate, "completed");
    wait(db, &queued, "completed");
    assert_eq!(fs::read_to_string(&marker).unwrap(), "UPDATED-RULE");
    let recorded: String = db.query_row("SELECT json_extract(payload_json,'$.text') FROM orchestration_v2_projection_messages WHERE run_id=?1 AND role='user'", [&queued], |r| r.get(0)).unwrap();
    assert_eq!(recorded, "fixture design UPDATED-RULE");
    let missing = send("fixture design MISSING-RULE", true);
    wait(db, &missing, "failed");
    let error: String = db
        .query_row(
            "SELECT error FROM native_provider_jobs WHERE run_id=?1",
            [&missing],
            |r| r.get(0),
        )
        .unwrap();
    assert!(error.contains("other.md"), "{error}");
    assert!(!home.join("unexpected-design-provider").exists());
    fs::remove_file(worktree.join("DESIGN.md")).unwrap();
}

fn resume_rebase_test_queue(home: &Path, search: &Path, thread: &str, stopped_run: &str) {
    use tungstenite::{Message, connect, stream::MaybeTlsStream};

    let runtime: Value =
        serde_json::from_slice(&fs::read(home.join("userdata/server-runtime.json")).unwrap())
            .unwrap();
    let port = runtime["port"].as_u64().unwrap();
    let origin = format!("http://127.0.0.1:{port}");
    let token = command(
        home,
        search,
        &[
            "pair",
            "--scope",
            "orchestration:read",
            "--scope",
            "orchestration:operate",
        ],
    );
    let credential = token
        .lines()
        .find_map(|line| line.strip_prefix("Token: "))
        .unwrap();
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .build();
    let redeemed = agent
        .post(&format!("{origin}/api/auth/browser-session"))
        .set("Content-Type", "application/json")
        .send_string(&json!({"credential":credential}).to_string())
        .unwrap();
    let cookie = redeemed
        .header("Set-Cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let ticket: Value = serde_json::from_str(
        &agent
            .post(&format!("{origin}/api/auth/websocket-ticket/rpc"))
            .set("Cookie", cookie)
            .call()
            .unwrap()
            .into_string()
            .unwrap(),
    )
    .unwrap();
    let (mut ws, _) = connect(format!(
        "ws://127.0.0.1:{port}/ws?orchestrationProtocol=2&wsTicket={}",
        ticket["ticket"].as_str().unwrap()
    ))
    .unwrap();
    if let MaybeTlsStream::Plain(stream) = ws.get_mut() {
        stream
            .set_read_timeout(Some(Duration::from_secs(6)))
            .unwrap();
    }
    ws.send(Message::Text(json!({
        "_tag":"Request", "id":"resume-after-abort", "tag":"orchestration.dispatchCommand",
        "payload":{"type":"message.dispatch", "commandId":"resume-after-abort", "threadId":thread,
            "messageId":"resume-marker", "createdBy":"user", "creationSource":"web",
            "text":"Continue from where you left off.", "attachments":[],
            "manualContinuationOfRunId":stopped_run, "dispatchMode":{"type":"start_immediately"}},
        "headers":[]
    }).to_string().into())).unwrap();
    let response: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(response["exit"]["_tag"], "Success", "{response}");
}

fn text_pdf() -> Vec<u8> {
    let stream = "BT /F1 14 Tf 72 720 Td (T3 document sidecar fixture) Tj ET\n";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
    }
    let xref = pdf.len();
    pdf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(
        pdf,
        "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
    )
    .unwrap();
    pdf
}
#[test]
fn cli_persists_native_provider_turns_and_recovers_queue() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("t3,home");
    let home = state.as_path();
    let bin = home.join("bin");
    let cwd = home.join("project");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("workspace"), "test").unwrap();
    let exe = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    compiler::copy_fixture("provider", &exe);
    fs::copy(
        &exe,
        bin.join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        }),
    )
    .unwrap();
    let path = cwd.to_str().unwrap();
    command(home, &bin, &["project", "add", path]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({"defaultRuntimeMode":"approval-required"}).to_string(),
    )
    .unwrap();
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let first_server = server(home, &bin);
    browser_turns(home, &bin, &db);
    for (instance, expected) in [
        ("codex", "Codex response"),
        ("claudeAgent", "Claude response"),
    ] {
        let raw = command(
            home,
            &bin,
            &[
                "thread",
                "start",
                path,
                "fixture first",
                "--provider",
                instance,
                "--model",
                "fixture-model",
                "--json",
            ],
        );
        let start: Value = serde_json::from_str(&raw).unwrap();
        let tid = start["threadId"].as_str().unwrap();
        let rid = start["runId"].as_str().unwrap();
        wait(&db, rid, "completed");
        let session = || -> (String, i64) {
            db.query_row("SELECT scopes,CAST(round((julianday(expires_at)-julianday(issued_at))*1440) AS INTEGER) FROM auth_sessions WHERE subject='mcp-client' ORDER BY rowid DESC LIMIT 1",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap()
        };
        let (scopes, minutes) = session();
        assert!(scopes.contains("orchestration:operate"), "{scopes}");
        assert_eq!(minutes, 10, "start");
        let result = command(
            home,
            &bin,
            &[
                "thread",
                "send",
                tid,
                "fixture continuation",
                "--wait",
                "--json",
            ],
        );
        assert!(result.contains(expected), "{result}");
        assert_eq!(session().1, 30 * 24 * 60, "a wait has no upper bound");
        for args in [
            vec!["thread", "list", "--project", path, "--json"],
            vec!["thread", "show", tid, "--json"],
        ] {
            assert!(command(home, &bin, &args).contains(tid));
            assert_eq!(
                session(),
                (r#"["orchestration:read"]"#.into(), 10),
                "{args:?}"
            );
        }
        let shown: Value = serde_json::from_str(&command(
            home,
            &bin,
            &["thread", "show", tid, "--messages", "1", "--json"],
        ))
        .unwrap();
        let latest = shown["messages"].as_array().unwrap();
        assert_eq!(latest.len(), 1, "{shown}");
        assert_eq!(latest[0]["text"], expected, "{shown}");
        let stored:i64=db.query_row("SELECT count(*) FROM orchestration_v2_projection_messages WHERE message_id=?1 AND thread_id=?2",params![latest[0]["messageId"].as_str(),tid],|r|r.get(0)).unwrap();
        assert_eq!(stored, 1, "{shown}");
        let rows:i64=db.query_row("SELECT count(*) FROM orchestration_v2_projection_messages WHERE thread_id=?1 AND role='assistant' AND json_extract(payload_json,'$.text')=?2",params![tid,expected],|r|r.get(0)).unwrap();
        assert_eq!(rows, 2);
        let events:i64=db.query_row("SELECT count(*) FROM orchestration_events WHERE stream_id=?1 AND event_type='message.updated' AND application_event_version=2",[tid],|r|r.get(0)).unwrap();
        assert_eq!(events, 4);
        let compact = || {
            let result = command(
                home,
                &bin,
                &["thread", "send", tid, "/compact", "--design", "--json"],
            );
            serde_json::from_str::<Value>(&result).unwrap()["runId"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let native = || {
            db.query_row(
                "SELECT native_session FROM native_provider_threads WHERE thread_id=?1",
                [tid],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
        };
        let old_session = native();
        let reject = cwd.join("reject-compaction");
        fs::write(&reject, "").unwrap();
        wait(&db, &compact(), "failed");
        assert_eq!(native(), old_session);
        fs::remove_file(reject).unwrap();
        let compact_run = compact();
        wait(&db, &compact_run, "completed");
        assert_eq!(native(), "12345678-1234-4abc-8123-123456789abd");
        let compacted: i64 = db.query_row(
            "SELECT count(*) FROM orchestration_v2_projection_turn_items WHERE run_id=?1 AND type='compaction'",
            [&compact_run], |row| row.get(0),
        ).unwrap();
        assert_eq!(compacted, 1);
        let continued = command(
            home,
            &bin,
            &[
                "thread",
                "send",
                tid,
                "fixture compact continuation",
                "--wait",
                "--json",
            ],
        );
        assert!(continued.contains(expected), "{continued}");

        let start: Value = serde_json::from_str(&command(
            home,
            &bin,
            &[
                "thread",
                "start",
                path,
                "fixture huge context",
                "--provider",
                instance,
                "--model",
                "fixture-model",
                "--json",
            ],
        ))
        .unwrap();
        let auto_thread = start["threadId"].as_str().unwrap();
        wait(&db, start["runId"].as_str().unwrap(), "completed");
        let sent: Value = serde_json::from_str(&command(
            home,
            &bin,
            &[
                "thread",
                "send",
                auto_thread,
                "fixture automatic continuation",
                "--json",
            ],
        ))
        .unwrap();
        let run = sent["runId"].as_str().unwrap();
        wait(&db, run, "completed");
        let automatic: i64 = db.query_row(
            "SELECT count(*) FROM orchestration_v2_projection_turn_items WHERE run_id=?1 AND type='compaction'",
            [run], |row| row.get(0),
        ).unwrap();
        assert_eq!(automatic, 1);
    }
    let start: Value = serde_json::from_str(&command(
        home,
        &bin,
        &["thread", "start", path, "fixture cancellation", "--json"],
    ))
    .unwrap();
    let tid = start["threadId"].as_str().unwrap();
    let rid = start["runId"].as_str().unwrap();
    wait(&db, rid, "running");
    let queued: Value = serde_json::from_str(&command(
        home,
        &bin,
        &["thread", "send", tid, "fixture first", "--json"],
    ))
    .unwrap();
    assert_eq!(queued["delivery"], "queued");
    drop(first_server);
    let _replacement = server(home, &bin);
    wait(&db, rid, "interrupted");
    wait(&db, queued["runId"].as_str().unwrap(), "completed");
}

#[test]
fn native_turns_expose_the_same_skill_library_on_launch_and_resume() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("T3 state with spaces");
    let bin = home.join("bin");
    let cwd = home.join("project");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("workspace"), "test").unwrap();
    let codex = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    let claude = bin.join(if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    });
    compiler::copy_fixture("provider", &codex);
    fs::copy(&codex, claude).unwrap();
    command(&home, &bin, &["project", "add", cwd.to_str().unwrap()]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({"defaultRuntimeMode":"approval-required"}).to_string(),
    )
    .unwrap();
    let bundle = temp.path().join("Provider fixture source");
    fs::create_dir_all(bundle.join("references")).unwrap();
    fs::write(bundle.join("SKILL.md"),
        "---\nname: provider-fixture\ndescription: Locate an MCP fixture.\n---\nRead the bundled reference.\n",
    ).unwrap();
    fs::write(
        bundle.join("references/check value.txt"),
        "fixture-reference-value",
    )
    .unwrap();
    command(&home, &bin, &["skills", "add", bundle.to_str().unwrap()]);
    let _server = server(&home, &bin);
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let inspect = |run: &Value, provider: &str, prompt: &str, resumed: bool| {
        let rid = run["runId"].as_str().unwrap();
        wait(&db, rid, "completed");
        let stored: String = db.query_row(
            "SELECT json_extract(payload_json,'$.text') FROM orchestration_v2_projection_messages
             WHERE run_id=?1 AND role='user'", [rid], |row| row.get(0),
        ).unwrap();
        assert_eq!(stored, prompt);
        let args_path = cwd.join("provider-args");
        let args = fs::read_to_string(&args_path).unwrap();
        fs::remove_file(args_path).unwrap();
        let argv: Vec<_> = args.lines().collect();
        let is_codex = provider == "codex";
        let resume_flag = if is_codex { "resume" } else { "--resume" };
        assert_eq!(
            argv.windows(2)
                .any(|pair| pair == [resume_flag, "12345678-1234-4abc-8123-123456789abc",]),
            resumed
        );
        let config = if is_codex {
            let mut servers = json!({});
            for pair in argv.windows(2).filter(|pair| pair[0] == "-c") {
                if let Some((key, value)) = pair[1]
                    .strip_prefix("mcp_servers.")
                    .and_then(|arg| arg.split_once('='))
                {
                    // Whole-table servers (`mcp_servers.t3-preview={...}`, used by Preview) are not skills.
                    let Some((server, field)) = key.split_once('.') else {
                        continue;
                    };
                    servers[server][field] = serde_json::from_str::<Value>(value).unwrap();
                }
            }
            servers
        } else {
            let mut configurations = argv.windows(2).filter(|pair| pair[0] == "--mcp-config");
            let config: Value = serde_json::from_str(configurations.next().unwrap()[1]).unwrap();
            assert!(configurations.next().is_none());
            let tools = argv
                .iter()
                .position(|arg| *arg == "--allowedTools")
                .unwrap();
            assert_eq!(
                argv[tools + 1..],
                [
                    "mcp__t3_skills__t3_skill_list",
                    "mcp__t3_skills__t3_skill_load",
                    "mcp__t3_skills__t3_skill_read_file",
                ]
            );
            config["mcpServers"].clone()
        };
        assert_eq!(
            config["t3_delivered_files"]["args"][0],
            "__deliver-files-mcp"
        );
        assert_eq!(config["t3_delivered_files"]["args"][2], rid);
        assert_eq!(config["t3_skills"]["args"][0], "__skills-mcp", "{config}");
        assert_eq!(
            Path::new(config["t3_skills"]["args"][1].as_str().unwrap()),
            home.join("userdata")
        );
        let server = &config["t3_skills"];
        let mut child = Command::new(server["command"].as_str().unwrap())
            .args(
                server["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|arg| arg.as_str().unwrap()),
            )
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut input = child.stdin.take().unwrap();
            for (index, (method, params)) in [
                (
                    "initialize",
                    json!({"protocolVersion":"2025-11-25","capabilities":{},
                    "clientInfo":{"name":"provider-fixture","version":"1"}}),
                ),
                (
                    "tools/call",
                    json!({"name":"t3_skill_list","arguments":{"query":"fixture"}}),
                ),
                (
                    "tools/call",
                    json!({"name":"t3_skill_load","arguments":{"name":"provider-fixture"}}),
                ),
                (
                    "tools/call",
                    json!({"name":"t3_skill_read_file","arguments":{
                    "name":"provider-fixture","path":"references/check value.txt"}}),
                ),
            ]
            .into_iter()
            .enumerate()
            {
                writeln!(
                    input,
                    "{}",
                    json!({"jsonrpc":"2.0","id":index,"method":method,"params":params})
                )
                .unwrap();
                if index == 0 {
                    writeln!(
                        input,
                        "{}",
                        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
                    )
                    .unwrap();
                }
            }
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "skill MCP exited with {}",
            output.status
        );
        let replies: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 4, "{replies:?}");
        assert!(
            replies[0]["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("t3_skill_list")
        );
        assert_eq!(
            replies[1]["result"]["structuredContent"]["skills"][0]["name"],
            "provider-fixture"
        );
        assert!(
            replies[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Read the bundled reference.")
        );
        assert_eq!(
            replies[3]["result"]["content"][0]["text"],
            "fixture-reference-value"
        );
    };
    for provider in ["codex", "claudeAgent"] {
        let prompt = "fixture skill launch";
        let start: Value = serde_json::from_str(&command(
            &home,
            &bin,
            &[
                "thread",
                "start",
                cwd.to_str().unwrap(),
                prompt,
                "--provider",
                provider,
                "--model",
                "fixture-model",
                "--json",
            ],
        ))
        .unwrap();
        inspect(&start, provider, prompt, false);
        let prompt = "fixture skill resume";
        let sent: Value = serde_json::from_str(&command(
            &home,
            &bin,
            &[
                "thread",
                "send",
                start["threadId"].as_str().unwrap(),
                prompt,
                "--json",
            ],
        ))
        .unwrap();
        inspect(&sent, provider, prompt, true);
    }
    for path in [
        home.join(".codex/skills"),
        home.join(".claude/skills"),
        cwd.join(".agents/skills"),
        cwd.join(".claude/skills"),
    ] {
        assert!(
            !path.exists(),
            "unexpected provider skill directory {}",
            path.display()
        );
    }
}

#[test]
fn claude_session_that_cannot_be_resumed_is_not_asked_for_again() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let cwd = home.join("project");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("workspace"), "test").unwrap();
    let exe = bin.join(if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    });
    compiler::copy_fixture("provider", &exe);
    let path = cwd.to_str().unwrap();
    command(home, &bin, &["project", "add", path]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({"defaultRuntimeMode":"approval-required"}).to_string(),
    )
    .unwrap();
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let _server = server(home, &bin);
    let start: Value = serde_json::from_str(&command(
        home,
        &bin,
        &[
            "thread",
            "start",
            path,
            "fixture first",
            "--provider",
            "claudeAgent",
            "--model",
            "fixture-model",
            "--json",
        ],
    ))
    .unwrap();
    let tid = start["threadId"].as_str().unwrap();
    wait(&db, start["runId"].as_str().unwrap(), "completed");
    let send = |prompt: &str| -> String {
        let sent: Value = serde_json::from_str(&command(
            home,
            &bin,
            &["thread", "send", tid, prompt, "--json"],
        ))
        .unwrap();
        sent["runId"].as_str().unwrap().to_owned()
    };
    let lost = send("fixture lost session");
    wait(&db, &lost, "failed");
    wait(&db, &send("fixture lost session"), "completed");
    let error: String = db
        .query_row(
            "SELECT error FROM native_provider_jobs WHERE run_id=?1",
            [&lost],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        error.contains("starts a new session without the earlier conversation"),
        "{error}"
    );
}

#[test]
fn restart_cancels_runs_left_running_by_another_server() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let cwd = home.join("project");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("workspace"), "test").unwrap();
    let exe = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    compiler::copy_fixture("provider", &exe);
    let path = cwd.to_str().unwrap();
    command(home, &bin, &["project", "add", path]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({"defaultRuntimeMode":"approval-required"}).to_string(),
    )
    .unwrap();
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let first = server(home, &bin);
    let start: Value = serde_json::from_str(&command(
        home,
        &bin,
        &["thread", "start", path, "fixture first", "--json"],
    ))
    .unwrap();
    let rid = start["runId"].as_str().unwrap();
    wait(&db, rid, "completed");
    drop(first);
    // The old Node server owned this run, so the Rust server has no job for it.
    // Node names the root node `node:run:<id>:root`, and the run may wait on an approval.
    let item =
        json!({"id":"item:node-command","type":"command_execution","status":"running"}).to_string();
    let request=json!({"id":"request:node","kind":"approval","status":"pending","responseCapability":{"type":"live"}}).to_string();
    db.execute_batch(&format!(
        "UPDATE orchestration_v2_projection_runs SET status='running',completed_at=NULL,
           payload_json=json_set(payload_json,'$.status','running','$.completedAt',NULL,'$.rootNodeId','node:run:{rid}:root','$.providerThreadId','provider-thread:node')
           WHERE run_id='{rid}';
         UPDATE orchestration_v2_projection_nodes SET status='running',completed_at=NULL,node_id='node:run:{rid}:root',root_node_id='node:run:{rid}:root',
           payload_json=json_set(payload_json,'$.id','node:run:{rid}:root','$.rootNodeId','node:run:{rid}:root') WHERE run_id='{rid}';
         INSERT INTO orchestration_v2_projection_runtime_requests(runtime_request_id,thread_id,node_id,kind,status,created_at,payload_json)
           SELECT 'request:node',thread_id,'node:run:{rid}:root','approval','pending',requested_at,'{request}'
           FROM orchestration_v2_projection_runs WHERE run_id='{rid}';
         INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
           SELECT 'item:node-command',thread_id,run_id,'node:'||run_id,1000,'command_execution','running',requested_at,'{item}'
           FROM orchestration_v2_projection_runs WHERE run_id='{rid}';
         DELETE FROM native_provider_jobs WHERE run_id='{rid}';")).unwrap();
    let _second = server(home, &bin);
    let end = Instant::now() + Duration::from_secs(20);
    let status = || {
        db.query_row("SELECT status,json_extract(payload_json,'$.status'),completed_at IS NOT NULL FROM orchestration_v2_projection_runs WHERE run_id=?1",[rid],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,bool>(2)?))).unwrap()
    };
    while status().0 == "running" {
        assert!(Instant::now() < end, "run stayed running");
        thread::sleep(Duration::from_millis(60));
    }
    assert_eq!(status(), ("cancelled".into(), "cancelled".into(), true));
    let nodes: Vec<(String, String)> = db
        .prepare("SELECT node_id,status FROM orchestration_v2_projection_nodes WHERE run_id=?1")
        .unwrap()
        .query_map([rid], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        nodes,
        vec![(format!("node:run:{rid}:root"), "cancelled".into())],
        "no second root node"
    );
    let request:(String,String)=db.query_row("SELECT status,payload_json FROM orchestration_v2_projection_runtime_requests WHERE runtime_request_id='request:node'",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    let payload: Value = serde_json::from_str(&request.1).unwrap();
    assert_eq!(
        (
            request.0.as_str(),
            payload["status"].as_str(),
            payload["responseCapability"]["type"].as_str()
        ),
        ("expired", Some("expired"), Some("not_resumable")),
        "{payload}"
    );
    let item:(String,String)=db.query_row("SELECT status,json_extract(payload_json,'$.status') FROM orchestration_v2_projection_turn_items WHERE turn_item_id='item:node-command'",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(item, ("cancelled".into(), "cancelled".into()));
    let notice:String=db.query_row("SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE run_id=?1 AND type='system_notice'",[rid],|r|r.get(0)).unwrap();
    let notice: Value = serde_json::from_str(&notice).unwrap();
    assert_eq!(notice["title"], "Server restarted", "{notice}");
    assert_eq!(
        (
            notice["nodeId"].as_str(),
            notice["providerThreadId"].as_str()
        ),
        (
            Some(format!("node:run:{rid}:root").as_str()),
            Some("provider-thread:node")
        ),
        "{notice}"
    );
    assert_eq!(
        notice["message"],
        "Cancelled because the server restarted before the provider work completed.",
        "{notice}"
    );
    let events:i64=db.query_row("SELECT count(*) FROM orchestration_events WHERE json_extract(metadata_json,'$.runId')=?1 AND event_type='run.updated' AND json_extract(payload_json,'$.status')='cancelled'",[rid],|r|r.get(0)).unwrap();
    assert_eq!(events, 1, "subscribers learn the run ended");
}

#[test]
fn quiet_codex_turn_recovers_its_answer_and_original_completion_time() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let project = home.join("project");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&project).unwrap();
    compiler::copy_fixture(
        "provider",
        &bin.join(format!("codex{}", std::env::consts::EXE_SUFFIX)),
    );
    let path = project.to_str().unwrap();
    command(home, &bin, &["project", "add", path]);
    let _server = server(home, &bin);
    let start: Value = serde_json::from_str(&command(
        home,
        &bin,
        &[
            "thread",
            "start",
            path,
            "fixture missing completion",
            "--json",
        ],
    ))
    .unwrap();
    let rid = start["runId"].as_str().unwrap();
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(95);
    let completed_at =
        loop {
            let (status, at): (String, Option<String>) = db.query_row(
            "SELECT status,completed_at FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [rid], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
            if status == "completed" {
                break at.unwrap();
            }
            assert!(Instant::now() < deadline, "turn remained {status}");
            thread::sleep(Duration::from_millis(100));
        };
    let seconds: i64 = fs::read_to_string(home.join("fixture-completed-at"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        chrono::DateTime::parse_from_rfc3339(&completed_at)
            .unwrap()
            .timestamp(),
        seconds
    );
    let answers: Vec<String> = db.prepare("SELECT json_extract(payload_json,'$.text')
        FROM orchestration_v2_projection_messages WHERE run_id=?1 AND role='assistant' AND streaming=0")
        .unwrap().query_map([rid], |row| row.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
    assert_eq!(answers, ["Recovered answer"]);
}

/// The Node server projects each Codex item as it arrives, on a provider turn of the run's active
/// attempt; without that turn the web client keeps showing "Starting Codex".
#[test]
fn codex_items_reach_the_thread_while_the_turn_runs() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let cwd = home.join("project");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("workspace"), "test").unwrap();
    let exe = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    compiler::copy_fixture("provider", &exe);
    let path = cwd.to_str().unwrap();
    command(home, &bin, &["project", "add", path]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({"defaultRuntimeMode":"approval-required"}).to_string(),
    )
    .unwrap();
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let _server = server(home, &bin);
    let start: Value = serde_json::from_str(&command(
        home,
        &bin,
        &["thread", "start", path, "fixture tool progress", "--json"],
    ))
    .unwrap();
    let rid = start["runId"].as_str().unwrap();
    let item = |kind: &str| -> Option<Value> {
        db.query_row("SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE run_id=?1 AND type=?2 ORDER BY ordinal DESC LIMIT 1",params![rid,kind],|r|r.get::<_,String>(0)).ok().map(|raw|serde_json::from_str(&raw).unwrap())
    };
    let end = Instant::now() + Duration::from_secs(20);
    while item("command_execution").is_none() {
        assert!(Instant::now() < end, "no command item while Codex works");
        thread::sleep(Duration::from_millis(60));
    }
    // What the client reads to stop showing "Starting Codex".
    let run: Value = serde_json::from_str(
        &db.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [rid],
            |r| r.get::<_, String>(0),
        )
        .unwrap(),
    )
    .unwrap();
    let attempt = run["activeAttemptId"]
        .as_str()
        .expect("run has an active attempt")
        .to_owned();
    let (attempt_status,attempt_thread):(String,String)=db.query_row("SELECT status,provider_thread_id FROM orchestration_v2_projection_run_attempts WHERE attempt_id=?1",[&attempt],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(attempt_status, "running");
    assert_eq!(run["providerThreadId"], attempt_thread.as_str());
    let column: String = db
        .query_row(
            "SELECT provider_thread_id FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [rid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        column, attempt_thread,
        "a reloaded snapshot keeps the provider thread"
    );
    let (turn,turn_status):(String,String)=db.query_row("SELECT provider_turn_id,status FROM orchestration_v2_projection_provider_turns WHERE run_attempt_id=?1",[&attempt],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(turn_status, "running");
    let provider_thread:String=db.query_row("SELECT status FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id=?1",[&attempt_thread],|r|r.get(0)).unwrap();
    assert_eq!(provider_thread, "active");
    let running = item("command_execution").unwrap();
    assert_eq!(
        (running["status"].as_str(), running["input"].as_str()),
        (Some("running"), Some("bash -lc ls")),
        "{running}"
    );
    assert_eq!(running["providerTurnId"], turn.as_str());
    assert_eq!(running["providerThreadId"], attempt_thread.as_str());
    assert_eq!(running["nativeItemRef"]["strength"], "strong");
    let node: (String, String) = db
        .query_row(
            "SELECT kind,status FROM orchestration_v2_projection_nodes WHERE node_id=?1",
            [running["nodeId"].as_str().unwrap()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(node, ("tool_call".into(), "running".into()));
    let reasoning = item("reasoning").expect("reasoning item");
    assert_eq!(
        (
            reasoning["text"].as_str(),
            reasoning["status"].as_str(),
            reasoning["streaming"].as_bool()
        ),
        (Some("**Checking files**"), Some("completed"), Some(false))
    );
    fs::write(cwd.join("release-tool"), "").unwrap();
    wait(&db, rid, "completed");
    let done = item("command_execution").unwrap();
    assert_eq!(done["id"], running["id"], "the same item completes");
    assert_eq!(
        (
            done["status"].as_str(),
            done["output"].as_str(),
            done["exitCode"].as_i64()
        ),
        (Some("completed"), Some("workspace\n"), Some(0)),
        "{done}"
    );
    assert_eq!(item("file_change").unwrap()["fileName"], "src/lib.rs");
    let tool = item("dynamic_tool").unwrap();
    assert_eq!(
        (tool["toolName"].as_str(), tool["input"].clone()),
        (Some("docs.search"), json!({"q":"x"})),
        "{tool}"
    );
    assert_eq!(
        item("web_search").unwrap()["patterns"],
        json!(["rust sqlite"])
    );
    let todo = item("todo_list").unwrap();
    assert_eq!(
        todo["steps"],
        json!([{"id":"step-1","text":"Read","status":"completed"},{"id":"step-2","text":"Write","status":"pending"}]),
        "{todo}"
    );
    assert_eq!(
        item("assistant_message").unwrap()["providerTurnId"],
        turn.as_str()
    );
    let ended:(String,String)=db.query_row("SELECT t.status,a.status FROM orchestration_v2_projection_provider_turns t JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id=t.run_attempt_id WHERE t.provider_turn_id=?1",[&turn],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(ended, ("completed".into(), "completed".into()));
    let idle:String=db.query_row("SELECT status FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id=?1",[&attempt_thread],|r|r.get(0)).unwrap();
    assert_eq!(idle, "idle");
    for kind in [
        "run-attempt.updated",
        "provider-turn.updated",
        "provider-thread.updated",
        "node.updated",
    ] {
        let n:i64=db.query_row("SELECT count(*) FROM orchestration_events WHERE json_extract(metadata_json,'$.runId')=?1 AND event_type=?2",params![rid,kind],|r|r.get(0)).unwrap();
        assert!(n > 0, "no {kind} event reached subscribers");
    }
    // The browser receives the work items as Node sends them, with bodies fetched on demand.
    let tid = start["threadId"].as_str().unwrap();
    let mut rpc = read_rpc(home, &bin, "orchestration:read");
    let projection = rpc(
        "orchestration.getThreadProjection",
        &json!({"threadId":tid}),
    );
    let items = projection["value"]["turnItems"]
        .as_array()
        .unwrap_or_else(|| panic!("{projection}"));
    let sent = |kind: &str| {
        items
            .iter()
            .find(|i| i["type"] == kind)
            .cloned()
            .unwrap_or_else(|| panic!("no {kind} in {projection}"))
    };
    let command = sent("command_execution");
    assert_eq!(
        (command["outputOmitted"].as_bool(), command.get("output")),
        (Some(true), None),
        "{command}"
    );
    let tool = sent("dynamic_tool");
    assert_eq!(
        (tool["outputOmitted"].as_bool(), tool.get("output")),
        (Some(true), None),
        "{tool}"
    );
    for kind in ["file_change", "web_search", "todo_list", "reasoning"] {
        sent(kind);
    }
    let detail = rpc(
        "orchestration.getTurnItem",
        &json!({"threadId":tid,"itemId":command["id"]}),
    );
    assert_eq!(detail["value"]["item"]["output"], "workspace\n", "{detail}");
    let missing = rpc(
        "orchestration.getTurnItem",
        &json!({"threadId":tid,"itemId":"turn-item:missing"}),
    );
    assert_eq!(missing["value"]["item"], Value::Null, "{missing}");
}

/// A stopped turn ends its attempt, provider turn and the work it left open, as Node does.
#[test]
fn stopping_a_codex_turn_ends_its_open_work() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let cwd = home.join("project");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("workspace"), "test").unwrap();
    let exe = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    compiler::copy_fixture("provider", &exe);
    let path = cwd.to_str().unwrap();
    command(home, &bin, &["project", "add", path]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({"defaultRuntimeMode":"approval-required"}).to_string(),
    )
    .unwrap();
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let _server = server(home, &bin);
    let start: Value = serde_json::from_str(&command(
        home,
        &bin,
        &["thread", "start", path, "fixture tool progress", "--json"],
    ))
    .unwrap();
    let (tid, rid) = (
        start["threadId"].as_str().unwrap(),
        start["runId"].as_str().unwrap(),
    );
    let open = || {
        db.query_row("SELECT count(*) FROM orchestration_v2_projection_turn_items WHERE run_id=?1 AND type='command_execution' AND status='running'",[rid],|r|r.get::<_,i64>(0)).unwrap()
    };
    let end = Instant::now() + Duration::from_secs(20);
    while open() == 0 {
        assert!(Instant::now() < end, "no command item while Codex works");
        thread::sleep(Duration::from_millis(60));
    }
    let mut rpc = read_rpc(home, &bin, "orchestration:operate");
    let stopped = rpc(
        "orchestration.dispatchCommand",
        &json!({"type":"run.interrupt","commandId":"stop-tool","threadId":tid,"runId":rid}),
    );
    assert_eq!(stopped["_tag"], "Success", "{stopped}");
    wait(&db, rid, "interrupted");
    let end = Instant::now() + Duration::from_secs(20);
    let attempt = || {
        db.query_row("SELECT a.status FROM orchestration_v2_projection_runs r JOIN orchestration_v2_projection_run_attempts a
        ON a.attempt_id=json_extract(r.payload_json,'$.activeAttemptId') WHERE r.run_id=?1",[rid],|r|r.get::<_,String>(0)).unwrap()
    };
    while attempt() == "running" {
        assert!(
            Instant::now() < end,
            "the attempt stayed running after the stop"
        );
        thread::sleep(Duration::from_millis(60));
    }
    assert_eq!(attempt(), "interrupted");
    let turns:i64=db.query_row("SELECT count(*) FROM orchestration_v2_projection_provider_turns WHERE status='running'",[],|r|r.get(0)).unwrap();
    assert_eq!(turns, 0, "the provider turn ended");
    assert_eq!(open(), 0, "the command stopped spinning");
    let nodes:i64=db.query_row("SELECT count(*) FROM orchestration_v2_projection_nodes WHERE run_id=?1 AND status IN ('pending','running','waiting')",[rid],|r|r.get(0)).unwrap();
    assert_eq!(nodes, 0);
    let active:i64=db.query_row("SELECT count(*) FROM orchestration_v2_projection_provider_threads WHERE status='active'",[],|r|r.get(0)).unwrap();
    assert_eq!(active, 0, "the provider thread is idle again");
}

/// Like Node, threads of one project run their turns at the same time; only checkpoint capture
/// waits on the shared folder.
#[test]
fn threads_in_one_project_run_their_turns_concurrently() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let cwd = home.join("project");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("workspace"), "test").unwrap();
    let exe = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    compiler::copy_fixture("provider", &exe);
    let path = cwd.to_str().unwrap();
    command(home, &bin, &["project", "add", path]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({"defaultRuntimeMode":"approval-required"}).to_string(),
    )
    .unwrap();
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let _server = server(home, &bin);
    let runs: Vec<String> = (0..2)
        .map(|_| {
            let start: Value = serde_json::from_str(&command(
                home,
                &bin,
                &["thread", "start", path, "fixture tool progress", "--json"],
            ))
            .unwrap();
            start["runId"].as_str().unwrap().to_owned()
        })
        .collect();
    // Both turns hold their tool open until release-tool exists, so both must be working at once.
    let working = |rid: &str| {
        db.query_row("SELECT count(*) FROM orchestration_v2_projection_turn_items WHERE run_id=?1 AND type='command_execution' AND status='running'",[rid],|r|r.get::<_,i64>(0)).unwrap()>0
    };
    let end = Instant::now() + Duration::from_secs(20);
    while !runs.iter().all(|rid| working(rid)) {
        let states:Vec<String>=runs.iter().map(|rid|db.query_row("SELECT j.state||'/'||r.status FROM native_provider_jobs j JOIN orchestration_v2_projection_runs r USING(run_id) WHERE run_id=?1",[rid],|r|r.get(0)).unwrap()).collect();
        assert!(
            Instant::now() < end,
            "the second thread waited for the first: {states:?}"
        );
        thread::sleep(Duration::from_millis(60));
    }
    fs::write(cwd.join("release-tool"), "").unwrap();
    for rid in &runs {
        wait(&db, rid, "completed");
    }
}

#[test]
fn workflow_definitions_are_read_checked_saved_and_deleted_over_rpc() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let definitions = home.join("workflows");
    for path in [&bin, &definitions, &home.join("userdata")] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(
        home.join("userdata/settings.json"),
        json!({"workflowsEnabled": true}).to_string(),
    )
    .unwrap();
    let workflow = |name: &str| {
        format!(
            "export default T3.workflow(\"{name}\", {{ version: 1, payload: Schema.Struct({{}}), returns: Schema.Number }}, Effect.fn(function* () {{ return 1; }}));\n"
        )
    };
    fs::write(definitions.join("first.ts"), workflow("first")).unwrap();
    fs::write(definitions.join("Bad Name.ts"), workflow("ignored")).unwrap();
    let mut host = cli(home, &bin);
    host.env("T3CODE_WORKFLOWS", &definitions);
    let _server = server_with_command(home, host);
    let mut ws = scoped_socket(home, &bin, &["filesystem:read", "terminal:operate"]);
    // A save answers once the engine has taken it: a check and a boot, slow in a debug build.
    if let tungstenite::stream::MaybeTlsStream::Plain(stream) = ws.get_mut() {
        stream
            .set_read_timeout(Some(Duration::from_secs(40)))
            .unwrap();
    }
    let mut next = 0;
    let mut call = |tag: &str, input: Value| {
        next += 1;
        let request =
            json!({"_tag":"Request","id":next.to_string(),"tag":tag,"payload":input,"headers":[]});
        ws.send(tungstenite::Message::Text(request.to_string().into()))
            .unwrap();
        let response: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        let exit = response["exit"].clone();
        assert_eq!(exit["_tag"], "Success", "{tag}: {exit}");
        exit["value"].clone()
    };
    let end = Instant::now() + Duration::from_secs(30);
    let read = loop {
        let read = call("workflows.getDefinition", json!({}));
        if read["files"][0]["workflows"] == json!(["first@1"]) {
            break read;
        }
        assert!(Instant::now() < end, "definitions did not load: {read}");
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(read["single"], false);
    assert_eq!(read["files"].as_array().unwrap().len(), 1);
    assert_eq!(read["files"][0]["name"], "first.ts");
    assert_eq!(read["files"][0]["source"], workflow("first"));
    assert_eq!(read["problems"][0]["file"], "Bad Name.ts");
    assert!(
        read["problem"]
            .as_str()
            .unwrap()
            .starts_with("Bad Name.ts: It is not loaded.")
    );

    let refused = call(
        "workflows.saveDefinition",
        json!({"name": "../x.ts", "source": ""}),
    );
    assert_eq!(refused["changed"], false);
    assert!(
        refused["problems"][0]["message"]
            .as_str()
            .unwrap()
            .starts_with("Name the file")
    );
    let broken = call(
        "workflows.saveDefinition",
        json!({"name": "second.ts", "source": "export default nope(;"}),
    );
    assert_eq!(
        (
            broken["changed"].clone(),
            broken["problems"][0]["file"].clone()
        ),
        (json!(false), json!("second.ts")),
        "{broken}"
    );
    let clash = call(
        "workflows.saveDefinition",
        json!({"name": "second.ts", "source": workflow("first")}),
    );
    assert_eq!(clash["changed"], false);
    assert_eq!(
        clash["problems"][0]["message"],
        "first@1 is defined twice, in first.ts and second.ts. A workflow's name and version name one body."
    );
    assert!(!definitions.join("second.ts").exists());
    assert!(fs::read_dir(&definitions).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with('.')
    }));

    let saved = call(
        "workflows.saveDefinition",
        json!({"name": "second.ts", "source": workflow("second")}),
    );
    assert_eq!(saved, json!({"changed": true, "problems": []}));
    let read = call("workflows.getDefinition", json!({}));
    assert_eq!(read["files"][1]["workflows"], json!(["second@1"]), "{read}");
    let removed = call("workflows.deleteDefinition", json!({"name": "second.ts"}));
    assert_eq!(removed, json!({"changed": true, "problems": []}));
    assert!(!definitions.join("second.ts").exists());

    let mut reader = scoped_rpc(home, &bin, &["orchestration:read"]);
    let denied = reader(
        "workflows.saveDefinition",
        &json!({"name": "third.ts", "source": ""}),
    );
    assert_eq!(denied["_tag"], "Failure");
}

fn read_rpc(home: &Path, bin: &Path, scope: &str) -> impl FnMut(&str, &Value) -> Value {
    scoped_rpc(home, bin, &[scope])
}

fn scoped_rpc(
    home: &Path,
    bin: &Path,
    scopes: &[&str],
) -> impl FnMut(&str, &Value) -> Value + use<> {
    use tungstenite::Message;
    let mut ws = scoped_socket(home, bin, scopes);
    let mut next = 0;
    move |tag, input| {
        next += 1;
        ws.send(Message::Text(
            json!({"_tag":"Request","id":next.to_string(),"tag":tag,"payload":input,"headers":[]})
                .to_string()
                .into(),
        ))
        .unwrap();
        let response: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        response["exit"].clone()
    }
}

fn scoped_socket(
    home: &Path,
    bin: &Path,
    scopes: &[&str],
) -> tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>> {
    use tungstenite::{connect, stream::MaybeTlsStream};
    let runtime: Value =
        serde_json::from_slice(&fs::read(home.join("userdata/server-runtime.json")).unwrap())
            .unwrap();
    let origin = format!("http://127.0.0.1:{}", runtime["port"]);
    let mut args = vec!["pair"];
    for scope in scopes {
        args.extend(["--scope", scope]);
    }
    let pairing = command(home, bin, &args);
    let credential = pairing
        .lines()
        .find_map(|line| line.strip_prefix("Token: "))
        .unwrap()
        .to_owned();
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .build();
    let redeemed = agent
        .post(&format!("{origin}/api/auth/browser-session"))
        .set("Content-Type", "application/json")
        .send_string(&json!({"credential":credential}).to_string())
        .unwrap();
    let cookie = redeemed
        .header("Set-Cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let ticket: Value = serde_json::from_str(
        &agent
            .post(&format!("{origin}/api/auth/websocket-ticket/rpc"))
            .set("Cookie", &cookie)
            .call()
            .unwrap()
            .into_string()
            .unwrap(),
    )
    .unwrap();
    let (mut ws, _) = connect(format!(
        "ws://127.0.0.1:{}/ws?orchestrationProtocol=2&wsTicket={}",
        runtime["port"],
        ticket["ticket"].as_str().unwrap()
    ))
    .unwrap();
    if let MaybeTlsStream::Plain(stream) = ws.get_mut() {
        stream
            .set_read_timeout(Some(Duration::from_secs(6)))
            .unwrap();
    }
    ws
}

#[test]
fn worktree_launches_run_the_project_setup_script() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let project = home.join("project");
    for path in [&bin, &project] {
        fs::create_dir(path).unwrap();
    }
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&project)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    fs::write(project.join("workspace"), "Setup").unwrap();
    git(&["init", "-b", "main"]);
    git(&["add", "workspace"]);
    git(&["commit", "-m", "Workspace"]);
    let provider = bin.join(format!("codex{}", std::env::consts::EXE_SUFFIX));
    compiler::copy_fixture("provider", &provider);
    command(home, &bin, &["project", "add", project.to_str().unwrap()]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({"providerInstances": {"codex": {"config": {"binaryPath": provider}}}}).to_string(),
    )
    .unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let start = || {
        server_with_command(home, {
            let mut host = cli(home, &bin);
            host.env("PATH", &path);
            host
        })
    };
    let mut host = Some(start());
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let project_id: String = db
        .query_row("SELECT project_id FROM projection_projects", [], |row| {
            row.get(0)
        })
        .unwrap();
    let windows = cfg!(windows);
    // Each script works in the new worktree and leaves files there to show how far it got.
    let marks = |marks: &[&str], pause: u32, exit: u32| {
        let mut steps = vec![];
        for (index, mark) in marks.iter().enumerate() {
            if index > 0 && pause > 0 {
                steps.push(if windows {
                    format!("Start-Sleep -Seconds {pause}")
                } else {
                    format!("sleep {pause}")
                });
            }
            steps.push(if windows {
                format!("Set-Content -LiteralPath {mark} -Value $env:T3CODE_PROJECT_ROOT")
            } else {
                format!("printf %s \"$T3CODE_PROJECT_ROOT\" > {mark}")
            });
        }
        steps.push(format!("exit {exit}"));
        steps.join(if windows { "; " } else { " && " })
    };
    let launch = |id: &str, command: String, hold: bool| -> (String, std::path::PathBuf) {
        let mut script = json!({"id": "setup", "name": "Setup", "command": command, "icon": "configure",
            "runOnWorktreeCreate": true});
        if hold {
            script["async"] = json!(false);
        }
        let mut rpc = scoped_rpc(
            home,
            &bin,
            &[
                "orchestration:read",
                "orchestration:operate",
                "settings:write",
            ],
        );
        let saved = rpc(
            "server.updateSettings",
            &json!({"patch": {
                "projectSettingsOverrides": {&project_id: {"defaultProjectScripts": [script]}}
            }}),
        );
        assert_eq!(saved["_tag"], "Success", "{}", saved["cause"]);
        let launched = rpc(
            "orchestration.launchThread",
            &json!({
                "commandId": format!("{id}-launch"), "threadId": id, "projectId": project_id,
                "title": "Setup thread", "modelSelection": {"instanceId": "codex", "model": "fixture-model"},
                "workspaceStrategy": {"type": "worktree", "baseRef": "main", "branch": format!("t3/{id}")},
                "runtimeMode": "approval-required", "interactionMode": "default",
                "initialMessage": {"messageId": format!("{id}-message"), "text": "fixture first", "attachments": []}
            }),
        );
        assert_eq!(launched["_tag"], "Success", "{}", launched["cause"]);
        db.query_row(
            "SELECT j.run_id, json_extract(t.payload_json,'$.worktreePath')
             FROM native_provider_jobs j JOIN orchestration_v2_projection_threads t USING(thread_id)
             WHERE j.thread_id=?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    std::path::PathBuf::from(row.get::<_, String>(1)?),
                ))
            },
        )
        .unwrap()
    };
    // Set-Content creates the file before it writes, so wait for content, not existence.
    let appears = |path: &Path| {
        let end = Instant::now() + Duration::from_secs(30);
        while fs::read_to_string(path).map_or(true, |text| text.trim().is_empty()) {
            assert!(Instant::now() < end, "{} never appeared", path.display());
            thread::sleep(Duration::from_millis(50));
        }
    };
    let held = |run: &str| -> bool {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM native_provider_setup_waits WHERE run_id=?1)",
            [run],
            |row| row.get(0),
        )
        .unwrap()
    };
    let job = |run: &str| -> (String, Option<String>) {
        db.query_row(
            "SELECT state, error FROM native_provider_jobs WHERE run_id=?1",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };

    // The default script doesn't hold the agent; it still runs in the worktree with the project root.
    let (run, worktree) = launch("async-setup", marks(&["setup-ran"], 0, 0), false);
    assert!(!held(&run));
    wait(&db, &run, "completed");
    appears(&worktree.join("setup-ran"));
    assert_eq!(
        fs::read_to_string(worktree.join("setup-ran"))
            .unwrap()
            .trim(),
        project.to_str().unwrap()
    );

    // A script that isn't async holds the agent until it exits.
    let (run, worktree) = launch(
        "held-setup",
        marks(&["setup-started", "setup-done"], 3, 0),
        true,
    );
    appears(&worktree.join("setup-started"));
    assert!(held(&run));
    assert_eq!(job(&run).0, "queued");
    wait(&db, &run, "completed");
    assert!(worktree.join("setup-done").exists());
    assert!(!held(&run));

    // One that fails fails the launch, and no agent starts.
    let (run, _) = launch("failed-setup", marks(&["setup-failed"], 0, 3), true);
    wait(&db, &run, "failed");
    assert_eq!(job(&run).1.as_deref(), Some("Setup script exited with 3."));
    let status: String = db
        .query_row(
            "SELECT status FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [&run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "failed");

    // A server that stops while it holds a launch fails it on restart instead of starting the agent.
    let (run, worktree) = launch(
        "restarted-setup",
        marks(&["setup-started", "setup-done"], 4, 0),
        true,
    );
    appears(&worktree.join("setup-started"));
    assert!(held(&run));
    host.take();
    host = Some(start());
    wait(&db, &run, "failed");
    assert!(
        job(&run)
            .1
            .unwrap()
            .starts_with("The server stopped before this thread's setup script finished")
    );
    assert!(!held(&run));
    let turns: i64 = db
        .query_row(
            "SELECT count(*) FROM orchestration_v2_projection_runs WHERE status='completed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(turns, 2);
    drop(host);
    // The interrupted script may still be finishing; let it end before the temporary folder goes.
    let end = Instant::now() + Duration::from_secs(10);
    while !worktree.join("setup-done").exists() && Instant::now() < end {
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn settling_runs_the_saved_project_script_in_the_worktree_without_node() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("empty-path");
    let root = home.join("project");
    let worktree = home.join("thread worktree");
    for dir in [&bin, &root, &worktree] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(root.join("project-marker"), "").unwrap();
    fs::write(worktree.join("worktree-marker"), "").unwrap();
    command(home, &bin, &["project", "add", root.to_str().unwrap()]);
    let _server = server(home, &bin);
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let project: String = db
        .query_row("SELECT project_id FROM projection_projects", [], |row| {
            row.get(0)
        })
        .unwrap();

    let logs = home.join("userdata/logs/settle-scripts");
    let script = |message: &str| {
        if cfg!(windows) {
            format!(
                r#"if (!(Test-Path -LiteralPath worktree-marker)) {{ throw 'Missing worktree marker in the working directory' }}
            if (!(Test-Path -LiteralPath "$env:T3CODE_PROJECT_ROOT/project-marker")) {{ throw 'Missing project marker in T3CODE_PROJECT_ROOT' }}
            if (!(Test-Path -LiteralPath "$env:T3CODE_WORKTREE_PATH/worktree-marker")) {{ throw 'Missing worktree marker in T3CODE_WORKTREE_PATH' }}
            Write-Output '{message}'"#
            )
        } else {
            format!(
                r#"test -f worktree-marker && test -f "$T3CODE_PROJECT_ROOT/project-marker" && test "$PWD" -ef "$T3CODE_WORKTREE_PATH" && echo {message}"#
            )
        }
    };
    let wait_for_script = |message: &str, expected_count: usize| {
        // A cold PowerShell on a loaded runner can sit on its CLIXML progress header for over 15s.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let output: Vec<_> = fs::read_dir(&logs)
                .into_iter()
                .flatten()
                .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
                .collect();
            if output.len() == expected_count
                && output
                    .iter()
                    .any(|log| log.lines().any(|line| line == message))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "expected {expected_count} settle logs containing {message:?}, got {output:?}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    };
    let scripts = json!([{"id":"cleanup","name":"Cleanup","command":script("OK"),
        "icon":"configure","runOnWorktreeCreate":false,"runOnSettle":true}]);
    let mut rpc = scoped_rpc(
        home,
        &bin,
        &[
            "orchestration:read",
            "orchestration:operate",
            "settings:write",
        ],
    );
    let saved = rpc(
        "server.updateSettings",
        &json!({"patch":{
            "projectSettingsOverrides":{ &project: {"defaultProjectScripts":scripts} }
        }}),
    );
    assert_eq!(saved["_tag"], "Success", "{}", saved["cause"]);
    assert_eq!(
        saved["value"]["projectSettingsOverrides"][&project]["defaultProjectScripts"],
        scripts
    );
    let launched = rpc(
        "orchestration.launchThread",
        &json!({
            "commandId":"cleanup-launch","threadId":"cleanup-thread","projectId":project,
            "title":"Cleanup thread","modelSelection":{"instanceId":"codex","model":"fixture-model"},
            "workspaceStrategy":{"type":"root"},"runtimeMode":"approval-required","interactionMode":"default"
        }),
    );
    assert_eq!(launched["_tag"], "Success", "{}", launched["cause"]);
    db.execute("UPDATE orchestration_v2_projection_threads
        SET payload_json=json_set(payload_json,'$.worktreePath',?1) WHERE thread_id='cleanup-thread'", [worktree.to_str().unwrap()]).unwrap();
    let request =
        json!({"type":"thread.settle","commandId":"cleanup-settle","threadId":"cleanup-thread"});
    let settled = rpc("orchestration.dispatchCommand", &request);
    assert_eq!(settled["_tag"], "Success", "{}", settled["cause"]);
    assert_eq!(rpc("orchestration.dispatchCommand", &request), settled);
    wait_for_script("OK", 1);

    let mut defaults = scripts.clone();
    defaults[0]["command"] = script("NEW").into();
    let reset = rpc(
        "server.updateSettings",
        &json!({"patch":{
            "defaultProjectScripts":defaults, "projectSettingsOverrides":{ &project: null }
        }}),
    );
    assert_eq!(reset["_tag"], "Success", "{}", reset["cause"]);
    assert!(
        reset["value"]["projectSettingsOverrides"]
            .get(&project)
            .is_none()
    );

    let reopened = rpc(
        "orchestration.dispatchCommand",
        &json!({
            "type":"thread.unsettle","commandId":"cleanup-reopen","threadId":"cleanup-thread","reason":"user"
        }),
    );
    assert_eq!(reopened["_tag"], "Success", "{}", reopened["cause"]);
    let mut request = request;
    request["commandId"] = "cleanup-settle-again".into();
    let resettled = rpc("orchestration.dispatchCommand", &request);
    assert_eq!(resettled["_tag"], "Success", "{}", resettled["cause"]);
    wait_for_script("NEW", 2);
}

/// A turn that moves the conversation to a fresh session (automatic compaction, a provider switch
/// or a handoff) still shows its work while it runs, and its reply once.
#[test]
fn handoff_turns_show_codex_progress() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let cwd = home.join("project");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("workspace"), "test").unwrap();
    let exe = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    compiler::copy_fixture("provider", &exe);
    let path = cwd.to_str().unwrap();
    command(home, &bin, &["project", "add", path]);
    fs::write(
        home.join("userdata/settings.json"),
        json!({"defaultRuntimeMode":"approval-required"}).to_string(),
    )
    .unwrap();
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let _server = server(home, &bin);
    let start: Value = serde_json::from_str(&command(
        home,
        &bin,
        &["thread", "start", path, "fixture huge context", "--json"],
    ))
    .unwrap();
    let tid = start["threadId"].as_str().unwrap();
    wait(&db, start["runId"].as_str().unwrap(), "completed");
    let sent: Value = serde_json::from_str(&command(
        home,
        &bin,
        &[
            "thread",
            "send",
            tid,
            "fixture automatic tool progress",
            "--json",
        ],
    ))
    .unwrap();
    let rid = sent["runId"].as_str().unwrap();
    let running = || {
        db.query_row("SELECT count(*) FROM orchestration_v2_projection_turn_items WHERE run_id=?1 AND type='command_execution' AND status='running'",[rid],|r|r.get::<_,i64>(0)).unwrap()
    };
    let end = Instant::now() + Duration::from_secs(20);
    while running() == 0 {
        assert!(Instant::now() < end, "no progress during the handoff turn");
        thread::sleep(Duration::from_millis(60));
    }
    let turn:String=db.query_row("SELECT t.status FROM orchestration_v2_projection_runs r JOIN orchestration_v2_projection_provider_turns t
        ON t.run_attempt_id=json_extract(r.payload_json,'$.activeAttemptId') WHERE r.run_id=?1",[rid],|r|r.get(0)).unwrap();
    assert_eq!(turn, "running");
    let session = || {
        db.query_row(
            "SELECT native_session FROM native_provider_threads WHERE thread_id=?1",
            [tid],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(
        session(),
        "12345678-1234-4abc-8123-123456789abc",
        "the old session stays until the handoff commits"
    );
    fs::write(cwd.join("release-tool"), "").unwrap();
    wait(&db, rid, "completed");
    assert_eq!(session(), "12345678-1234-4abc-8123-123456789abd");
    let replies:i64=db.query_row("SELECT count(*) FROM orchestration_v2_projection_messages WHERE run_id=?1 AND role='assistant'",[rid],|r|r.get(0)).unwrap();
    assert_eq!(replies, 1);
    let ended:String=db.query_row("SELECT t.status FROM orchestration_v2_projection_runs r JOIN orchestration_v2_projection_provider_turns t
        ON t.run_attempt_id=json_extract(r.payload_json,'$.activeAttemptId') WHERE r.run_id=?1",[rid],|r|r.get(0)).unwrap();
    assert_eq!(ended, "completed");
}

fn browser_turns(home: &Path, bin: &Path, db: &Connection) {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use tungstenite::{Message, connect, stream::MaybeTlsStream};

    let runtime: Value =
        serde_json::from_slice(&fs::read(home.join("userdata/server-runtime.json")).unwrap())
            .unwrap();
    let port = runtime["port"].as_u64().unwrap();
    let origin = format!("http://127.0.0.1:{port}");
    let project: String = db
        .query_row("SELECT project_id FROM projection_projects", [], |row| {
            row.get(0)
        })
        .unwrap();
    let payload = json!({"commandId":"browser-launch","threadId":"browser-thread","projectId":project,
        "creationSource":"web","title":"Browser thread","generateTitle":true,
        "modelSelection":{"instanceId":"codex","model":"fixture-model"},
        "workspaceStrategy":{"type":"root"},"runtimeMode":"approval-required","interactionMode":"default",
        "initialMessage":{"messageId":"browser-message","text":"fixture first","attachments":[]}});
    let follow_up = json!({"type":"message.dispatch","commandId":"browser-follow-up",
        "threadId":"browser-thread","messageId":"browser-follow-up-message","createdBy":"user",
        "creationSource":"web","text":"fixture continuation","attachments":[],
        "modelSelection":{"instanceId":"codex","model":"fixture-model","options":[]},
        "deliveryIntent":"auto","dispatchMode":{"type":"start_immediately"}});
    for operate in [false, true] {
        let mut args = vec!["pair", "--scope", "orchestration:read"];
        if operate {
            args.extend(["--scope", "orchestration:operate"]);
        }
        let pairing = command(home, bin, &args);
        let credential = pairing
            .lines()
            .find_map(|line| line.strip_prefix("Token: "))
            .unwrap();
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .build();
        let redeemed = agent
            .post(&format!("{origin}/api/auth/browser-session"))
            .set("Content-Type", "application/json")
            .send_string(&json!({"credential":credential}).to_string())
            .unwrap();
        let cookie = redeemed
            .header("Set-Cookie")
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        let authenticated_socket = || {
            let ticket = agent
                .post(&format!("{origin}/api/auth/websocket-ticket/rpc"))
                .set("Cookie", cookie)
                .call()
                .unwrap()
                .into_string()
                .unwrap();
            let ticket: Value = serde_json::from_str(&ticket).unwrap();
            let url = format!(
                "ws://127.0.0.1:{port}/ws?orchestrationProtocol=2&wsTicket={}",
                ticket["ticket"].as_str().unwrap()
            );
            let (mut ws, _) = connect(url).unwrap();
            if let MaybeTlsStream::Plain(stream) = ws.get_mut() {
                stream
                    .set_read_timeout(Some(Duration::from_secs(6)))
                    .unwrap();
            }
            ws
        };
        let request = |ws: &mut tungstenite::WebSocket<MaybeTlsStream<std::net::TcpStream>>,
                       id: &str,
                       tag: &str,
                       input: &Value| {
            ws.send(Message::Text(
                json!({"_tag":"Request","id":id,"tag":tag,
                "payload":input,"headers":[]})
                .to_string()
                .into(),
            ))
            .unwrap();
            let response: Value =
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            response["exit"].clone()
        };
        let mut ws = authenticated_socket();
        let mut rpc = |id, tag, input: &Value| request(&mut ws, id, tag, input);
        let config = rpc("config", "server.getConfig", &json!({}));
        let capabilities = &config["value"]["environment"]["capabilities"];
        assert_eq!(capabilities["attachmentUploads"], true);
        assert_eq!(
            capabilities["fileAttachments"]["maxUploadBytes"],
            50 * 1024 * 1024
        );
        let upload = rpc(
            "upload",
            "attachments.createUploadUrl",
            &json!({
                "type":"image","name":"test.png","mimeType":"image/png","sizeBytes":4,
            }),
        );
        if operate {
            assert_eq!(upload["_tag"], "Success", "{}", upload["cause"]);
            let id = upload["value"]["attachmentId"].as_str().unwrap();
            let url = format!(
                "{origin}{}",
                upload["value"]["relativeUrl"].as_str().unwrap()
            );
            let post = |url: &str, bytes: &[u8]| match agent.post(url).send_bytes(bytes) {
                Ok(response) => response.status(),
                Err(ureq::Error::Status(status, _)) => status,
                Err(error) => panic!("upload failed: {error}"),
            };
            assert_eq!(post(&format!("{url}x"), b"abc"), 404);
            assert_eq!(post(&url, b"abc"), 400);
            assert!(matches!(
                agent.post(&url).send(std::io::Cursor::new(b"abcde")),
                Err(ureq::Error::Status(400, _))
            ));
            let path = home.join("userdata/attachments").join(format!("{id}.png"));
            assert_eq!(post(&url, b"iVBO"), 400, "base64 text is not an image");
            assert!(!path.exists());
            assert_eq!(post(&url, b"\xff\xd8\xffa"), 204);
            assert_eq!(post(&url, b"\xff\xd8\xffa"), 204);
            assert_eq!(post(&url, b"\xff\xd8\xffz"), 409);
            assert_eq!(fs::read(&path).unwrap(), b"\xff\xd8\xffa");
            let removed = rpc("delete", "attachments.delete", &json!({"attachmentId":id}));
            assert_eq!(removed["_tag"], "Success", "{}", removed["cause"]);
            assert!(!path.exists());
        } else {
            assert_eq!(
                upload["cause"][0]["error"]["requiredScope"],
                "orchestration:operate"
            );
        }
        let mut payload = payload.clone();
        let mut browser_follow_up = follow_up.clone();
        let image = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aA1cAAAAASUVORK5CYII=").unwrap();
        let mut pending_image = Value::Null;
        if operate {
            let minted = rpc(
                "image",
                "attachments.createUploadUrl",
                &json!({
                    "name":"pixel.png","mimeType":"image/png","sizeBytes":image.len(),
                }),
            );
            let url = format!(
                "{origin}{}",
                minted["value"]["relativeUrl"].as_str().unwrap()
            );
            assert_eq!(agent.post(&url).send_bytes(&image).unwrap().status(), 204);
            pending_image = minted["value"]["attachmentId"].clone();
            let attachment = json!({"type":"image","id":pending_image,"name":"pixel.png",
                "mimeType":"image/png","sizeBytes":image.len()});
            // The composer sends an image record with every pasted image.
            let context = json!({"version":1,"records":[{"contextId":"ctx-pixel","kind":"image",
                "attachmentId":pending_image,"name":"pixel.png","mimeType":"image/png","sizeBytes":image.len()}]});
            payload["initialMessage"]["text"] = "fixture image launch".into();
            payload["initialMessage"]["attachments"] = json!([attachment]);
            payload["initialMessage"]["context"] = context.clone();
            browser_follow_up["text"] = "".into();
            browser_follow_up["attachments"] = json!([attachment]);
            browser_follow_up["context"] = context;
        }
        let launched = rpc("1", "orchestration.launchThread", &payload);
        if !operate {
            assert_eq!(
                launched["cause"][0]["error"]["requiredScope"],
                "orchestration:operate"
            );
            let denied = rpc("2", "orchestration.dispatchCommand", &follow_up);
            assert_eq!(
                denied["cause"][0]["error"]["requiredScope"],
                "orchestration:operate"
            );
            let rows: i64 = db
                .query_row(
                    "SELECT count(*) FROM native_provider_threads WHERE thread_id='browser-thread'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(rows, 0);
            continue;
        }
        assert_eq!(launched["_tag"], "Success", "{}", launched["cause"]);
        let result = &launched["value"];
        assert_eq!(result["threadId"], "browser-thread");
        assert_eq!(result["projection"]["thread"]["creationSource"], "web");
        assert_eq!(result["projection"]["messages"][0]["id"], "browser-message");
        let attachment = result["projection"]["messages"][0]["attachments"][0]["id"]
            .as_str()
            .unwrap();
        assert!(attachment.starts_with("browser-thread-"));
        let context = &result["projection"]["messages"][0]["context"]["records"][0];
        assert_eq!(
            (
                context["contextId"].as_str(),
                context["attachmentId"].as_str()
            ),
            (Some("ctx-pixel"), Some(attachment))
        );
        let claimed = home
            .join("userdata/attachments")
            .join(format!("{attachment}.png"));
        let run_id = result["projection"]["runs"][0]["id"].as_str().unwrap();
        let retry = rpc("2", "orchestration.launchThread", &payload);
        assert_eq!(retry["value"]["sequence"], result["sequence"]);
        assert_eq!(
            retry["value"]["projection"]["runs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let mut changed = payload.clone();
        changed["initialMessage"]["text"] = "different prompt".into();
        let conflict = rpc("3", "orchestration.launchThread", &changed);
        assert_eq!(
            conflict["cause"][0]["error"]["_tag"],
            "OrchestrationV2ThreadLaunchError"
        );
        assert!(conflict["cause"][0]["error"].get("threadIdTaken").is_none());
        let mut taken = payload.clone();
        taken["commandId"] = "browser-launch-taken".into();
        taken["initialMessage"]["messageId"] = "browser-taken-message".into();
        taken["initialMessage"]["attachments"] = json!([]);
        let rejected = rpc("taken", "orchestration.launchThread", &taken);
        assert_eq!(
            rejected["cause"][0]["error"]["threadIdTaken"], true,
            "{}",
            rejected["cause"]
        );
        let runs: i64 = db.query_row(
            "SELECT count(*) FROM orchestration_v2_projection_runs WHERE thread_id='browser-thread'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(runs, 1);
        wait(db, run_id, "completed");
        let response: String = db.query_row(
            "SELECT json_extract(payload_json,'$.text') FROM orchestration_v2_projection_messages
             WHERE thread_id='browser-thread' AND role='assistant'", [], |row| row.get(0),
        ).unwrap();
        assert_eq!(response, "Codex response");
        let settle = json!({"type":"thread.settle","commandId":"browser-settle","threadId":"browser-thread"});
        let mut stale = settle.clone();
        stale["commandId"] = "browser-settle-stale".into();
        stale["expectedLatestRunId"] = "different-run".into();
        let rejected = rpc("settle-stale", "orchestration.dispatchCommand", &stale);
        assert_eq!(
            rejected["cause"][0]["error"]["message"],
            "The thread received another run before settlement"
        );
        let settled = rpc("settle", "orchestration.dispatchCommand", &settle);
        assert_eq!(settled["_tag"], "Success", "{}", settled["cause"]);
        assert_eq!(
            settled,
            rpc("settle-retry", "orchestration.dispatchCommand", &settle)
        );
        let read_thread = || {
            let raw: String = db.query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id='browser-thread'",
                [], |row| row.get(0),
            ).unwrap();
            serde_json::from_str::<Value>(&raw).unwrap()
        };
        assert_eq!(read_thread()["settledOverride"], "settled");
        assert!(read_thread()["settledAt"].is_string());
        let event: String = db
            .query_row(
                "SELECT event_type FROM orchestration_events WHERE sequence=?1",
                [settled["value"]["sequence"].as_i64().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(event, "thread.settled");
        let unsettled = rpc(
            "unsettle",
            "orchestration.dispatchCommand",
            &json!({
                "type":"thread.unsettle","commandId":"browser-unsettle","threadId":"browser-thread","reason":"user"
            }),
        );
        assert_eq!(unsettled["_tag"], "Success", "{}", unsettled["cause"]);
        assert_eq!(read_thread()["settledOverride"], "active");
        assert!(read_thread()["settledAt"].is_null());
        let sent = rpc("4", "orchestration.dispatchCommand", &browser_follow_up);
        assert_eq!(sent["_tag"], "Success", "{}", sent["cause"]);
        assert!(sent["value"]["sequence"].as_i64().unwrap() > result["sequence"].as_i64().unwrap());
        assert_eq!(
            sent["value"],
            rpc("5", "orchestration.dispatchCommand", &browser_follow_up)["value"]
        );
        let run: String = db.query_row(
            "SELECT run_id FROM orchestration_v2_projection_messages
             WHERE message_id='browser-follow-up-message' AND json_extract(payload_json,'$.creationSource')='web'",
            [], |row| row.get(0),
        ).unwrap();
        wait(db, &run, "completed");
        let replies: i64 = db.query_row(
            "SELECT count(*) FROM orchestration_v2_projection_messages
             WHERE thread_id='browser-thread' AND role='assistant' AND json_extract(payload_json,'$.text')='Codex response'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(replies, 2);
        let mut conflicting_message = browser_follow_up.clone();
        conflicting_message["commandId"] = "browser-image-conflict".into();
        let conflict = rpc(
            "message-conflict",
            "orchestration.dispatchCommand",
            &conflicting_message,
        );
        assert_eq!(conflict["_tag"], "Failure");

        let mut claude_launch = payload.clone();
        claude_launch["commandId"] = "claude-image-launch".into();
        claude_launch["threadId"] = "browser-claude".into();
        claude_launch["modelSelection"]["instanceId"] = "claudeAgent".into();
        claude_launch["initialMessage"]["messageId"] = "claude-image-message".into();
        claude_launch["initialMessage"]["text"] = "fixture Claude image launch".into();
        let mut oversized = claude_launch.clone();
        oversized["initialMessage"]["attachments"] = json!((1..=3).map(|index| json!({
            "type":"image","id":format!("pending-01234567-89ab-4def-8123-456789abcde{index}"),
            "name":"large.png","mimeType":"image/png","sizeBytes":8 * 1024 * 1024,
        })).collect::<Vec<_>>());
        let rejected = rpc("claude-oversized", "orchestration.launchThread", &oversized);
        assert_eq!(
            rejected["cause"][0]["error"]["message"],
            "Claude image input exceeds 28 MiB after encoding"
        );
        let launch = rpc(
            "claude-launch",
            "orchestration.launchThread",
            &claude_launch,
        );
        assert_eq!(launch["_tag"], "Success", "{}", launch["cause"]);
        wait(
            db,
            launch["value"]["projection"]["runs"][0]["id"]
                .as_str()
                .unwrap(),
            "completed",
        );
        let mut claude_send = browser_follow_up.clone();
        claude_send["commandId"] = "claude-image-send".into();
        claude_send["threadId"] = "browser-claude".into();
        claude_send["messageId"] = "claude-image-follow-up".into();
        claude_send["modelSelection"]["instanceId"] = "claudeAgent".into();
        let sent_to_claude = rpc("claude-send", "orchestration.dispatchCommand", &claude_send);
        assert_eq!(
            sent_to_claude["_tag"], "Success",
            "{}",
            sent_to_claude["cause"]
        );
        let claude_run: String = db.query_row(
            "SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id='claude-image-follow-up'",
            [], |row| row.get(0),
        ).unwrap();
        wait(db, &claude_run, "completed");
        let claude_replies: i64 = db.query_row(
            "SELECT count(*) FROM orchestration_v2_projection_messages
             WHERE thread_id='browser-claude' AND role='assistant' AND json_extract(payload_json,'$.text')='Claude response'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(claude_replies, 2);

        let document = b"fixture document contents\n";
        let file = rpc(
            "file-upload",
            "attachments.createUploadUrl",
            &json!({
                "type":"file","name":"notes.TXT","mimeType":"text/plain","sizeBytes":document.len(),
            }),
        );
        assert_eq!(file["_tag"], "Success", "{}", file["cause"]);
        let file_id = file["value"]["attachmentId"].as_str().unwrap();
        assert!(file_id.ends_with("-txt"));
        let upload_url = format!("{origin}{}", file["value"]["relativeUrl"].as_str().unwrap());
        assert_eq!(
            agent
                .post(&upload_url)
                .send_bytes(document)
                .unwrap()
                .status(),
            204
        );
        let attachment_payload = json!([{"type":"file","id":file_id,"name":"notes.TXT",
            "mimeType":"text/plain","sizeBytes":document.len()}]);
        let mut file_launch = payload.clone();
        file_launch["commandId"] = "file-launch".into();
        file_launch.as_object_mut().unwrap().remove("threadId");
        file_launch["initialMessage"] =
            json!({"messageId":"file-launch-message","text":"","attachments":attachment_payload});
        let mut second_socket = authenticated_socket();
        let writer = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
        writer.busy_timeout(Duration::from_secs(3)).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let pending_file = home
            .join("userdata/attachments")
            .join(format!("{file_id}.txt"));
        let (file_turn, duplicate) = thread::scope(|scope| {
            let staged = scope.spawn(move || {
                let dir = home.join("userdata/attachments");
                let deadline = Instant::now() + Duration::from_secs(4);
                loop {
                    let copied = fs::read_dir(&dir)
                        .unwrap()
                        .filter_map(Result::ok)
                        .filter(|entry| {
                            entry.path().extension().is_some_and(|ext| ext == "part")
                                && fs::read(entry.path()).is_ok_and(|bytes| bytes == document)
                        })
                        .count();
                    if copied >= 2 {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "attachment copies waited for the SQLite writer"
                    );
                    thread::sleep(Duration::from_millis(20));
                }
                fs::remove_file(pending_file).unwrap();
                writer.execute_batch("COMMIT").unwrap();
            });
            let duplicate = scope.spawn(|| {
                request(
                    &mut second_socket,
                    "file-launch-duplicate",
                    "orchestration.launchThread",
                    &file_launch,
                )
            });
            let result = rpc("file-launch", "orchestration.launchThread", &file_launch);
            staged.join().unwrap();
            (result, duplicate.join().unwrap())
        });
        assert_eq!(file_turn["_tag"], "Success", "{}", file_turn["cause"]);
        assert_eq!(duplicate["_tag"], "Success", "{}", duplicate["cause"]);
        assert_eq!(
            duplicate["value"]["sequence"],
            file_turn["value"]["sequence"]
        );
        assert_eq!(
            duplicate["value"]["projection"]["runs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(
            !fs::read_dir(home.join("userdata/attachments"))
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.path().extension().is_some_and(|ext| ext == "part"))
        );
        let projection = &file_turn["value"]["projection"];
        let stored_file = &projection["messages"][0]["attachments"][0];
        assert_eq!(stored_file["type"], "file");
        assert!(stored_file["id"].as_str().unwrap().ends_with("-txt"));
        wait(
            db,
            projection["runs"][0]["id"].as_str().unwrap(),
            "completed",
        );
        assert_eq!(
            agent
                .post(&upload_url)
                .send_bytes(document)
                .unwrap()
                .status(),
            204
        );
        let mut file_follow_up = claude_send.clone();
        file_follow_up["commandId"] = "file-follow-up".into();
        file_follow_up["messageId"] = "file-follow-up-message".into();
        file_follow_up["attachments"] = attachment_payload;
        let follow_up_result = rpc(
            "file-follow-up",
            "orchestration.dispatchCommand",
            &file_follow_up,
        );
        assert_eq!(
            follow_up_result["_tag"], "Success",
            "{}",
            follow_up_result["cause"]
        );
        let file_run: String = db.query_row(
            "SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id='file-follow-up-message'",
            [], |row| row.get(0),
        ).unwrap();
        wait(db, &file_run, "completed");
        assert_eq!(
            rpc(
                "remove-file-draft",
                "attachments.delete",
                &json!({"attachmentId":file_id})
            )["_tag"],
            "Success"
        );
        assert!(
            !home
                .join("userdata/attachments")
                .join(format!("{file_id}.txt"))
                .exists()
        );
        assert_eq!(
            follow_up_result["value"],
            rpc(
                "file-retry",
                "orchestration.dispatchCommand",
                &file_follow_up
            )["value"]
        );
        let preview = rpc(
            "preview-file",
            "assets.createUrl",
            &json!({"resource":{
                "_tag":"attachment","attachmentId":stored_file["id"],"disposition":"inline",
                "fileName":"spoofed.html","mimeType":"text/html",
            }}),
        );
        assert_eq!(preview["_tag"], "Success", "{}", preview["cause"]);
        let text_preview_url = format!(
            "{origin}{}",
            preview["value"]["relativeUrl"].as_str().unwrap()
        );
        let preview = agent.get(&text_preview_url).call().unwrap();
        assert_eq!(
            preview.header("Content-Type"),
            Some("text/plain; charset=utf-8")
        );
        assert!(
            preview
                .header("Content-Disposition")
                .unwrap()
                .starts_with("inline")
        );
        assert_eq!(preview.into_string().unwrap().as_bytes(), document);
        let download = rpc(
            "download-file",
            "assets.createUrl",
            &json!({"resource":{
                "_tag":"attachment","attachmentId":stored_file["id"],"disposition":"attachment","fileName":"notes.TXT",
            }}),
        );
        let url = format!(
            "{origin}{}",
            download["value"]["relativeUrl"].as_str().unwrap()
        );
        let download = agent.get(&url).call().unwrap();
        assert_eq!(
            download.header("Content-Type"),
            Some("application/octet-stream")
        );
        assert!(
            download
                .header("Content-Disposition")
                .unwrap()
                .starts_with("attachment")
        );
        assert_eq!(download.into_string().unwrap().as_bytes(), document);

        for (key, name, mime, text, bytes) in [
            ("pdf", "notes.pdf", "application/pdf", "fixture document extraction", text_pdf()),
            ("docx", "notes.docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "fixture document extraction", include_bytes!("fixtures/document-text.docx").to_vec()),
            ("notebook", "notes.ipynb", "application/x-ipynb+json", "fixture document extraction",
                json!({"nbformat":4,"nbformat_minor":5,"cells":[
                    {"cell_type":"markdown","source":["T3 document ","sidecar fixture\n"]},
                    {"cell_type":"code","source":"print(42)","outputs":[
                        {"output_type":"stream","name":"stdout","text":["4","2\n"]},
                        {"output_type":"display_data","data":{"image/png":"binary-image-marker","text/plain":"image preview"}},
                        {"output_type":"error","ename":"ValueError","evalue":"bad input","traceback":["traceback frame"]}
                    ]}
                ]}).to_string().into_bytes()),
            ("corrupt", "notes.pdf", "application/pdf", "fixture damaged document",
                b"%PDF-1.4\nnot a complete document".to_vec()),
        ] {
            let file = rpc("document-upload", "attachments.createUploadUrl", &json!({
                "type":"file","name":name,"mimeType":mime,"sizeBytes":bytes.len(),
            }));
            let id = file["value"]["attachmentId"].as_str().unwrap();
            let url = format!("{origin}{}", file["value"]["relativeUrl"].as_str().unwrap());
            assert_eq!(agent.post(&url).send_bytes(&bytes).unwrap().status(), 204);
            let mut send = if key == "docx" { claude_send.clone() } else { follow_up.clone() };
            send["commandId"] = format!("document-{key}").into();
            let message = format!("document-message-{key}");
            send["messageId"] = message.clone().into();
            send["text"] = text.into();
            send["attachments"] = json!([{"type":"file","id":id,"name":name,
                "mimeType":mime,"sizeBytes":bytes.len()}]);
            let sent = rpc("document-send", "orchestration.dispatchCommand", &send);
            assert_eq!(sent["_tag"], "Success", "{}", sent["cause"]);
            let run: String = db.query_row(
                "SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id=?1",
                [&message], |row| row.get(0),
            ).unwrap();
            wait(db, &run, "completed");
            let removed = rpc("document-delete-pending", "attachments.delete", &json!({"attachmentId":id}));
            assert_eq!(removed["_tag"], "Success");
        }

        for (name, bytes, mime, expected_disposition) in [
            (
                "sample.pdf",
                b"%PDF-1.7\n".as_slice(),
                "application/pdf",
                "inline",
            ),
            (
                "sample.mp4",
                b"fixture video".as_slice(),
                "video/mp4",
                "inline",
            ),
            (
                "sample.wav",
                b"fixture audio".as_slice(),
                "audio/wav",
                "inline",
            ),
            (
                "sample.html",
                b"<script>void 0</script>".as_slice(),
                "text/html; charset=utf-8",
                "inline",
            ),
            (
                "sample.svg",
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".as_slice(),
                "image/svg+xml",
                "inline",
            ),
        ] {
            let upload = rpc(
                "preview-upload",
                "attachments.createUploadUrl",
                &json!({
                    "type":"file","name":name,"mimeType":"application/octet-stream","sizeBytes":bytes.len(),
                }),
            );
            let attachment_id = upload["value"]["attachmentId"].as_str().unwrap();
            let url = format!(
                "{origin}{}",
                upload["value"]["relativeUrl"].as_str().unwrap()
            );
            assert_eq!(agent.post(&url).send_bytes(bytes).unwrap().status(), 204);
            let preview = rpc(
                "preview-kind",
                "assets.createUrl",
                &json!({"resource":{
                    "_tag":"attachment","attachmentId":attachment_id,"disposition":"inline","mimeType":"text/html",
                }}),
            );
            let url = format!(
                "{origin}{}",
                preview["value"]["relativeUrl"].as_str().unwrap()
            );
            let head = agent.head(&url).call().unwrap();
            assert_eq!(head.header("Content-Type"), Some(mime), "{name}");
            assert!(
                head.header("Content-Disposition")
                    .unwrap()
                    .starts_with(expected_disposition)
            );
            assert_eq!(head.header("X-Content-Type-Options"), Some("nosniff"));
            // A page may run scripts, but never in the server's own origin.
            let policy = match name {
                "sample.html" => "sandbox allow-scripts allow-forms allow-popups allow-downloads",
                "sample.svg" => "default-src 'none'; style-src 'unsafe-inline'; sandbox",
                _ => "sandbox",
            };
            assert_eq!(
                head.header("Content-Security-Policy"),
                Some(policy),
                "{name}"
            );
            let partial = agent.get(&url).set("Range", "bytes=0-3").call().unwrap();
            assert_eq!(partial.status(), 206, "{name}");
            assert_eq!(
                partial.header("Content-Range").unwrap(),
                format!("bytes 0-3/{}", bytes.len())
            );
            assert_eq!(partial.into_string().unwrap().as_bytes(), &bytes[..4]);
            assert_eq!(
                rpc(
                    "remove-preview",
                    "attachments.delete",
                    &json!({"attachmentId":attachment_id})
                )["_tag"],
                "Success"
            );
        }

        fs::write(
            home.join("userdata/attachments")
                .join(format!("{}.png", pending_image.as_str().unwrap())),
            b"changed staged file",
        )
        .unwrap();
        assert_eq!(
            rpc(
                "remove-source",
                "attachments.delete",
                &json!({"attachmentId":pending_image})
            )["_tag"],
            "Success"
        );
        assert_eq!(fs::read(claimed).unwrap(), image);
        assert_eq!(
            sent["value"],
            rpc(
                "after-source-retry",
                "orchestration.dispatchCommand",
                &browser_follow_up
            )["value"]
        );
        let asset = rpc(
            "asset",
            "assets.createUrl",
            &json!({"resource":{
                "_tag":"attachment","attachmentId":attachment,"disposition":"inline","fileName":"my pixel.png",
            }}),
        );
        assert_eq!(asset["_tag"], "Success", "{}", asset["cause"]);
        let asset_url = format!(
            "{origin}{}",
            asset["value"]["relativeUrl"].as_str().unwrap()
        );
        let response = agent.get(&asset_url).call().unwrap();
        assert_eq!(response.header("Content-Type"), Some("image/png"));
        assert_eq!(response.header("X-Content-Type-Options"), Some("nosniff"));
        assert!(
            response
                .header("Content-Disposition")
                .unwrap()
                .starts_with("inline")
        );
        let mut displayed = Vec::new();
        std::io::Read::read_to_end(&mut response.into_reader(), &mut displayed).unwrap();
        assert_eq!(displayed, image);
        let missing = rpc(
            "asset-missing",
            "assets.createUrl",
            &json!({"resource":{
                "_tag":"attachment","attachmentId":pending_image,
            }}),
        );
        assert_eq!(
            missing["cause"][0]["error"]["_tag"],
            "AssetAttachmentNotFoundError"
        );
        let finalized = fs::read_dir(home.join("userdata/attachments"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("browser-thread-") && name.ends_with(".png")
            })
            .count();
        assert_eq!(finalized, 2);

        let mut held = follow_up.clone();
        held["commandId"] = "browser-hold".into();
        held["messageId"] = "browser-held-message".into();
        held["text"] = "fixture held".into();
        assert_eq!(
            rpc("6", "orchestration.dispatchCommand", &held)["_tag"],
            "Success"
        );
        let held_run: String = db.query_row(
            "SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id='browser-held-message'",
            [], |row| row.get(0),
        ).unwrap();
        wait(db, &held_run, "running");
        let deadline = Instant::now() + Duration::from_secs(4);
        while !home.join("project/held-started").is_file() {
            assert!(Instant::now() < deadline, "fixture provider did not start");
            thread::sleep(Duration::from_millis(25));
        }
        let mut queued = follow_up.clone();
        queued["commandId"] = "browser-queue".into();
        queued["messageId"] = "browser-queued-message".into();
        queued["text"] = "fixture switched model".into();
        queued["modelSelection"]["model"] = " fixture-next-model ".into();
        queued["dispatchMode"] = json!({"type":"queue_after_active"});
        let queued_response = rpc("7", "orchestration.dispatchCommand", &queued);
        assert_eq!(
            queued_response["_tag"], "Success",
            "{}",
            queued_response["cause"]
        );
        let selected_model = || {
            db.query_row::<String, _, _>(
                "SELECT json_extract(payload_json,'$.modelSelection.model')
             FROM orchestration_v2_projection_threads WHERE thread_id='browser-thread'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(selected_model(), "fixture-model");
        let queued_run: String = db
            .query_row(
                "SELECT m.run_id FROM orchestration_v2_projection_messages m
             JOIN orchestration_v2_projection_runs r ON r.run_id=m.run_id
             WHERE m.message_id='browser-queued-message' AND r.status='queued'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let mut inherited = queued.clone();
        inherited["commandId"] = "browser-inherited-model".into();
        inherited["messageId"] = "browser-inherited-model-message".into();
        inherited.as_object_mut().unwrap().remove("modelSelection");
        let result = rpc("8", "orchestration.dispatchCommand", &inherited);
        assert_eq!(result["_tag"], "Success", "{}", result["cause"]);
        let inherited_run: String = db.query_row(
            "SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id='browser-inherited-model-message'",
            [], |row| row.get(0),
        ).unwrap();
        let mut discarded = queued.clone();
        discarded["commandId"] = "browser-queue-discard".into();
        discarded["messageId"] = "browser-discarded-message".into();
        discarded["text"] = "fixture discarded message".into();
        // The composer steers follow-ups by default; until steering is ported it queues instead.
        discarded["dispatchMode"] = json!({"type":"start_immediately"});
        discarded["deliveryIntent"] = "steer".into();
        let steered = rpc(
            "queue-discarded",
            "orchestration.dispatchCommand",
            &discarded,
        );
        assert_eq!(steered["_tag"], "Success", "{steered}");
        let steered_status: String = db.query_row(
            "SELECT r.status FROM orchestration_v2_projection_messages m
             JOIN orchestration_v2_projection_runs r ON r.run_id=m.run_id WHERE m.message_id='browser-discarded-message'",
            [], |row| row.get(0)).unwrap();
        assert_eq!(steered_status, "queued");
        let discarded_run: String = db.query_row(
            "SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id='browser-discarded-message'",
            [], |row| row.get(0),
        ).unwrap();
        let queued_intent: String = db.query_row(
            "SELECT json_extract(payload_json,'$.inputIntent') FROM orchestration_v2_projection_turn_items
             WHERE turn_item_id='item:browser-discarded-message'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(queued_intent, "queued_turn");
        let cancel = json!({"type":"queued-run.cancel","commandId":"browser-cancel-queued",
            "threadId":"browser-thread","runId":discarded_run});
        for (key, value) in [("threadId", "browser-claude"), ("runId", held_run.as_str())] {
            let mut invalid = cancel.clone();
            invalid[key] = value.into();
            assert_eq!(
                rpc("invalid-cancel", "orchestration.dispatchCommand", &invalid)["_tag"],
                "Failure"
            );
        }
        let cancelled = rpc("cancel-queued", "orchestration.dispatchCommand", &cancel);
        assert_eq!(cancelled["_tag"], "Success", "{}", cancelled["cause"]);
        wait(db, &discarded_run, "cancelled");
        let mut third = inherited.clone();
        third["commandId"] = "browser-third-queued".into();
        third["messageId"] = "browser-third-message".into();
        assert_eq!(
            rpc("queue-third", "orchestration.dispatchCommand", &third)["_tag"],
            "Success"
        );
        let third_run: String = db.query_row(
            "SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id='browser-third-message'",
            [], |row| row.get(0),
        ).unwrap();
        let reorder = json!({"type":"queued-run.reorder","commandId":"browser-reorder",
            "threadId":"browser-thread","runId":third_run,"beforeRunId":queued_run});
        let mut invalid = reorder.clone();
        invalid["beforeRunId"] = held_run.clone().into();
        assert_eq!(
            rpc("invalid-reorder", "orchestration.dispatchCommand", &invalid)["_tag"],
            "Failure"
        );
        let reordered = rpc("reorder", "orchestration.dispatchCommand", &reorder);
        assert_eq!(reordered["_tag"], "Success", "{}", reordered["cause"]);
        let position = |run: &str| {
            db.query_row::<i64, _, _>(
            "SELECT json_extract(payload_json,'$.queuePosition') FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [run], |row| row.get(0),
        ).unwrap()
        };
        assert_eq!(
            (
                position(&third_run),
                position(&queued_run),
                position(&inherited_run)
            ),
            (1, 2, 3)
        );
        let mut move_to_end = reorder.clone();
        move_to_end["commandId"] = "browser-reorder-end".into();
        move_to_end["runId"] = queued_run.clone().into();
        move_to_end["beforeRunId"] = Value::Null;
        assert_eq!(
            rpc("reorder-end", "orchestration.dispatchCommand", &move_to_end)["_tag"],
            "Success"
        );
        assert_eq!(
            (
                position(&third_run),
                position(&inherited_run),
                position(&queued_run)
            ),
            (1, 2, 3)
        );
        assert_eq!(
            reordered["value"],
            rpc("reorder-retry", "orchestration.dispatchCommand", &reorder)["value"]
        );
        let send_now = json!({"type":"queued-run.start","commandId":"browser-send-now",
            "threadId":"browser-thread","runId":inherited_run});
        assert_eq!(
            rpc(
                "send-now-while-active",
                "orchestration.dispatchCommand",
                &send_now
            )["_tag"],
            "Failure"
        );
        let stop = json!({"type":"run.interrupt","commandId":"browser-stop",
            "threadId":"browser-thread","runId":held_run,"holdQueue":true});
        let mut wrong_thread = stop.clone();
        wrong_thread["threadId"] = "browser-claude".into();
        assert_eq!(
            rpc(
                "wrong-thread-stop",
                "orchestration.dispatchCommand",
                &wrong_thread
            )["_tag"],
            "Failure"
        );
        let stopped = rpc("stop", "orchestration.dispatchCommand", &stop);
        assert_eq!(stopped["_tag"], "Success", "{}", stopped["cause"]);
        wait(db, &held_run, "interrupted");
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let state: String = db
                .query_row(
                    "SELECT state FROM native_provider_jobs WHERE run_id=?1",
                    [&held_run],
                    |row| row.get(0),
                )
                .unwrap();
            if state == "interrupted" {
                break;
            }
            assert!(Instant::now() < deadline, "provider worker stayed {state}");
            thread::sleep(Duration::from_millis(25));
        }
        for run in [&queued_run, &inherited_run, &third_run] {
            let state: (String, bool) = db.query_row(
                "SELECT status,json_extract(payload_json,'$.queueHeld') FROM orchestration_v2_projection_runs WHERE run_id=?1",
                [run], |row| Ok((row.get(0)?, row.get(1)?)),
            ).unwrap();
            assert_eq!(state, ("queued".into(), true));
        }
        let edited_file = b"queued edit attachment";
        let edit_upload = rpc(
            "queued-edit-upload",
            "attachments.createUploadUrl",
            &json!({
                "type":"file","name":"edit.txt","mimeType":"text/plain","sizeBytes":edited_file.len(),
            }),
        );
        let pending = edit_upload["value"]["attachmentId"].as_str().unwrap();
        let url = format!(
            "{origin}{}",
            edit_upload["value"]["relativeUrl"].as_str().unwrap()
        );
        assert_eq!(
            agent.post(&url).send_bytes(edited_file).unwrap().status(),
            204
        );
        let edit = json!({"type":"queued-run.edit","commandId":"browser-edit-queued",
            "threadId":"browser-thread","runId":third_run,"text":"fixture edit draft [edit.txt](t3-context://v1/file/edit-file)",
            "attachments":[{"type":"file","id":pending,"name":"edit.txt","mimeType":"text/plain","sizeBytes":edited_file.len()}],
            "modelSelection":{"instanceId":"codex","model":"fixture-edited-model","options":[]},
            "context":{"version":1,"records":[{"version":1,"kind":"file","contextId":"edit-file",
                "label":"edit.txt","name":"edit.txt","mimeType":"text/plain","sizeBytes":edited_file.len(),
                "attachmentId":pending}]}});
        let mut invalid = edit.clone();
        invalid["runId"] = held_run.clone().into();
        assert_eq!(
            rpc("edit-started", "orchestration.dispatchCommand", &invalid)["_tag"],
            "Failure"
        );
        let edited = rpc("edit", "orchestration.dispatchCommand", &edit);
        assert_eq!(edited["_tag"], "Success", "{}", edited["cause"]);
        let attachments: String = db.query_row(
            "SELECT json_extract(payload_json,'$.attachments') FROM orchestration_v2_projection_messages WHERE message_id='browser-third-message'",
            [], |row| row.get(0),
        ).unwrap();
        let mut attachments: Value = serde_json::from_str(&attachments).unwrap();
        assert_ne!(attachments[0]["id"], pending);
        let (message_context, item_context, prompt): (String, String, String) = db.query_row(
            "SELECT json_extract(message.payload_json,'$.context'),json_extract(item.payload_json,'$.context'),job.prompt
             FROM orchestration_v2_projection_messages message
             JOIN orchestration_v2_projection_turn_items item USING(run_id)
             JOIN native_provider_jobs job USING(run_id)
             WHERE message.message_id='browser-third-message' AND item.type='user_message'",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(message_context, item_context);
        let bound: Value = serde_json::from_str(&message_context).unwrap();
        assert_eq!(bound["records"][0]["attachmentId"], attachments[0]["id"]);
        let stored_id = attachments[0]["id"].as_str().unwrap();
        assert!(
            prompt.starts_with(
                "fixture edit draft [File: edit.txt; ref=edit-file]

<t3_context version=\"1\">"
            ),
            "{prompt}"
        );
        assert!(
            prompt.contains(&format!("attachmentId: {stored_id}")),
            "{prompt}"
        );
        let mut inline_bytes = image.to_vec();
        inline_bytes.resize(800 * 1024, 0);
        let inline = json!({"threadId":"browser-thread","messageId":"browser-third-message",
            "attachments":[{"type":"image","name":"inline.png","mimeType":"image/png",
                "sizeBytes":inline_bytes.len(),"dataUrl":format!("data:image/png;base64,{}", STANDARD.encode(&inline_bytes))}]});
        let persisted = rpc("persist-inline", "assets.persistChatAttachments", &inline);
        assert_eq!(persisted["_tag"], "Success", "{}", persisted["cause"]);
        assert_eq!(
            persisted["value"],
            rpc("retry-inline", "assets.persistChatAttachments", &inline)["value"]
        );
        let inline_attachment = &persisted["value"]["attachments"][0];
        assert_eq!(inline_attachment["name"], "inline.png");
        assert_eq!(
            inline_attachment["id"],
            "browser-thread-31bdf4cf-a793-0e6a-cdbf-64f2cd1ca2ab"
        );
        attachments
            .as_array_mut()
            .unwrap()
            .push(inline_attachment.clone());
        let final_edit = json!({"type":"queued-run.edit","commandId":"browser-edit-final",
            "threadId":"browser-thread","runId":third_run,"text":"fixture edited message","attachments":attachments});
        assert_eq!(
            rpc(
                "edit-keep-file",
                "orchestration.dispatchCommand",
                &final_edit
            )["_tag"],
            "Success"
        );
        assert_eq!(
            rpc(
                "edit-remove-pending",
                "attachments.delete",
                &json!({"attachmentId":pending})
            )["_tag"],
            "Success"
        );
        assert_eq!(
            edited["value"],
            rpc("retry-edit", "orchestration.dispatchCommand", &edit)["value"]
        );
        let revised: (String, String) = db.query_row(
            "SELECT message.search_text,json_extract(item.payload_json,'$.text')
             FROM orchestration_v2_projection_messages message JOIN orchestration_v2_projection_turn_items item USING(run_id)
             WHERE message.message_id='browser-third-message' AND item.type='user_message'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(
            revised,
            (
                "fixture edited message".into(),
                "fixture edited message".into()
            )
        );
        let mut wrong_thread = send_now.clone();
        wrong_thread["threadId"] = "browser-claude".into();
        assert_eq!(
            rpc(
                "send-now-wrong-thread",
                "orchestration.dispatchCommand",
                &wrong_thread
            )["_tag"],
            "Failure"
        );
        let started = rpc("send-now", "orchestration.dispatchCommand", &send_now);
        assert_eq!(started["_tag"], "Success", "{}", started["cause"]);
        assert_eq!(
            stopped["value"],
            rpc("retry-stop", "orchestration.dispatchCommand", &stop)["value"]
        );
        wait(db, &queued_run, "completed");
        wait(db, &inherited_run, "completed");
        wait(db, &third_run, "completed");
        assert_eq!(
            started["value"],
            rpc("retry-send-now", "orchestration.dispatchCommand", &send_now)["value"]
        );
        let order = |run: &str| {
            db.query_row::<(i64, i64), _, _>(
            "SELECT event.sequence,run.ordinal FROM orchestration_events event
             JOIN orchestration_v2_projection_runs run ON run.run_id=json_extract(event.payload_json,'$.id')
             WHERE event.event_type='run.updated' AND json_extract(event.payload_json,'$.status')='running'
             AND event.stream_id='browser-thread' AND run.run_id=?1",
            [run], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap()
        };
        let selected_order = order(&inherited_run);
        let third_order = order(&third_run);
        let earlier_order = order(&queued_run);
        assert!(selected_order.0 < third_order.0 && third_order.0 < earlier_order.0);
        assert!(selected_order.1 < third_order.1 && third_order.1 < earlier_order.1);
        let resume =
            json!({"type":"queue.resume","commandId":"browser-resume","threadId":"browser-thread"});
        let resumed = rpc("resume", "orchestration.dispatchCommand", &resume);
        assert_eq!(resumed["_tag"], "Success", "{}", resumed["cause"]);
        assert_eq!(
            resumed["value"],
            rpc("retry-resume", "orchestration.dispatchCommand", &resume)["value"]
        );
        assert_eq!(selected_model(), "fixture-next-model");
        assert_eq!(
            queued_response["value"],
            rpc("9", "orchestration.dispatchCommand", &queued)["value"]
        );
        assert_eq!(
            cancelled["value"],
            rpc("retry-cancel", "orchestration.dispatchCommand", &cancel)["value"]
        );
        let discarded_state: (String, String, bool) = db
            .query_row(
                "SELECT job.state,node.status,json_extract(run.payload_json,'$.startedAt') IS NULL
             FROM native_provider_jobs job JOIN orchestration_v2_projection_runs run USING(run_id)
             JOIN orchestration_v2_projection_nodes node USING(run_id) WHERE run.run_id=?1",
                [&discarded_run],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            discarded_state,
            ("cancelled".into(), "cancelled".into(), true)
        );
        let projection = rpc(
            "after-cancel",
            "orchestration.getThreadProjection",
            &json!({"threadId":"browser-thread"}),
        );
        assert_eq!(projection["_tag"], "Success");
        assert!(
            !projection["value"]["visibleTurnItems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["item"]["runId"] == discarded_run)
        );
        db.execute(
            "UPDATE orchestration_v2_projection_turn_items
             SET payload_json=json_set(payload_json,'$.inputIntent','turn_start')
             WHERE turn_item_id='item:browser-discarded-message'",
            [],
        )
        .unwrap();
        let legacy = rpc(
            "after-legacy-cancel",
            "orchestration.getThreadProjection",
            &json!({"threadId":"browser-thread"}),
        );
        assert_eq!(legacy["_tag"], "Success");
        assert!(
            !legacy["value"]["visibleTurnItems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["item"]["runId"] == discarded_run)
        );
        let active_pt_id = legacy["value"]["thread"]["activeProviderThreadId"]
            .as_str()
            .expect("activeProviderThreadId should be set after turn");
        assert!(
            legacy["value"]["providerThreads"]
                .as_array()
                .unwrap()
                .iter()
                .any(|pt| {
                    pt["id"] == active_pt_id
                        && pt["appThreadId"] == "browser-thread"
                        && pt["providerInstanceId"] == "codex"
                }),
            "activeProviderThreadId should match projection.providerThreads for handoff support"
        );

        let switch = json!({"type":"provider.switch","commandId":"switch-to-claude",
            "threadId":"browser-thread","modelSelection":{"instanceId":"claudeAgent","model":"fixture-model","options":[]}});
        let selected = rpc("switch", "orchestration.dispatchCommand", &switch);
        assert_eq!(selected["_tag"], "Success", "{selected}");
        let send = |id: &str, text: &str| {
            json!({"type":"message.dispatch",
            "commandId":id,"threadId":"browser-thread","messageId":id,"createdBy":"user",
            "creationSource":"web","text":text,"attachments":[],"dispatchMode":{"type":"start_immediately"}})
        };
        let run_for = |message: &str| {
            db.query_row::<String, _, _>(
                "SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id=?1",
                [message],
                |row| row.get(0),
            )
            .unwrap()
        };
        let titles = |thread: &str| {
            db.query_row::<(String, String), _, _>(
            "SELECT title,json_extract(payload_json,'$.title') FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [thread], |row| Ok((row.get(0)?, row.get(1)?))).unwrap()
        };
        let mut switch_send = send("switch-message", "fixture switch provider");
        switch_send["titleSeed"] = "Ignored seed".into();
        let dispatch = rpc("switch-send", "orchestration.dispatchCommand", &switch_send);
        assert_eq!(dispatch["_tag"], "Success", "{dispatch}");
        assert_eq!(
            titles("browser-thread"),
            ("Browser thread".into(), "Browser thread".into())
        );
        let switched = run_for("switch-message");
        wait(db, &switched, "completed");
        let native = || {
            db.query_row::<String, _, _>("SELECT native_session FROM native_provider_threads WHERE thread_id='browser-thread'", [], |row| row.get(0)).unwrap()
        };
        assert!(native().ends_with("abd"));

        let fork = json!({"type":"thread.fork","commandId":"create-browser-fork",
            "sourceThreadId":"browser-thread","targetThreadId":"browser-fork",
            "sourcePoint":{"type":"run","runId":queued_run},"createdBy":"user","creationSource":"web"});
        let fork_result = rpc("fork", "orchestration.dispatchCommand", &fork);
        assert_eq!(fork_result["_tag"], "Success", "{fork_result}");
        assert_eq!(
            fork_result["value"],
            rpc("fork-retry", "orchestration.dispatchCommand", &fork)["value"]
        );
        let mut collision = fork.clone();
        collision["commandId"] = "fork-collision".into();
        assert_eq!(
            rpc(
                "fork-collision",
                "orchestration.dispatchCommand",
                &collision
            )["_tag"],
            "Failure"
        );
        let pending_fork: String = db.query_row(
            "SELECT status FROM orchestration_v2_projection_context_transfers WHERE type='fork' AND target_thread_id='browser-fork'",
            [], |row| row.get(0)).unwrap();
        assert_eq!(pending_fork, "pending");
        let mut follow = send("fork-message", "fixture fork delta");
        follow["threadId"] = "browser-fork".into();
        follow["modelSelection"] =
            json!({"instanceId":"codex","model":"fixture-model","options":[]});
        follow["titleSeed"] = "Seeded fork title".into();
        let follow_result = rpc(
            "fork-first-message",
            "orchestration.dispatchCommand",
            &follow,
        );
        assert_eq!(follow_result["_tag"], "Success", "{follow_result}");
        assert_eq!(
            titles("browser-fork"),
            ("Seeded fork title".into(), "Seeded fork title".into())
        );
        let fork_run = run_for("fork-message");
        let seed: (i64, Option<String>) = db.query_row(
            "SELECT count(*), max(json_extract(payload_json,'$.titleRegeneration.requestId'))
             FROM orchestration_events WHERE stream_id='browser-fork'
             AND event_type='thread.metadata-updated' AND json_extract(payload_json,'$.title')='Seeded fork title'
             AND stream_version < (SELECT stream_version FROM orchestration_events
                 WHERE stream_id='browser-fork' AND event_type='run.created' AND json_extract(payload_json,'$.id')=?1)",
            [&fork_run], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(seed, (1, Some(fork_run.clone())));
        wait(db, &fork_run, "completed");
        let consumed_fork: (String, String) = db.query_row(
            "SELECT status,target_run_id FROM orchestration_v2_projection_context_transfers WHERE type='fork' AND target_thread_id='browser-fork'",
            [], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
        assert_eq!(consumed_fork, ("consumed".into(), fork_run.clone()));
        let merge = json!({"type":"thread.merge_back","commandId":"stage-merge","sourceThreadId":"browser-fork",
            "targetThreadId":"browser-thread","sourcePoint":{"type":"run","runId":fork_run},"createdBy":"user","creationSource":"web"});
        let staged = rpc("merge", "orchestration.dispatchCommand", &merge);
        assert_eq!(staged["_tag"], "Success", "{staged}");
        assert_eq!(
            staged["value"],
            rpc("retry-merge", "orchestration.dispatchCommand", &merge)["value"]
        );
        let rejected = rpc(
            "merge-failure",
            "orchestration.dispatchCommand",
            &send("failed-merge-message", "fixture fail merge"),
        );
        assert_eq!(rejected["_tag"], "Success", "{rejected}");
        wait(db, &run_for("failed-merge-message"), "failed");
        assert!(native().ends_with("abd"));
        let pending: String = db.query_row(
            "SELECT status FROM orchestration_v2_projection_context_transfers WHERE type='merge_back'",
            [], |row| row.get(0)).unwrap();
        assert_eq!(pending, "pending");
        let dispatch = rpc(
            "merge-send",
            "orchestration.dispatchCommand",
            &send("merge-message", "fixture apply merge"),
        );
        assert_eq!(dispatch["_tag"], "Success", "{dispatch}");
        let merged = run_for("merge-message");
        wait(db, &merged, "completed");
        assert!(native().ends_with("abe"));
        let consumed: String = db.query_row(
            "SELECT status FROM orchestration_v2_projection_context_transfers WHERE type='merge_back' AND target_run_id=?1",
            [&merged], |row| row.get(0)).unwrap();
        assert_eq!(consumed, "consumed");

        let session: Value = serde_json::from_str(
            &agent
                .get(&format!("{origin}/api/auth/session"))
                .set("Cookie", cookie)
                .call()
                .unwrap()
                .into_string()
                .unwrap(),
        )
        .unwrap();
        command(
            home,
            bin,
            &[
                "auth",
                "session",
                "revoke",
                session["sessionId"].as_str().unwrap(),
            ],
        );
        let url = format!(
            "{origin}{}",
            upload["value"]["relativeUrl"].as_str().unwrap()
        );
        assert!(matches!(
            agent.post(&url).send_bytes(b"\xff\xd8\xffa"),
            Err(ureq::Error::Status(404, _))
        ));
        assert!(matches!(
            agent.get(&asset_url).call(),
            Err(ureq::Error::Status(404, _))
        ));
        assert!(matches!(
            agent.get(&text_preview_url).call(),
            Err(ureq::Error::Status(404, _))
        ));
    }
}
fn wait(db: &Connection, rid: &str, expected: &str) {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let result = db.query_row(
            "SELECT state,error FROM native_provider_jobs WHERE run_id=?1",
            [rid],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        );
        let (state, reason) = match result {
            Err(error)
                if Instant::now() < end
                    && matches!(
                        error.sqlite_error_code(),
                        Some(
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        )
                    ) =>
            {
                thread::sleep(Duration::from_millis(60));
                continue;
            }
            result => result.unwrap_or_else(|error| panic!("reading state for job {rid}: {error}")),
        };
        if state == expected {
            return;
        }
        assert!(
            state != "failed" && Instant::now() < end,
            "job {rid}: {state}: {reason:?}"
        );
        thread::sleep(Duration::from_millis(60));
    }
}

#[test]
fn project_coordinator_dispatches_once_and_switches_with_saved_context() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let cwd = home.join("project");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&cwd).unwrap();
    let fixture = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    compiler::copy_fixture("provider", &fixture);
    fs::copy(
        &fixture,
        bin.join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        }),
    )
    .unwrap();
    let git = |args: &[&str]| {
        let result = Command::new("git")
            .current_dir(&cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{args:?}: {result:?}");
    };
    git(&["init", "-b", "main"]);
    fs::write(cwd.join("workspace"), "test").unwrap();
    git(&["add", "workspace"]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.test",
        "commit",
        "-m",
        "Initial",
    ]);
    command(home, &bin, &["project", "add", cwd.to_str().unwrap()]);
    let db = Connection::open(home.join("userdata/statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let project: String = db
        .query_row("SELECT project_id FROM projection_projects", [], |row| {
            row.get(0)
        })
        .unwrap();
    let coord = |mut input: Value, ok: bool| {
        input["projectId"] = json!(project);
        let mut child = cli(home, &bin)
            .args(["project", "coordinate"])
            .env(
                "PATH",
                std::env::join_paths(
                    std::iter::once(bin.clone())
                        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                )
                .unwrap(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let result = child.wait_with_output().unwrap();
        assert_eq!(result.status.success(), ok, "{input}: {result:?}");
        if ok {
            serde_json::from_slice(&result.stdout).unwrap()
        } else {
            Value::Null
        }
    };
    coord(
        json!({"operation":"instructions","expectedRevision":0,"text":"Keep tests local"}),
        true,
    );
    let start = || {
        let port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let path = std::env::join_paths(
            std::iter::once(bin.clone())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut server = Server(
            cli(home, &bin)
                .env("PATH", path)
                .args([
                    "serve",
                    "--host",
                    "127.0.0.1",
                    "--port",
                    &port.to_string(),
                    "--no-browser",
                ])
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(bytes) = fs::read(home.join("userdata/server-runtime.json"))
                && serde_json::from_slice::<Value>(&bytes).unwrap()["pid"] == server.0.id()
            {
                return server;
            }
            assert!(Instant::now() < end && server.0.try_wait().unwrap().is_none());
            thread::sleep(Duration::from_millis(30));
        }
    };
    let server = start();
    let claude = coord(
        json!({"operation":"send","expectedRevision":1,"idempotencyKey":"claude-first","providerInstanceId":"claudeAgent","model":"fixture-model","text":"fixture propose a task"}),
        true,
    );
    wait(&db, claude["runId"].as_str().unwrap(), "completed");
    let decision = coord(
        json!({"operation":"remember","expectedRevision":2,"sourceThreadId":claude["threadId"],"text":"Inspect the worktree"}),
        true,
    );
    assert_eq!(decision["decisions"][0]["text"], "Inspect the worktree");
    let state = coord(
        json!({"operation":"createTask","expectedRevision":3,"text":"fixture approved worker task"}),
        true,
    );
    let task = &state["tasks"][0]["id"];
    coord(
        json!({"operation":"launch","expectedRevision":4,"idempotencyKey":"unsupported","taskId":task,"providerInstanceId":"unavailable","model":"fixture-model"}),
        false,
    );
    let launch = json!({"operation":"launch","expectedRevision":4,"idempotencyKey":"approved-worker","taskId":task,"providerInstanceId":"codex","model":"fixture-model"});
    db.execute_batch(
        "CREATE TRIGGER interrupt_project_enqueue BEFORE INSERT ON native_provider_jobs
        BEGIN SELECT RAISE(ABORT, 'fixture interruption after worktree creation'); END;",
    )
    .unwrap();
    coord(launch.clone(), false);
    let worktrees = home.join("userdata/project-worktrees");
    let reserved_path = fs::read_dir(&worktrees)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(reserved_path.join("workspace").is_file());
    db.execute_batch("DROP TRIGGER interrupt_project_enqueue")
        .unwrap();
    drop(server);
    let server = start();
    let worker = coord(launch.clone(), true);
    wait(&db, worker["runId"].as_str().unwrap(), "completed");
    drop(server);
    let _server = start();
    assert_eq!(coord(launch, true), worker);
    let cwd_for_worker: String = db.query_row("SELECT json_extract(payload_json,'$.worktreePath') FROM orchestration_v2_projection_threads WHERE thread_id=?1", [worker["threadId"].as_str().unwrap()], |row| row.get(0)).unwrap();
    assert_ne!(Path::new(&cwd_for_worker), cwd);
    assert_eq!(
        fs::canonicalize(&cwd_for_worker).unwrap(),
        fs::canonicalize(reserved_path).unwrap()
    );
    assert_eq!(fs::read_dir(worktrees).unwrap().count(), 1);
    assert!(Path::new(&cwd_for_worker).join("workspace").is_file());
    let overview = coord(json!({"operation":"overview"}), true);
    assert_eq!(overview["tasks"][0]["status"], "completed");
    assert_eq!(overview["tasks"][0]["threadId"], worker["threadId"]);
    let switched = coord(
        json!({"operation":"send","expectedRevision":5,"idempotencyKey":"codex-switch","providerInstanceId":"codex","model":"fixture-model","text":"fixture review the result"}),
        true,
    );
    assert_ne!(claude["threadId"], switched["threadId"]);
    wait(&db, switched["runId"].as_str().unwrap(), "completed");
    let prompt: String = db
        .query_row(
            "SELECT prompt FROM native_provider_jobs WHERE run_id=?1",
            [switched["runId"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    for part in [
        "Keep tests local",
        "Inspect the worktree",
        "approved worker task",
    ] {
        assert!(prompt.contains(part), "{prompt}");
    }
    let jobs: i64 = db
        .query_row(
            "SELECT count(*) FROM native_provider_jobs WHERE thread_id=?1",
            [worker["threadId"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(jobs, 1);
    let inbox = || coord(json!({"operation":"inbox"}), true);
    let pending = inbox();
    assert_eq!(pending["items"][0]["taskId"], *task);
    assert_eq!(pending["items"][0]["threadId"], worker["threadId"]);
    assert_eq!(pending["items"][0]["runId"], worker["runId"]);
    assert!(pending["items"][0]["output"].is_string());
    coord(
        json!({"operation":"reviewTask","expectedRevision":pending["revision"],"taskId":task,
        "runId":"stale-run","outcome":"accept"}),
        false,
    );
    let returned = coord(
        json!({"operation":"reviewTask","expectedRevision":pending["revision"],"taskId":task,
        "runId":worker["runId"],"outcome":"requestChanges","feedback":"Cover the retry edge case"}),
        true,
    );
    assert_eq!(inbox()["items"], json!([]));
    let follow_up = coord(
        json!({"operation":"send","expectedRevision":returned["revision"],"idempotencyKey":"worker-follow-up","taskId":task,"providerInstanceId":"codex","model":"fixture-model","text":"fixture approved worker follow-up"}),
        true,
    );
    assert_eq!(follow_up["threadId"], worker["threadId"]);
    wait(&db, follow_up["runId"].as_str().unwrap(), "completed");
    let follow_up_prompt: String = db
        .query_row(
            "SELECT prompt FROM native_provider_jobs WHERE run_id=?1",
            [follow_up["runId"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(follow_up_prompt.contains("Cover the retry edge case"));
    let revised = inbox();
    assert_eq!(revised["items"][0]["runId"], follow_up["runId"]);
    let accepted = coord(
        json!({"operation":"reviewTask","expectedRevision":revised["revision"],"taskId":task,
        "runId":follow_up["runId"],"outcome":"accept"}),
        true,
    );
    assert_eq!(accepted["tasks"][0]["status"], "completed");
    assert_eq!(inbox()["items"], json!([]));
}

#[test]
fn linked_project_dispatch_reconciles_after_both_hosts_restart() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let target = temp.path().join("target");
    let bin = temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let fixture = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    compiler::copy_fixture("linked_worker", &fixture);
    fs::copy(
        &fixture,
        bin.join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        }),
    )
    .unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let make_project = |base: &Path, name: &str| {
        let cwd = base.join(name);
        fs::create_dir_all(&cwd).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&cwd)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        git(&["init", "-b", "main"]);
        fs::write(cwd.join("workspace"), name).unwrap();
        git(&["add", "workspace"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "-m",
            "Initial",
        ]);
        command(base, &bin, &["project", "add", cwd.to_str().unwrap()]);
        let db = Connection::open(base.join("userdata/statev2.sqlite")).unwrap();
        db.query_row(
            "SELECT project_id FROM projection_projects WHERE title=?1",
            [name],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    let source_project = make_project(&home, "source");
    let target_project = make_project(&target, "target-workspace");
    let other = make_project(&target, "unrelated-workspace");
    for base in [&home, &target] {
        fs::write(
            base.join("userdata/settings.json"),
            r#"{"linkedEnvironmentsEnabled":true}"#,
        )
        .unwrap();
    }
    let port = || {
        TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    };
    let (home_port, target_port) = (port(), port());
    let start = |base: &Path, port: u16| {
        let mut server = Server(
            cli(base, &bin)
                .env("PATH", &path)
                .args([
                    "serve",
                    "--host",
                    "127.0.0.1",
                    "--port",
                    &port.to_string(),
                    "--no-browser",
                ])
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            if fs::read(base.join("userdata/server-runtime.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|state| state["pid"] == server.0.id())
            {
                return server;
            }
            assert!(Instant::now() < end && server.0.try_wait().unwrap().is_none());
            thread::sleep(Duration::from_millis(30));
        }
    };
    let coord = |base: &Path, project: &str, mut input: Value, expected_error: Option<&str>| {
        input["projectId"] = json!(project);
        let mut child = cli(base, &bin)
            .args(["project", "coordinate"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        if let Some(error) = expected_error {
            assert!(
                !output.status.success() && String::from_utf8_lossy(&output.stderr).contains(error),
                "{input}: {output:?}"
            );
            Value::Null
        } else {
            assert!(output.status.success(), "{input}: {output:?}");
            serde_json::from_slice(&output.stdout).unwrap()
        }
    };
    let a = start(&home, home_port);
    let b = start(&target, target_port);
    let approval: Value = serde_json::from_str(&command(
        &target,
        &bin,
        &[
            "auth",
            "pairing",
            "create",
            "--json",
            "--scope",
            "orchestration:read",
            "--scope",
            "orchestration:operate",
        ],
    ))
    .unwrap();
    command(
        &home,
        &bin,
        &[
            "environment",
            "link",
            &format!("http://127.0.0.1:{target_port}"),
            "--pairing-code",
            approval["credential"].as_str().unwrap(),
            "--access",
            "approval-required",
        ],
    );
    let linked: Value =
        serde_json::from_str(&command(&home, &bin, &["environment", "list", "--json"])).unwrap();
    let environment = &linked[0]["environmentId"];
    let target_db = Connection::open(target.join("userdata/statev2.sqlite")).unwrap();
    target_db.busy_timeout(Duration::from_secs(5)).unwrap();
    let uid: String = target_db.query_row(
        "SELECT session_id FROM auth_sessions WHERE subject='mcp-client' AND revoked_at IS NULL",
        [], |row| row.get(0)).unwrap();
    coord(
        &home,
        &source_project,
        json!({"operation":"instructions","expectedRevision":0,
        "text":format!("home-only instruction {}never-forwarded", "x".repeat(4096))}),
        None,
    );
    let state = coord(
        &home,
        &source_project,
        json!({"operation":"createTask","expectedRevision":1,
        "text":"fixture linked worker task"}),
        None,
    );
    let task = &state["tasks"][0]["id"];
    let mut launch = json!({"operation":"launch","expectedRevision":2,"idempotencyKey":"linked-worker",
        "taskId":task,"providerInstanceId":"codex","model":"fixture-model",
        "linkedHost":{"environmentId":environment,"projectId":target_project,"forwardContext":false}});
    coord(&home, &source_project, launch.clone(), Some("403"));
    launch["linkedHost"]["forwardContext"] = json!(true);
    coord(&home, &source_project, launch.clone(), Some("403"));
    let authorization = json!({"operation":"authorizeLinked","expectedRevision":0,
        "peerSessionId":uid,"allowed":true});
    coord(&target, &target_project, authorization.clone(), None);
    let mut wrong = launch.clone();
    wrong["linkedHost"]["projectId"] = json!(&other);
    coord(&home, &source_project, wrong, Some("403"));
    target_db.execute("UPDATE projection_projects SET archived_at='2026-12-07T00:00:00.000Z' WHERE project_id=?1",
        [&target_project]).unwrap();
    coord(&home, &source_project, launch.clone(), Some("404"));
    target_db
        .execute(
            "UPDATE projection_projects SET archived_at=NULL WHERE project_id=?1",
            [&target_project],
        )
        .unwrap();
    assert!(!target.join("userdata/project-worktrees").exists());

    let backlog = coord(
        &home,
        &source_project,
        json!({"operation":"createTask","expectedRevision":2,
        "text":"Approve linked worker prerequisites"}),
        None,
    );
    let prerequisite = &backlog["tasks"][1]["id"];
    coord(
        &home,
        &source_project,
        json!({"operation":"updateTask","expectedRevision":3,
        "taskId":task,"dependencyIds":[prerequisite]}),
        None,
    );
    launch["expectedRevision"] = json!(4);
    coord(&home, &source_project, launch.clone(), Some("(424)"));
    assert!(!target.join("userdata/project-worktrees").exists());
    coord(
        &home,
        &source_project,
        json!({"operation":"updateTask","expectedRevision":4,
        "taskId":prerequisite,"status":"completed"}),
        None,
    );
    launch["expectedRevision"] = json!(5);

    target_db
        .execute_batch(
            "CREATE TRIGGER interrupt_linked_enqueue BEFORE INSERT ON native_provider_jobs
        BEGIN SELECT RAISE(ABORT, 'fixture interruption after worktree creation'); END;",
        )
        .unwrap();
    coord(&home, &source_project, launch.clone(), Some("422"));
    let worktrees = target.join("userdata/project-worktrees");
    let reserved = fs::read_dir(&worktrees)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        fs::read_to_string(reserved.join("workspace")).unwrap(),
        "target-workspace"
    );
    target_db
        .execute_batch("DROP TRIGGER interrupt_linked_enqueue")
        .unwrap();
    drop(a);
    drop(b);
    let _a = start(&home, home_port);
    let _b = start(&target, target_port);
    let reconcile = json!({"operation":"reconcileLinked","taskId":task});
    let worker = coord(&home, &source_project, reconcile.clone(), None);
    wait(&target_db, worker["runId"].as_str().unwrap(), "completed");
    let replay = coord(&home, &source_project, launch.clone(), None);
    assert_eq!(worker["runId"], replay["runId"]);
    assert_eq!(worker["threadId"], replay["threadId"]);
    launch["model"] = json!("different-model");
    coord(&home, &source_project, launch, Some("409"));
    let linked_thread = worker["threadId"].as_str().unwrap();
    target_db
        .execute(
            "UPDATE orchestration_v2_projection_threads
        SET payload_json=json_set(payload_json,'$.pullRequests',json(?1)) WHERE thread_id=?2",
            [
                r#"[{"url":"https://github.com/example/project/pull/1"}]"#,
                linked_thread,
            ],
        )
        .unwrap();
    target_db
        .execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests
        (runtime_request_id,thread_id,node_id,kind,status,created_at,payload_json)
        VALUES ('linked-review',?1,'review-node','approval','pending','2026-12-07','{}')",
            [linked_thread],
        )
        .unwrap();
    let result = coord(&home, &source_project, reconcile.clone(), None);
    assert_eq!(result["status"], "completed");
    assert_eq!(result["output"], "Linked fixture result");
    let open_thread = json!({"operation":"linkedThread","taskId":task});
    let transcript = coord(&home, &source_project, open_thread.clone(), None);
    assert_eq!(transcript["threadId"], worker["threadId"]);
    assert_eq!(transcript["messages"][0]["role"], "user");
    assert!(
        transcript["messages"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with("fixture linked worker task")
    );
    assert_eq!(transcript["messages"][1]["role"], "assistant");
    assert_eq!(transcript["messages"][1]["text"], "Linked fixture result");
    assert!(transcript["olderOffset"].is_null());
    coord(
        &home,
        &source_project,
        json!({"operation":"linkedThread","taskId":linked_thread}),
        Some("404"),
    );
    let overview = coord(
        &home,
        &source_project,
        json!({"operation":"overview"}),
        None,
    );
    assert_eq!(overview["tasks"][0]["status"], "completed");
    assert_eq!(overview["tasks"][0]["taskStatus"], "running");
    assert_eq!(overview["tasks"][0]["threadId"], worker["threadId"]);
    assert_eq!(overview["tasks"][0]["pendingReview"]["kind"], "approval");
    assert_eq!(
        overview["tasks"][0]["pullRequests"][0]["url"],
        "https://github.com/example/project/pull/1"
    );
    assert_eq!(
        overview["tasks"][0]["linkedWorker"]["environmentId"],
        *environment
    );
    assert!(
        overview["tasks"][0]["threadLink"]
            .as_str()
            .unwrap()
            .contains(environment.as_str().unwrap())
    );
    let inbox = coord(&home, &source_project, json!({"operation":"inbox"}), None);
    assert_eq!(inbox["items"][0]["taskId"], *task);
    assert_eq!(inbox["items"][0]["runId"], worker["runId"]);
    assert_eq!(
        inbox["items"][0]["threadLink"],
        overview["tasks"][0]["threadLink"]
    );
    assert_eq!(inbox["items"][0]["output"], "Linked fixture result");
    assert_eq!(
        inbox["items"][0]["pullRequests"],
        overview["tasks"][0]["pullRequests"]
    );
    let (prompt, destination, mode): (String, String, String) = target_db
        .query_row(
            "SELECT j.prompt,t.project_id,json_extract(t.payload_json,'$.runtimeMode')
        FROM native_provider_jobs j JOIN orchestration_v2_projection_threads t USING(thread_id)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(destination, target_project);
    assert_eq!(mode, "approval-required");
    assert!(
        prompt.contains("home-only instruction") && prompt.contains("fixture linked worker task")
    );
    assert!(!prompt.contains("never-forwarded"));
    assert_eq!(fs::read_dir(worktrees).unwrap().count(), 1);
    assert_eq!(
        target_db
            .query_row("SELECT count(*) FROM native_provider_jobs", [], |row| row
                .get::<_, i64>(
                0
            ))
            .unwrap(),
        1
    );
    assert!(!home.join("userdata/project-worktrees").exists());
    assert!(
        coord(
            &target,
            &target_project,
            json!({"operation":"overview"}),
            None
        )["tasks"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        coord(&target, &other, json!({"operation":"overview"}), None)["tasks"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let task_text = "fixture linked Claude task";
    let task_text = format!("{}{task_text}", "x".repeat(16 * 1024 - task_text.len()));
    let state = coord(
        &home,
        &source_project,
        json!({"operation":"createTask","expectedRevision":overview["revision"],
        "text":task_text,"dependencyIds":[task]}),
        None,
    );
    let claude_task = &state["tasks"].as_array().unwrap().last().unwrap()["id"];
    let mut next_launch = json!({"operation":"launch","expectedRevision":state["revision"],
        "idempotencyKey":"linked-claude","taskId":claude_task,"providerInstanceId":"claudeAgent","model":"fixture-model",
        "linkedHost":{"environmentId":environment,"projectId":target_project,"forwardContext":true}});
    coord(&home, &source_project, next_launch.clone(), Some("(424)"));
    let accepted = coord(
        &home,
        &source_project,
        json!({"operation":"reviewTask",
        "expectedRevision":state["revision"],"taskId":task,"runId":worker["runId"],"outcome":"accept"}),
        None,
    );
    next_launch["expectedRevision"] = accepted["revision"].clone();
    let claude = coord(&home, &source_project, next_launch, None);
    wait(&target_db, claude["runId"].as_str().unwrap(), "completed");
    let claude = coord(
        &home,
        &source_project,
        json!({"operation":"reconcileLinked","taskId":claude_task}),
        None,
    );
    assert_eq!(claude["output"], "Linked Claude result");
    let inbox = coord(&home, &source_project, json!({"operation":"inbox"}), None);
    let returned = coord(
        &home,
        &source_project,
        json!({"operation":"reviewTask",
        "expectedRevision":inbox["revision"],"taskId":claude_task,"runId":claude["runId"],
        "outcome":"requestChanges","feedback":"Recheck the linked output"}),
        None,
    );
    assert_eq!(
        coord(&home, &source_project, json!({"operation":"inbox"}), None)["items"],
        json!([])
    );
    let revision = coord(
        &home,
        &source_project,
        json!({"operation":"launch",
        "expectedRevision":returned["revision"],"idempotencyKey":"linked-revision",
        "taskId":claude_task,"providerInstanceId":"claudeAgent","model":"fixture-model",
        "linkedHost":{"environmentId":environment,"projectId":target_project,"forwardContext":true}}),
        None,
    );
    assert_ne!(revision["runId"], claude["runId"]);
    let revision_prompt: String = target_db
        .query_row(
            "SELECT prompt FROM native_provider_jobs WHERE run_id=?1",
            [revision["runId"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(revision_prompt.contains("Recheck the linked output"));
    assert!(revision_prompt.contains(claude["threadId"].as_str().unwrap()));
    wait(&target_db, revision["runId"].as_str().unwrap(), "completed");
    coord(
        &home,
        &source_project,
        json!({"operation":"reconcileLinked","taskId":claude_task}),
        None,
    );
    let inbox = coord(&home, &source_project, json!({"operation":"inbox"}), None);
    assert_eq!(inbox["items"][0]["runId"], revision["runId"]);
    coord(
        &home,
        &source_project,
        json!({"operation":"reviewTask","expectedRevision":inbox["revision"],
        "taskId":claude_task,"runId":revision["runId"],"outcome":"accept"}),
        None,
    );
    assert_eq!(
        coord(&home, &source_project, json!({"operation":"inbox"}), None)["items"],
        json!([])
    );
    let mut revoke = authorization;
    revoke["expectedRevision"] = json!(1);
    revoke["allowed"] = json!(false);
    coord(&target, &target_project, revoke, None);
    coord(&home, &source_project, reconcile, Some("403"));
    coord(&home, &source_project, open_thread, Some("403"));
}

#[test]
fn managed_codex_install_start_reuses_supported_local_codex() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    let suffix = std::env::consts::EXE_SUFFIX;
    let executable = bin.join(format!("codex{suffix}"));
    compiler::copy_fixture("provider", &executable);
    fs::hard_link(
        &executable,
        bin.join(format!("codex-code-mode-host{suffix}")),
    )
    .unwrap();
    let state = home.join("userdata");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("settings.json"), json!({
        "enableProviderUpdateChecks":false,
        "providerInstances":{"codex":{"driver":"codex","enabled":false,"config":{"setupMode":"managed"}}}
    }).to_string()).unwrap();
    let mut server_command = cli(home, &bin);
    server_command.env("T3_FIXTURE_CODEX_VERSION", "0.166.0");
    let _server = server_with_command(home, server_command);
    let input = json!({"instanceId":"codex"});
    let denied = read_rpc(home, &bin, "orchestration:read")("provider.install.start", &input);
    assert_eq!(
        denied["cause"][0]["error"]["requiredPermission"], "providers:manage",
        "{denied}"
    );
    let config = read_rpc(home, &bin, "orchestration:read")("server.getConfig", &json!({}));
    let codex = config["value"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["instanceId"] == "codex")
        .unwrap();
    // Node's CodexManagedProvider advertises browser sign-in for every managed instance.
    assert_eq!(
        codex["setup"],
        json!({"canAuthenticate":true,"canInstall":true})
    );
    let result = read_rpc(home, &bin, "providers:manage")("provider.install.start", &input);
    assert_eq!(result["value"]["phase"], "succeeded", "{result}");
    assert_eq!(result["value"]["source"], "local");
    assert_eq!(result["value"]["installedVersion"], "0.166.0");
    let mut ws = scoped_socket(home, &bin, &["orchestration:read"]);
    ws.send(tungstenite::Message::Text(json!({
        "_tag":"Request","id":"install","tag":"provider.install.subscribe","payload":input,"headers":[],
    }).to_string().into())).unwrap();
    let frame: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(frame["_tag"], "Chunk", "{frame}");
    assert_eq!(frame["values"][0], result["value"]);
    assert!(!home.join("tools/codex").exists());
}
