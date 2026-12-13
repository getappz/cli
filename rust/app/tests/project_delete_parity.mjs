// Paired Node/Rust cases for `project.delete` over a disposable project: what it refuses, what it
// takes with it (threads, their files, preview tabs and terminals, the project's settings) and
// what it leaves on disk. The only provider is a fixture Codex. Needs rustc.
//
//   node rust/app/tests/project_delete_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTest from "node:test";

import { signIn, withParent } from "./fixtures/paired_parent.mjs";
import { buildFixtureCodex, waitFor } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node project_delete_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.realpath(
  await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-project-delete-")),
);
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();
NodeTest.after(() =>
  NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }),
);

const git = (cwd, ...args) =>
  NodeChildProcess.execFileSync(
    "git",
    ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", ...args],
    { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] },
  ).trim();
const exists = (path) =>
  NodeFSP.stat(path).then(
    () => true,
    () => false,
  );

async function cases({ db, server }) {
  const { home } = server;
  const seen = {};
  const shown = (text) =>
    text
      .replaceAll("\\\\", "/")
      .replaceAll("\\", "/")
      .replaceAll(home.replaceAll("\\", "/"), "<home>");
  const call = await signIn(server, ["preview:operate", "settings:write"]);
  const answer = async (tag, payload, pick = () => "ok") => {
    const exit = await call(tag, payload);
    if (exit._tag === "Success") return pick(exit.value);
    const error = exit.cause?.[0]?.error;
    if (!error) return { defect: true };
    const { cause: _, commandId: __, detail: ___, ...rest } = error;
    return { error: JSON.parse(shown(JSON.stringify(rest))) };
  };
  const command = (type, commandId, fields) =>
    answer("orchestration.dispatchCommand", { type, commandId, ...fields });
  const mutate = (type, commandId, fields) =>
    answer("projects.mutate", { type, commandId, ...fields }, (project) => ({
      id: project.id,
      deleted: project.deletedAt != null,
    }));
  // Setup that failed alike on both servers would leave the delete nothing to clean up.
  const succeeds = async (answered, expected = "ok") => {
    const value = await answered;
    NodeAssert.deepEqual(value, expected);
    return value;
  };
  const overrides = async () =>
    JSON.parse(await NodeFSP.readFile(NodePath.join(server.state, "settings.json"), "utf8"))
      .projectSettingsOverrides ?? {};
  // The settings it started with override a project that does not exist.
  seen.swept = await succeeds(overrides(), {});
  const other = NodePath.join(home, "other");
  const tree = NodePath.join(home, "trees", "other", "three");
  await NodeFSP.mkdir(other);
  git(other, "init", "-q", "-b", "main");
  git(other, "commit", "-q", "--allow-empty", "-m", "base");
  git(other, "worktree", "add", "-q", "-b", "three", tree);
  seen.create = await succeeds(
    answer("projects.mutate", {
      type: "project.create",
      commandId: "create-other",
      projectId: "other",
      title: "Other",
      workspaceRoot: other,
    }),
  );
  seen.duplicate = await mutate("project.create", "create-again", {
    projectId: "again",
    title: "Again",
    workspaceRoot: other,
  });
  // Set once the project exists: a server drops the overrides of unknown projects as it starts.
  seen.override = await succeeds(
    answer("server.updateSettings", {
      patch: { projectSettingsOverrides: { other: { enableAgentBrowserAccess: false } } },
    }),
  );
  const { project_id: firstProject } = db
    .prepare("SELECT project_id FROM projection_projects WHERE project_id<>'other'")
    .get();

  const runsOf = (thread) =>
    db
      .prepare(
        "SELECT status FROM orchestration_v2_projection_runs WHERE thread_id=? ORDER BY ordinal",
      )
      .all(thread)
      .map(({ status }) => status);
  const settled = (thread) =>
    waitFor(
      () => {
        const runs = runsOf(thread);
        return runs.length > 0 &&
          !runs.some((status) => /queued|preparing|starting|running/.test(status))
          ? runs
          : undefined;
      },
      () => thread + " did not settle: " + JSON.stringify(runsOf(thread)),
    );
  const launch = async (threadId, projectId, workspaceStrategy = { type: "root" }) => {
    NodeAssert.equal(
      await answer("orchestration.launchThread", {
        commandId: "launch-" + threadId,
        projectId,
        threadId,
        title: threadId,
        modelSelection: { instanceId: "codex", model: "gpt-5.4" },
        runtimeMode: "auto-accept-edits",
        interactionMode: "default",
        workspaceStrategy,
      }),
      "ok",
    );
    await waitFor(
      () =>
        db
          .prepare("SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?")
          .get(threadId),
      () => threadId + " was not created",
    );
  };
  await launch("one", "other");
  await launch("two", "other");
  await launch("three", "other", {
    type: "existing_worktree",
    worktreePath: tree,
    branch: "three",
  });
  await launch("kept", firstProject);

  const upload = async ({ bytes, ...metadata }) => {
    metadata.sizeBytes = bytes.length;
    const issued = await answer("attachments.createUploadUrl", metadata, (value) => value);
    const response = await fetch(server.origin + issued.relativeUrl, {
      method: "POST",
      body: bytes,
      signal: AbortSignal.timeout(10_000),
    });
    NodeAssert.equal(response.status, 204);
    return { ...metadata, id: issued.attachmentId };
  };
  for (const thread of ["one", "kept"]) {
    const attachments = [
      await upload({
        type: "file",
        name: "notes.txt",
        mimeType: "text/plain",
        bytes: Buffer.from("abc"),
      }),
    ];
    seen[thread + " attached"] = await succeeds(
      command("message.dispatch", "files-" + thread, {
        threadId: thread,
        messageId: "files-" + thread,
        text: "Go [answer]",
        attachments,
        createdBy: "user",
        creationSource: "web",
        dispatchMode: { type: "start_immediately" },
      }),
    );
    await settled(thread);
    seen[thread + " tab"] = await succeeds(answer("preview.open", { threadId: thread }));
  }
  // A fork shows its source's files, and goes with it.
  seen.fork = await succeeds(
    command("thread.fork", "fork-one", {
      sourceThreadId: "one",
      targetThreadId: "one-side",
      sideChat: true,
      sourcePoint: { type: "latest_stable" },
      createdBy: "user",
      creationSource: "web",
    }),
  );
  const terminals = { one: other, two: other, three: tree };
  for (const [threadId, cwd] of Object.entries(terminals)) {
    // A shell that failed to start still opens, in the error state.
    seen["terminal " + threadId] = await succeeds(
      answer(
        "terminal.open",
        { threadId, terminalId: "term-1", cwd },
        (snapshot) => snapshot.status,
      ),
      "running",
    );
  }
  // Archived threads are the project's too.
  seen.archive = await succeeds(command("thread.archive", "archive-two", { threadId: "two" }));

  const storedFiles = async () => {
    const names = await NodeFSP.readdir(NodePath.join(server.state, "attachments"));
    return names.filter((name) => !name.startsWith("pending-"));
  };
  const filesOf = async (thread) =>
    (await storedFiles()).filter((name) => name.startsWith(thread + "-")).length;
  const tabs = (thread) =>
    answer("preview.list", { threadId: thread }, (value) => value.sessions.length);
  const deleted = (thread) =>
    db
      .prepare("SELECT deleted_at FROM orchestration_v2_projection_threads WHERE thread_id=?")
      .get(thread)?.deleted_at != null;
  const family = ["one", "one-side", "two", "three", "kept"];
  seen.before = {
    files: [await filesOf("one"), await filesOf("kept")],
    tabs: [await tabs("one"), await tabs("kept")],
    overrides: await overrides(),
  };

  seen.notEmpty = await mutate("project.delete", "delete-full", { projectId: "other" });
  seen.keptAll = family.map(deleted);
  seen.unknown = await mutate("project.delete", "delete-unknown", {
    projectId: "nope",
    force: true,
  });
  const forced = { projectId: "other", force: true };
  seen.forced = await mutate("project.delete", "delete-force", forced);
  seen.replay = await mutate("project.delete", "delete-force", forced);
  seen.again = await mutate("project.delete", "delete-again", forced);
  seen.gone = family.map(deleted);

  // Node cleans up after answering.
  await waitFor(
    async () => (await filesOf("one")) === 0 && (await tabs("one")) === 0,
    () => "The deleted project kept its files or preview tabs",
  );
  for (const threadId of Object.keys(terminals)) {
    seen["written " + threadId] = await waitFor(
      async () => {
        const write = await answer("terminal.write", {
          threadId,
          terminalId: "term-1",
          data: "x",
        });
        return write === "ok" ? undefined : write;
      },
      () => threadId + "'s terminal stayed open",
    );
  }
  seen.after = {
    files: [await filesOf("one"), await filesOf("kept")],
    tabs: [await tabs("one"), await tabs("kept")],
    overrides: await overrides(),
    // Deleting a project leaves its folder, its worktrees and their branches alone.
    folders: [await exists(other), await exists(NodePath.join(tree, ".git"))],
    branches: git(other, "branch", "--format=%(refname:short)"),
  };
  const all = (sql, id) => db.prepare(sql).all(id).map(Object.values).map(String).sort();
  // The effect rows and how often an event is stored depend on when the purge runs.
  seen.threadEvents = Object.fromEntries(
    family.map((thread) => [
      thread,
      all(
        `SELECT DISTINCT event_type FROM orchestration_events
          WHERE stream_id=? AND command_id LIKE 'delete-%'`,
        thread,
      ),
    ]),
  );
  seen.projectEvents = all(
    `SELECT event_type FROM orchestration_events
      WHERE stream_id=? AND aggregate_kind='project'`,
    "other",
  );
  return seen;
}

for (const [label, native] of [
  ["node", undefined],
  ["rust", binary],
]) {
  if (selected && selected !== label) continue;
  NodeTest.test(label + " project delete", { timeout: 600_000 }, async () => {
    const settings = (home) => ({
      worktreesDirectory: NodePath.join(home, "trees"),
      projectSettingsOverrides: { forgotten: { defaultAutoPull: true } },
      providerInstances: {
        codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
      },
    });
    await withParent(native, { scratch, settings }, async (context) => {
      const seen = await cases(context);
      outcomes.set(label, seen);
      if (process.env.T3_PARITY_PRINT) console.log(label, JSON.stringify(seen, null, 1));
    });
  });
}

NodeTest.test("Node and Rust agree", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  NodeAssert.deepEqual(rust, node);
});
