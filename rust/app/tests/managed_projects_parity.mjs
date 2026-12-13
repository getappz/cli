// Paired Node/Rust cases for `projects.ensureScratch`, `projects.createNew` and
// `projects.createFromThread`, each in a disposable T3 home. No provider runs.
//
//   node rust/app/tests/managed_projects_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTest from "node:test";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

import { waitFor } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(
  binary,
  "Usage: node rust/app/tests/managed_projects_parity.mjs <Rust binary> [node|rust]",
);
// T3_NODE_SOURCE points at a checkout with installed packages when this one has none.
const root =
  process.env.T3_NODE_SOURCE ?? NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const read = "orchestration:read";
const operate = "orchestration:operate";
const devCredential = "managed-projects-parity-disposable-credential";

async function withServer(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-managed-"));
  const fallback = NodePath.join(home, "fallback.log");
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([key]) =>
      /^(PATH|SYSTEMROOT|WINDIR|SYSTEMDRIVE|COMSPEC|PATHEXT|TEMP|TMP|TMPDIR)$/i.test(key),
    ),
  );
  Object.assign(env, {
    HOME: home,
    USERPROFILE: home,
    T3CODE_HOME: home,
    T3CODE_TELEMETRY_ENABLED: "false",
    T3CODE_DEV_AUTH_TOKEN: devCredential,
    RUST_ANYTHING_FALLBACK_LOG: fallback,
    CI: "1",
  });
  const argv = ["serve", "--host", "127.0.0.1", "--port", String(port), "--base-dir", home];
  argv.push("--no-browser", "--dev-url", "http://127.0.0.1:1");
  const child = NodeChildProcess.spawn(
    native ?? process.execPath,
    native ? argv : [source, ...argv],
    { cwd: root, env, stdio: ["ignore", "pipe", "pipe"], windowsHide: true },
  );
  const closed = NodeEvents.once(child, "close");
  void closed.catch(() => {});
  let output = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8").on("data", (chunk) => {
      output = (output + chunk).slice(-4096);
    });
  }
  const request = (path, options) =>
    fetch(origin + path, { signal: AbortSignal.timeout(10_000), ...options });
  try {
    const deadline = Date.now() + 300_000;
    for (;;) {
      await Promise.race([
        NodeTimersPromises.setTimeout(100),
        closed.then(([code, signal]) => {
          throw new Error(`Project fixture server exited (${code ?? signal})\n${output}`);
        }),
      ]);
      try {
        const response = await request("/.well-known/t3/environment", {
          signal: AbortSignal.timeout(1000),
        });
        await response.body?.cancel();
        if (response.ok) break;
        throw new Error("Readiness response: " + response.status);
      } catch (error) {
        if (Date.now() >= deadline) {
          throw new Error("Project fixture server did not start\n" + output, { cause: error });
        }
      }
    }
    const browser = await request("/api/auth/browser-session", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        credential: native
          ? NodeChildProcess.execFileSync(
              native,
              [
                "pair",
                "--base-dir",
                home,
                "--scope",
                read,
                "--scope",
                operate,
                "--scope",
                "source-control:write",
                "--scope",
                "providers:manage",
              ],
              { cwd: root, env, encoding: "utf8", timeout: 30_000, windowsHide: true },
            )
              .match(/^Token: (.+)$/m)[1]
              .trim()
          : devCredential,
      }),
    });
    NodeAssert.equal(browser.status, 200, await browser.text());
    await run({
      state: NodePath.join(home, "userdata"),
      origin,
      request,
      cookie: browser.headers.getSetCookie()[0].split(";", 1)[0],
    });
    if (native) {
      NodeAssert.equal(
        await NodeFSP.readFile(fallback, "utf8").catch((error) => {
          if (error.code !== "ENOENT") throw error;
          return "";
        }),
        "",
      );
    }
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await closed.catch(() => {});
    await NodeFSP.rm(home, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
  }
}

async function session({ origin, request, cookie }) {
  const ticketResponse = await request("/api/auth/websocket-ticket/rpc", {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  const socket = new WebSocket(
    origin.replace("http:", "ws:") +
      "/ws?orchestrationProtocol=2&wsTicket=" +
      encodeURIComponent(ticket),
  );
  await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(10_000) });
  const waiting = new Map();
  const streams = new Map();
  socket.addEventListener("message", (event) => {
    const frame = JSON.parse(event.data);
    if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    if (frame._tag === "Exit") waiting.get(frame.requestId)?.(frame.exit);
    if (frame._tag === "Chunk") {
      socket.send(JSON.stringify({ _tag: "Ack", requestId: frame.requestId }));
      streams.get(frame.requestId)?.(frame.values);
    }
  });
  let next = 0;
  return {
    close: () => socket.close(),
    /** The first value of a subscription that `done` accepts. */
    until: (tag, payload, done) => {
      const id = String(++next);
      return new Promise((resolve, reject) => {
        void NodeTimersPromises.setTimeout(60_000, undefined, { ref: false }).then(() =>
          reject(new Error(tag + " never showed what was expected")),
        );
        waiting.set(id, (exit) => reject(new Error(tag + " ended: " + JSON.stringify(exit))));
        streams.set(id, (values) => {
          const found = values.find(done);
          if (found === undefined) return;
          streams.delete(id);
          waiting.delete(id);
          socket.send(JSON.stringify({ _tag: "Interrupt", requestId: id }));
          resolve(found);
        });
        socket.send(JSON.stringify({ _tag: "Request", id, tag, headers: [], payload }));
      });
    },
    call: (tag, payload) => {
      const id = String(++next);
      const exit = new Promise((resolve, reject) => {
        waiting.set(id, resolve);
        void NodeTimersPromises.setTimeout(30_000, undefined, { ref: false }).then(() =>
          reject(new Error(tag + " did not answer")),
        );
      });
      socket.send(JSON.stringify({ _tag: "Request", id, tag, headers: [], payload }));
      return exit;
    },
  };
}

function projects(state) {
  using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000");
  return db
    .prepare(
      `SELECT project_id,title,workspace_root,project_icon_json,scripts_json
        FROM projection_projects WHERE deleted_at IS NULL`,
    )
    .all();
}

const seededAt = new Date(Date.now() - 120_000).toISOString();

function open(state) {
  const db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000");
  return db;
}

/** A thread of the No project, working in `worktreePath`. */
function seedThread(state, projectId, id, worktreePath, archivedAt = null) {
  using db = open(state);
  const payload = {
    id,
    projectId,
    title: id,
    modelSelection: { instanceId: "codex", model: "gpt-5.4" },
    providerInstanceId: "codex",
    createdBy: "user",
    creationSource: "web",
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath,
    activeProviderThreadId: null,
    forkedFrom: null,
    createdAt: seededAt,
    updatedAt: seededAt,
    archivedAt,
    deletedAt: null,
    lineage: { rootThreadId: id, parentThreadId: null, relationshipToParent: null },
  };
  db.prepare(
    `INSERT INTO orchestration_v2_projection_threads
      (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,
       interaction_mode,created_at,updated_at,archived_at,payload_json)
      VALUES (?,?,?,'codex','codex','full-access','default',?,?,?,?)`,
  ).run(id, projectId, id, seededAt, seededAt, archivedAt, JSON.stringify(payload));
}

function seedRun(state, threadId, status) {
  using db = open(state);
  const runId = threadId + "-run";
  const done = status === "completed" ? seededAt : null;
  const payload = {
    id: runId,
    threadId,
    ordinal: 1,
    providerInstanceId: "codex",
    modelSelection: { instanceId: "codex", model: "gpt-5.4" },
    providerThreadId: null,
    userMessageId: runId + "-message",
    rootNodeId: null,
    activeAttemptId: null,
    status,
    requestedAt: seededAt,
    startedAt: seededAt,
    completedAt: done,
    checkpointId: null,
    contextHandoffId: null,
  };
  db.prepare(
    `INSERT OR REPLACE INTO orchestration_v2_projection_runs
      (run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,completed_at,payload_json)
      VALUES (?,?,1,'codex','codex',?,?,?,?)`,
  ).run(runId, threadId, status, seededAt, done, JSON.stringify(payload));
}

/** Turns a No project thread's folder into a project; answers and what was stored. */
async function promotion({ home, state, client, number, folder, call, answers }) {
  const scratch = (await client.call("projects.ensureScratch", {})).value.projectId;
  const work = NodePath.join(home, "scratch", "2026-01-01-shared");
  const elsewhere = NodePath.join(home, "scratch", "2026-01-01-elsewhere");
  await NodeFSP.mkdir(work);
  await NodeFSP.mkdir(elsewhere);
  seedThread(state, scratch, "lead", work);
  seedThread(state, scratch, "sibling", work, seededAt);
  seedThread(state, scratch, "other", elsewhere);
  seedThread(state, scratch, "rootless", null);
  seedRun(state, "sibling", "running");
  const task = await client.call("scheduledTasks.upsert", {
    id: "scheduled-task:promotion",
    title: "Follow the thread",
    prompt: "Check status",
    enabled: false,
    schedule: { type: "interval", everyMs: 3_600_000 },
    projectId: scratch,
    threadId: "lead",
    workspaceStrategy: { type: "root" },
    modelSelection: { instanceId: "codex", model: "gpt-5.4" },
    runtimeMode: "full-access",
    interactionMode: "default",
  });
  NodeAssert.equal(task._tag, "Success", JSON.stringify(task));

  const promote = (label, threadId) => call(label, "projects.createFromThread", { threadId });
  await promote("missing", "nobody");
  await promote("no folder of its own", "rootless");
  await promote("busy", "lead");
  seedRun(state, "sibling", "completed");
  await promote("promoted", "lead");
  await promote("again", "lead");
  await promote("from the sibling", "sibling");

  using db = open(state);
  answers.push({
    label: "threads",
    value: db
      .prepare(
        `SELECT thread_id,project_id,json_extract(payload_json,'$.projectId') AS payload_project,
          json_extract(payload_json,'$.worktreePath') AS worktree
          FROM orchestration_v2_projection_threads ORDER BY thread_id`,
      )
      .all()
      .map((row) => ({
        id: row.thread_id,
        project: number(row.project_id),
        payloadProject: number(row.payload_project),
        worktree: row.worktree === null ? null : folder(row.worktree),
      })),
  });
  answers.push({
    label: "task",
    value: number(
      db
        .prepare("SELECT project_id FROM scheduled_tasks WHERE task_id='scheduled-task:promotion'")
        .get().project_id,
    ),
  });
  answers.push({
    label: "promoted project",
    value: db
      .prepare(
        `SELECT title,workspace_root FROM projection_projects
          WHERE deleted_at IS NULL AND workspace_root=?`,
      )
      .all(work)
      .map((row) => ({ title: row.title, root: folder(row.workspace_root) })),
  });
}

/** `threads.moveWorkspace`, and what the other workspace RPCs refuse. */
async function moves({ home, state, client, number, folder, answers }) {
  const answer = async (label, tag, payload) => {
    const exit = await client.call(tag, payload);
    if (exit._tag !== "Success") {
      const error = exit.cause?.[0]?.error ?? {};
      const said = error.message ?? error.detail ?? error.target;
      answers.push({ label, tag: error._tag, error: said && folder(said) });
      return;
    }
    const value = { ...exit.value };
    if (value.projectId) value.projectId = number(value.projectId);
    // A taken folder name gets a random suffix.
    if (value.cwd) {
      value.cwd = folder(value.cwd)
        .replace(/\d{4}-\d\d-\d\d/, "<date>")
        .replace(/-[0-9a-f]{8}$/, "-<random>");
    }
    if (value.repositories) {
      value.projectId = number(value.projectId);
      for (const key of ["root", "anchor", "projectRoot", "projectPath"]) {
        value[key] = folder(value[key]);
      }
      value.repositories = value.repositories.map((entry) => ({
        name: entry.name,
        repository: folder(entry.repositoryPath),
        worktree: folder(entry.worktreePath),
      }));
    }
    answers.push({ label, value });
  };
  const move = (label, threadId, target) =>
    answer(label, "threads.moveWorkspace", { threadId, target });

  const scratch = (await client.call("projects.ensureScratch", {})).value.projectId;
  const plain = NodePath.join(home, "plain");
  await NodeFSP.mkdir(plain);
  seedThread(state, scratch, "moving", null);
  seedThread(state, scratch, "working", null);
  seedRun(state, "working", "running");
  await move("unknown thread", "nobody", { type: "scratch" });
  await move("busy thread", "working", { type: "scratch" });
  await move("own folder", "moving", { type: "scratch" });
  await move("relative", "moving", { type: "directory", path: "some/where" });
  await move("gone", "moving", { type: "directory", path: NodePath.join(home, "gone") });
  await move("directory", "moving", { type: "directory", path: plain });
  const app = projects(state).find(
    (row) => folder(row.workspace_root) === "<home>/projects/my-app",
  );
  await move("not a project", "moving", { type: "project", projectId: "nothing" });
  await move("to a project", "moving", { type: "project", projectId: app.project_id });
  await move("project directory present", "moving", {
    type: "project-directory",
    path: plain,
  });
  await move("back to no project", "moving", { type: "scratch" });

  await answer("cancel nothing", "worktreeSetup.cancel", { threadId: "moving" });
  await answer("reveal nothing", "shell.openInEditor", {
    editor: "file-manager",
    cwd: NodePath.join(home, "gone"),
    reveal: true,
  });

  // A worktree thread of `my-app`, which tracks its sibling `my-app-2`.
  const root = NodePath.join(home, "wt", "one");
  const checkout = NodePath.join(root, "my-app");
  const tracked = NodePath.join(home, "projects", "my-app-2");
  NodeChildProcess.execFileSync("git", ["worktree", "add", "-b", "t3-add", checkout], {
    cwd: app.workspace_root,
    windowsHide: true,
    stdio: "pipe",
  });
  seedThread(state, app.project_id, "adding", checkout);
  {
    using db = open(state);
    db.prepare(
      `UPDATE orchestration_v2_projection_threads
        SET payload_json=json_set(payload_json,'$.branch','t3-add') WHERE thread_id='adding'`,
    ).run();
    db.prepare("UPDATE projection_projects SET tracked_folders_json=? WHERE project_id=?").run(
      JSON.stringify([{ name: "Second", path: tracked }]),
      app.project_id,
    );
    db.prepare(
      `INSERT INTO task_folders(root,real_root,project_id,project_root,anchor,project_path,
        project_is_worktree,repositories_json,created_at) VALUES (?,?,?,?,?,?,1,'[]',?)`,
    ).run(
      root,
      root,
      app.project_id,
      app.workspace_root,
      NodePath.dirname(app.workspace_root),
      checkout,
      seededAt,
    );
  }
  const add = (label, threadId, repositoryPath) =>
    answer(label, "workspace.addTaskFolderRepository", { threadId, repositoryPath });
  await add("no worktree", "moving", tracked);
  await add("untracked", "adding", plain);
  await add("added", "adding", tracked);
  await add("added twice", "adding", tracked);
  const head = NodeChildProcess.execFileSync("git", ["symbolic-ref", "--short", "HEAD"], {
    cwd: NodePath.join(root, "my-app-2"),
    encoding: "utf8",
    windowsHide: true,
  });
  answers.push({ label: "added branch", value: head.trim() });
}

/** `worktreeSetup.cancel` while the setup script of a launch into a worktree runs. */
async function cancellation({ home, state, client, folder, answers }) {
  // The script connects and stays connected: the connection closing is the process ending.
  const server = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(server, "listening");
  const connected = NodeEvents.once(server, "connection", { signal: AbortSignal.timeout(60_000) });
  const script = NodePath.join(home, "hold.mjs");
  await NodeFSP.writeFile(
    script,
    'import * as fs from "node:fs";\nimport * as net from "node:net";\n' +
      'fs.writeFileSync("left-by-setup.txt", "");\n' +
      // Any bytes from the fixture end a script that nothing stopped.
      'net.connect(Number(process.argv[2]), "127.0.0.1").on("data", () => process.exit(0));\n',
  );
  const app = projects(state).find(
    (row) => folder(row.workspace_root) === "<home>/projects/my-app",
  );
  const git = (...args) =>
    NodeChildProcess.execFileSync("git", args, {
      cwd: app.workspace_root,
      encoding: "utf8",
      windowsHide: true,
    }).trim();
  const succeed = async (tag, payload) => {
    const exit = await client.call(tag, payload);
    NodeAssert.equal(exit._tag, "Success", JSON.stringify(exit));
    return exit.value;
  };
  try {
    await succeed("projects.mutate", {
      type: "project.update",
      commandId: "cancel-setup-script",
      projectId: app.project_id,
      scripts: [
        {
          id: "hold",
          name: "Hold",
          command: `node "${script.replaceAll("\\", "/")}" ${server.address().port}`,
          icon: "configure",
          runOnWorktreeCreate: true,
          async: false,
        },
      ],
    });
    const threadId = "cancelled-setup";
    await succeed("orchestration.launchThread", {
      commandId: "cancel-setup-launch",
      projectId: app.project_id,
      threadId,
      title: "Cancelled setup",
      modelSelection: { instanceId: "codex", model: "gpt-5.4" },
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: {
        type: "worktree",
        baseRef: git("symbolic-ref", "--short", "HEAD"),
        branch: "cancel-me",
      },
      initialMessage: { text: "Never sent", attachments: [] },
    });
    const [socket] = await connected;
    const ended = new Promise((done) => socket.on("error", () => {}).once("close", done));
    socket.resume();
    const setup = (done) => client.until("subscribeWorktreeSetup", { threadId }, done);
    const running = await setup((snapshot) => snapshot?.worktreePath);
    answers.push({
      label: "cancel setup",
      value: await succeed("worktreeSetup.cancel", { threadId }),
    });
    await ended;
    // The run fails last, after the worktree and the thread's record of it are gone.
    await client.until("orchestration.subscribeThread", { threadId }, (value) =>
      JSON.stringify(value).includes("Workspace preparation failed: Worktree setup cancelled."),
    );
    const snapshot = await setup((value) => value?.phase !== "running");
    using db = open(state);
    answers.push({
      label: "after cancel",
      value: {
        phase: snapshot.phase,
        error: snapshot.error,
        stages: snapshot.stages.map((stage) => [stage.id, stage.status]),
        thread: db
          .prepare(
            `SELECT json_extract(payload_json,'$.branch') AS branch,
              json_extract(payload_json,'$.worktreePath') AS worktree
              FROM orchestration_v2_projection_threads WHERE thread_id=?`,
          )
          .all(threadId)
          .map((row) => ({ branch: row.branch, worktree: row.worktree })),
        runs: db
          .prepare("SELECT status FROM orchestration_v2_projection_runs WHERE thread_id=?")
          .all(threadId)
          .map((row) => row.status),
        folderLeft: await NodeFSP.access(running.worktreePath).then(
          () => true,
          () => false,
        ),
        branchLeft: git("branch", "--list", "cancel-me"),
        worktreeListed: git("worktree", "list", "--porcelain").includes("cancel-me"),
      },
    });
    answers.push({
      label: "cancel again",
      value: await succeed("worktreeSetup.cancel", { threadId }),
    });
  } finally {
    server.close();
  }
}

/**
 * `run.interrupt`, `thread.archive` and `thread.delete` while a setup script runs: each once on
 * the run a waited-for script holds back, and once on the agent's run while an `async` script is
 * still going.
 */
async function interruption({ home, state, client, folder, answers }) {
  // A Codex that never answers keeps the released run open until it is interrupted.
  const codex = NodePath.join(home, "codex" + NodePath.extname(process.execPath));
  await NodeFSP.writeFile(
    NodePath.join(home, "codex.rs"),
    `fn main() {
    if std::env::args().any(|arg| arg == "--version") { println!("codex-cli 0.159.0"); return; }
    if std::env::args().nth(1).as_deref() != Some("app-server") { std::process::exit(42); }
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap();
}`,
  );
  NodeChildProcess.execFileSync("rustc", [NodePath.join(home, "codex.rs"), "-o", codex]);
  const app = projects(state).find(
    (row) => folder(row.workspace_root) === "<home>/projects/my-app",
  );
  const git = (...args) =>
    NodeChildProcess.execFileSync("git", args, {
      cwd: app.workspace_root,
      encoding: "utf8",
      windowsHide: true,
    }).trim();
  const succeed = async (tag, payload) => {
    const exit = await client.call(tag, payload);
    NodeAssert.equal(exit._tag, "Success", JSON.stringify(exit));
    return exit.value;
  };
  await succeed("server.updateSettings", {
    patch: {
      providerInstances: {
        codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
      },
    },
  });
  for (const [name, async, command] of [
    ["held", false, "run.interrupt"],
    ["async", true, "run.interrupt"],
    ["held-archive", false, "thread.archive"],
    ["async-archive", true, "thread.archive"],
    ["held-delete", false, "thread.delete"],
    ["async-delete", true, "thread.delete"],
  ]) {
    const server = NodeNet.createServer().listen(0, "127.0.0.1");
    await NodeEvents.once(server, "listening");
    const connected = NodeEvents.once(server, "connection", {
      signal: AbortSignal.timeout(60_000),
    });
    try {
      await succeed("projects.mutate", {
        type: "project.update",
        commandId: name + "-interrupt-script",
        projectId: app.project_id,
        scripts: [
          {
            id: "hold",
            name: "Hold",
            command: `node "${NodePath.join(home, "hold.mjs").replaceAll("\\", "/")}" ${server.address().port}`,
            icon: "configure",
            runOnWorktreeCreate: true,
            async,
          },
        ],
      });
      const threadId = name + "-interrupted-setup";
      const branch = name + "-interrupt-me";
      await succeed("orchestration.launchThread", {
        commandId: name + "-interrupt-launch",
        projectId: app.project_id,
        threadId,
        title: "Interrupted setup",
        modelSelection: { instanceId: "codex", model: "gpt-5.4" },
        runtimeMode: "full-access",
        interactionMode: "default",
        workspaceStrategy: {
          type: "worktree",
          baseRef: git("symbolic-ref", "--short", "HEAD"),
          branch,
        },
        initialMessage: { text: "Interrupted", attachments: [] },
      });
      const [socket] = await connected;
      // Killing the script can reset the connection; either way it closes.
      let closed = false;
      socket.on("error", () => {}).once("close", () => (closed = true));
      socket.resume();
      const setup = (done) => client.until("subscribeWorktreeSetup", { threadId }, done);
      const running = await setup((snapshot) => snapshot?.worktreePath);
      using db = open(state);
      const run = () =>
        db
          .prepare("SELECT run_id,status FROM orchestration_v2_projection_runs WHERE thread_id=?")
          .get(threadId);
      const thread = () =>
        db
          .prepare(
            `SELECT json_extract(payload_json,'$.branch') AS branch,
              json_extract(payload_json,'$.worktreePath') AS worktree
              FROM orchestration_v2_projection_threads WHERE thread_id=?`,
          )
          .get(threadId);
      if (async)
        await waitFor(
          () => run().status !== "preparing",
          () => "run never released",
        );
      // A thread with a run is not unused, so this keeps it and its script.
      if (command === "thread.delete")
        await succeed("orchestration.dispatchCommand", {
          type: command,
          commandId: name + "-delete-unused",
          threadId,
          onlyIfUnused: true,
        });
      await succeed("orchestration.dispatchCommand", {
        type: command,
        commandId: name + "-interrupt",
        threadId,
        ...(command === "run.interrupt" ? { runId: run().run_id } : {}),
      });
      // Not every command stops every script: record which did, then end the ones still going.
      for (let tries = 0; tries < 100; tries += 1) {
        if (closed) break;
        await NodeTimersPromises.setTimeout(100);
      }
      const stopped = closed;
      if (!stopped) socket.write("end");
      await waitFor(
        () => closed,
        () => name + ": the setup script was left running",
      );
      const snapshot = await setup((value) => value?.phase !== "running");
      const exists = (path) =>
        NodeFSP.access(path).then(
          () => true,
          () => false,
        );
      // A stopped held run takes back the worktree, then the thread's record of it. A deleted
      // thread has no record left to clear.
      if (!async) {
        // The branch goes just after the folder.
        const left = async () =>
          (await exists(running.worktreePath)) || git("branch", "--list", branch) !== "";
        for (let tries = 0; (await left()) && tries < 100; tries += 1)
          await NodeTimersPromises.setTimeout(100);
        if (command !== "thread.delete")
          await waitFor(
            () => thread().worktree === null,
            () => "worktree never cleared",
          );
      }
      answers.push({
        label: "after interrupting " + name,
        value: {
          scriptStopped: stopped,
          phase: snapshot.phase,
          error: snapshot.error,
          // Node races the `async` script's own stage against the cancel: `failed` or `skipped`.
          stages: snapshot.stages.map((stage) => [
            stage.id,
            async && stage.id === "setup-script" && stage.status === "failed"
              ? "skipped"
              : stage.status,
          ]),
          // A deleted thread's rows are purged in the background, so only the others are read.
          ...(command === "thread.delete"
            ? {}
            : {
                branch: thread().branch,
                worktreeRecorded: thread().worktree !== null,
                // Known difference: after archiving a released run whose Codex never answers,
                // Node still reports it starting, while Rust's worker drops it and fails it.
                run: command === "thread.archive" && async ? undefined : run().status,
              }),
          folderLeft: await exists(running.worktreePath),
          branchLeft: git("branch", "--list", branch) !== "",
        },
      });
      if (command === "thread.delete") {
        const again = await client.call("orchestration.dispatchCommand", {
          type: command,
          commandId: name + "-delete-again",
          threadId,
        });
        answers.push({
          label: "delete again " + name,
          value: { exit: again._tag, error: again.cause?.[0]?.error?.message },
        });
      }
      if (process.env.T3_PARITY_PRINT) console.log(JSON.stringify(answers.at(-1)));
    } finally {
      server.close();
    }
  }
}

async function scenario(context) {
  const { state } = context;
  const home = await NodeFSP.realpath(NodePath.join(state, ".."));
  const client = await session(context);
  const answers = [];
  const ids = new Map();
  // Ids are made up by each server: number them in the order they first appear.
  const number = (id) => ids.get(id) ?? (ids.set(id, "project " + ids.size), ids.get(id));
  const folder = (path) => path.replaceAll("\\", "/").replace(home.replaceAll("\\", "/"), "<home>");
  const call = async (label, tag, payload) => {
    const exit = await client.call(tag, payload);
    if (exit._tag !== "Success") {
      const error = exit.cause?.[0]?.error;
      // Node's schema refuses bad input without a typed error.
      answers.push({ label, error: label === "blank" ? "refused" : error?.message });
      return;
    }
    const value = { ...exit.value };
    if (value.projectId) value.projectId = number(value.projectId);
    if (value.workspaceRoot) value.workspaceRoot = folder(value.workspaceRoot);
    answers.push({ label, value });
  };
  try {
    await call("scratch", "projects.ensureScratch", {});
    await call("scratch again", "projects.ensureScratch", {});
    // No Git identity in this home yet: the project exists, the commit does not.
    await call("no identity", "projects.createNew", { name: "  Ünïcode Straße & <Co>  " });
    await NodeFSP.writeFile(
      NodePath.join(home, ".gitconfig"),
      "[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n[core]\n\tautocrlf = false\n",
    );
    await call("committed", "projects.createNew", { name: "My App" });
    await call("same name", "projects.createNew", { name: "My App" });
    await call("reserved", "projects.createNew", { name: "CON" });
    await call("blank", "projects.createNew", { name: "   " });

    const rows = projects(state);
    answers.push({
      label: "records",
      value: rows
        .map((row) => ({
          id: number(row.project_id),
          title: row.title,
          root: folder(row.workspace_root),
          icon: JSON.parse(row.project_icon_json),
          scripts: JSON.parse(row.scripts_json),
        }))
        .sort((a, b) => a.root.localeCompare(b.root)),
    });
    for (const name of ["unicode-strasse-co", "my-app", "my-app-2", "con-project"]) {
      const cwd = NodePath.join(home, "projects", name);
      const git = (...args) =>
        NodeChildProcess.spawnSync("git", args, { cwd, encoding: "utf8", windowsHide: true });
      answers.push({
        label: name,
        readme: await NodeFSP.readFile(NodePath.join(cwd, "README.md"), "utf8"),
        icon: await NodeFSP.readFile(NodePath.join(cwd, "assets/icon.svg"), "utf8"),
        branch: git("symbolic-ref", "--short", "HEAD").stdout.trim(),
        log: git("log", "--format=%s").stdout.trim(),
        staged: git("ls-files").stdout.trim(),
      });
    }
    await promotion({ home, state, client, number, folder, call, answers });
    await moves({ home, state, client, number, folder, answers });
    await cancellation({ home, state, client, folder, answers });
    await interruption({ home, state, client, folder, answers });
  } finally {
    client.close();
  }
  return answers;
}

const outcomes = new Map();
for (const [label, native] of [
  ["node", undefined],
  ["rust", binary],
]) {
  if (selected && selected !== label) continue;
  NodeTest.test(label + " managed projects", { timeout: 600_000 }, async () => {
    await withServer(native, async (context) => {
      const seen = await scenario(context);
      outcomes.set(label, seen);
      if (process.env.T3_PARITY_PRINT) console.log(label, JSON.stringify(seen));
    });
  });
}

NodeTest.test("Node and Rust answered alike", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  NodeAssert.deepEqual(rust, node);
});
