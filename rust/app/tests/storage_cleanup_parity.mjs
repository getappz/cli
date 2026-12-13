// Paired Node/Rust cases for storage cleanup's worktree removal, over disposable repositories
// and worktrees. No provider runs.
//
//   node rust/app/tests/storage_cleanup_parity.mjs <Rust binary> [node|rust]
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

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(
  binary,
  "Usage: node rust/app/tests/storage_cleanup_parity.mjs <Rust binary> [node|rust]",
);
// T3_NODE_SOURCE points at a checkout with installed packages when this one has none.
const root =
  process.env.T3_NODE_SOURCE ?? NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const scopes = ["orchestration:read", "orchestration:operate", "settings:write"];
const devCredential = "storage-cleanup-parity-disposable-credential";
// Both servers see the same folders at the same paths, built afresh for each.
const workspace = NodePath.join(
  await NodeFSP.realpath(NodeOS.tmpdir()),
  "t3-cleanup-parity-" + process.pid,
);
const at = (...names) => NodePath.join(workspace, ...names);
const project = at("project");
const git = (cwd, ...args) =>
  NodeChildProcess.execFileSync(
    "git",
    ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", ...args],
    { cwd, encoding: "utf8" },
  ).trim();
// One worktree per case; "outside" sits outside the managed folder.
const trees = {
  clean: at("trees", "project", "clean"),
  dirty: at("trees", "project", "dirty"),
  ahead: at("trees", "project", "ahead"),
  moved: at("trees", "project", "moved"),
  open: at("trees", "project", "open"),
  outside: at("elsewhere", "outside"),
};

async function seedWorkspace() {
  await NodeFSP.rm(workspace, { recursive: true, force: true });
  await NodeFSP.mkdir(project, { recursive: true });
  git(project, "init", "-q", "-b", "main");
  git(project, "commit", "-q", "--allow-empty", "-m", "a");
  for (const [name, path] of Object.entries(trees)) {
    git(project, "worktree", "add", "-q", "-b", name, path);
  }
}

async function withServer(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-cleanup-"));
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
    RUST_ANYTHING_FALLBACK_LOG: NodePath.join(home, "fallback.log"),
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
          throw new Error(`Fixture server exited (${code ?? signal})\n${output}`);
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
          throw new Error("Fixture server did not start\n" + output, { cause: error });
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
              ["pair", "--base-dir", home, ...scopes.flatMap((scope) => ["--scope", scope])],
              { cwd: root, env, encoding: "utf8", timeout: 30_000, windowsHide: true },
            )
              .match(/^Token: (.+)$/m)[1]
              .trim()
          : devCredential,
      }),
    });
    NodeAssert.equal(browser.status, 200, await browser.text());
    await run({
      home: await NodeFSP.realpath(home),
      state: NodePath.join(home, "userdata"),
      origin,
      request,
      cookie: browser.headers.getSetCookie()[0].split(";", 1)[0],
    });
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
  socket.addEventListener("message", (event) => {
    const frame = JSON.parse(event.data);
    if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    if (frame._tag === "Exit") waiting.get(frame.requestId)?.(frame.exit);
  });
  let next = 0;
  return {
    close: () => socket.close(),
    call: (tag, payload) => {
      const id = String(++next);
      const exit = new Promise((resolve, reject) => {
        waiting.set(id, resolve);
        void NodeTimersPromises.setTimeout(600_000, undefined, { ref: false }).then(() =>
          reject(new Error(tag + " did not answer")),
        );
      });
      socket.send(JSON.stringify({ _tag: "Request", id, tag, headers: [], payload }));
      return exit;
    },
  };
}

/** A success value, or the typed error without its server-specific cause. */
function outcome(exit) {
  if (exit._tag === "Success") return { value: exit.value };
  const error = exit.cause?.[0]?.error;
  if (!error) return { defect: true };
  const { cause: _cause, ...rest } = error;
  return { error: rest };
}

const model = { instanceId: "codex", model: "gpt-5.4" };
const exists = (path) =>
  NodeFSP.stat(path).then(
    () => true,
    () => false,
  );

const outcomes = new Map();
for (const [label, native] of [
  ["node", undefined],
  ["rust", binary],
]) {
  if (selected && selected !== label) continue;
  NodeTest.test(label + " worktree cleanup", { timeout: 600_000 }, async () => {
    await seedWorkspace();
    await withServer(native, async (context) => {
      const rpc = await session(context);
      const success = async (tag, payload) => {
        const answer = outcome(await rpc.call(tag, payload));
        NodeAssert.ok("value" in answer, tag + " " + JSON.stringify(answer));
        return answer.value;
      };
      try {
        await success("server.updateSettings", {
          patch: { worktreesDirectory: at("trees") },
        });
        await success("projects.mutate", {
          commandId: "project",
          type: "project.create",
          projectId: "p1",
          title: "Cleanup",
          workspaceRoot: project,
        });
        for (const [name, path] of Object.entries(trees)) {
          await success("orchestration.launchThread", {
            commandId: "launch-" + name,
            projectId: "p1",
            threadId: "thread-" + name,
            title: name,
            modelSelection: model,
            runtimeMode: "full-access",
            interactionMode: "default",
            workspaceStrategy: { type: "existing_worktree", worktreePath: path, branch: name },
          });
          // Only a finished (here: archived) thread's unchanged worktree may go.
          if (name !== "open") {
            await success("orchestration.dispatchCommand", {
              type: "thread.archive",
              commandId: "archive-" + name,
              threadId: "thread-" + name,
            });
          }
        }
        await NodeFSP.writeFile(NodePath.join(trees.dirty, "notes"), "x");
        git(trees.ahead, "commit", "-q", "--allow-empty", "-m", "b");
        git(trees.moved, "checkout", "-q", "-b", "renamed");
        await success("server.updateSettings", {
          patch: { storageCleanup: { worktreeUnchanged: true } },
        });
        // The rule change starts a sweep too, at once in Node and within 5s in Rust. Two sweeps
        // follow the moved branch and remove its worktree whichever way that fell, so only the
        // kept entries of the third are sure to match.
        await success("server.runStorageCleanup", {});
        await success("server.runStorageCleanup", {});
        const report = await success("server.runStorageCleanup", {});
        const seen = { left: {}, reasons: {} };
        for (const [name, path] of Object.entries(trees)) seen.left[name] = await exists(path);
        // Alike is not enough: both servers removing too much must fail.
        NodeAssert.deepEqual(seen.left, {
          clean: false,
          dirty: true,
          ahead: true,
          moved: false,
          open: true,
          outside: true,
        });
        for (const entry of report.entries) {
          if (entry.kind === "worktree" && entry.threadId !== null) {
            seen.reasons[entry.threadId] = [entry.outcome, entry.reason];
          }
        }
        using db = new NodeSqlite.DatabaseSync(NodePath.join(context.state, "statev2.sqlite"), {
          readOnly: true,
        });
        seen.movedBranch = db
          .prepare(
            `SELECT json_extract(payload_json, '$.branch') AS branch
               FROM orchestration_v2_projection_threads WHERE thread_id = 'thread-moved'`,
          )
          .get().branch;
        seen.branches = git(project, "branch", "--format=%(refname:short)");
        outcomes.set(label, seen);
        if (process.env.T3_PARITY_PRINT) console.log(label, JSON.stringify(seen));
      } finally {
        rpc.close();
      }
    });
  });
}

const repos = {
  core: at("core"),
  quiet: at("quiet"),
  subs: at("subs"),
  merges: at("merges"),
  library: at("library"),
  origin: at("origin.git"),
  composite: at("composite"),
};
const members = ["app", "api"].map((name) => ({ name, path: at("composite", name) }));
const allowFile = ["-c", "protocol.file.allow=always"];

async function seedRepository(path) {
  await NodeFSP.mkdir(path, { recursive: true });
  git(path, "init", "-q", "-b", "main");
  await NodeFSP.writeFile(NodePath.join(path, "tracked.txt"), "a\n");
  git(path, "add", "tracked.txt");
  git(path, "commit", "-q", "-m", "a");
}

async function commit(cwd, file) {
  await NodeFSP.writeFile(NodePath.join(cwd, file), file);
  git(cwd, "add", file);
  git(cwd, "commit", "-q", "-m", file);
}

// Project, what happens to the thread, and whether its folder survives the first rules
// (uncommitted changes are kept) and then "tracked-changes".
const worktreeCases = {
  "deleted-clean": ["core", "delete", false, false],
  "deleted-untracked": ["core", "delete", true, false],
  "deleted-modified": ["core", "delete", true, true],
  "deleted-ahead": ["core", "delete", false, false],
  "deleted-shared": ["core", "delete", true, true],
  locked: ["core", "archive", true, true],
  "locked-deleted": ["core", "delete", true, true],
  "project-off": ["quiet", "delete", true, true],
  "sub-empty": ["subs", "archive", false, false],
  "sub-clean": ["subs", "archive", false, false],
  "sub-unpushed": ["subs", "delete", true, true],
  // Git reports the submodule itself as modified, so even "tracked-changes" keeps it.
  "sub-untracked": ["subs", "delete", true, true],
  "sub-deinit": ["subs", "delete", true, false],
  "merged-open": ["merges", "open", true, true],
  "merged-squash": ["merges", "archive", true, true],
  "merged-done": ["merges", "archive", false, false],
};
const scratchCases = {
  "scratch-empty": ["delete", false, false],
  "scratch-modules": ["delete", false, false],
  "scratch-file": ["delete", true, false],
  "scratch-repository": ["delete", true, true],
  "scratch-archived": ["archive", true, true],
};
const taskCases = {
  "task-clean": ["delete", false, false],
  "task-ahead": ["delete", false, false],
  "task-untracked": ["delete", true, false],
  "task-beside": ["delete", true, true],
  "task-archived": ["archive", true, true],
};

async function seedRemovalCases() {
  await NodeFSP.rm(workspace, { recursive: true, force: true });
  for (const name of ["core", "quiet", "subs", "merges", "library"]) {
    await seedRepository(repos[name]);
  }
  git(repos.subs, ...allowFile, "submodule", "add", "-q", repos.library, "lib");
  git(repos.subs, "commit", "-q", "-m", "lib");
  await NodeFSP.mkdir(repos.origin);
  git(repos.origin, "init", "-q", "--bare", "-b", "main");
  git(repos.merges, "remote", "add", "origin", repos.origin);
  git(repos.merges, "push", "-q", "origin", "main");
  git(repos.merges, "remote", "set-head", "origin", "main");
  for (const member of members) await seedRepository(member.path);
  for (const [name, [repository]] of Object.entries(worktreeCases)) {
    git(repos[repository], "worktree", "add", "-q", "-b", name, at("trees", repository, name));
  }
}

/** What each folder holds by the time the rules are turned on. */
async function changeRemovalCases(folders) {
  const lib = (name) => NodePath.join(folders[name], "lib");
  const write = (...names) => NodeFSP.writeFile(NodePath.join(...names), "x");
  await write(folders["deleted-untracked"], "notes");
  await write(folders["deleted-modified"], "tracked.txt");
  await commit(folders["deleted-ahead"], "ahead");
  git(repos.core, "worktree", "lock", folders.locked);
  git(repos.core, "worktree", "lock", folders["locked-deleted"]);
  for (const name of ["sub-clean", "sub-unpushed", "sub-untracked", "sub-deinit"]) {
    git(folders[name], ...allowFile, "submodule", "update", "-q", "--init");
  }
  // The superproject looks clean; only the submodule's own branch holds the commit.
  git(lib("sub-unpushed"), "checkout", "-q", "-b", "local");
  await commit(lib("sub-unpushed"), "unpushed");
  git(lib("sub-unpushed"), "checkout", "-q", "--detach", "origin/main");
  await write(lib("sub-untracked"), "notes");
  git(folders["sub-deinit"], "submodule", "deinit", "-q", "-f", "lib");
  await write(lib("sub-deinit"), "notes");
  for (const name of ["merged-open", "merged-done", "merged-squash"]) {
    await commit(folders[name], name);
  }
  git(repos.merges, "merge", "-q", "--no-ff", "-m", "m", "merged-open");
  git(repos.merges, "merge", "-q", "--no-ff", "-m", "m", "merged-done");
  git(repos.merges, "merge", "-q", "--squash", "merged-squash");
  git(repos.merges, "commit", "-q", "-m", "squashed");
  git(repos.merges, "push", "-q", "origin", "main");
  await write(folders["scratch-file"], "notes");
  git(folders["scratch-repository"], "init", "-q");
  await NodeFSP.mkdir(NodePath.join(folders["scratch-modules"], "node_modules"));
  await write(folders["task-untracked/app"], "notes");
  await write(folders["task-beside"], "notes");
  await commit(folders["task-ahead/api"], "ahead");
}

async function removalRules(context, success) {
  for (const name of ["core", "quiet", "subs", "merges", "composite"]) {
    await success("projects.mutate", {
      commandId: "project-" + name,
      type: "project.create",
      projectId: name,
      title: name,
      workspaceRoot: repos[name],
      ...(name === "composite" ? { trackedFolders: members } : {}),
    });
  }
  const launch = (threadId, projectId, workspaceStrategy) =>
    success("orchestration.launchThread", {
      commandId: "launch-" + threadId,
      projectId,
      threadId,
      title: threadId,
      modelSelection: model,
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy,
    });
  const folders = {};
  for (const [name, [repository]] of Object.entries(worktreeCases)) {
    folders[name] = at("trees", repository, name);
    await launch(name, repository, {
      type: "existing_worktree",
      worktreePath: folders[name],
      branch: name,
    });
  }
  await launch("sharing", "core", {
    type: "existing_worktree",
    worktreePath: folders["deleted-shared"],
    branch: "deleted-shared",
  });
  for (const name of Object.keys(scratchCases)) {
    folders[name] = NodePath.join(context.home, "scratch", name);
    await NodeFSP.mkdir(folders[name], { recursive: true });
    await launch(name, "core", { type: "root" });
  }
  for (const name of Object.keys(taskCases)) {
    await launch(name, "composite", {
      type: "worktree",
      baseRef: "HEAD",
      branch: name,
      repositories: members.map(({ path }) => ({ path })),
    });
  }
  {
    using db = new NodeSqlite.DatabaseSync(NodePath.join(context.state, "statev2.sqlite"), {
      readOnly: true,
    });
    const prepared = db.prepare(
      `SELECT f.root, f.repositories_json FROM orchestration_v2_projection_threads t
         JOIN task_folders f ON f.root = json_extract(t.payload_json, '$.worktreePath')
        WHERE t.thread_id = ?`,
    );
    for (const name of Object.keys(taskCases)) {
      // Node answers the launch before the task folder is prepared.
      const deadline = Date.now() + 60_000;
      let record = prepared.get(name);
      for (; !record; record = prepared.get(name)) {
        NodeAssert.ok(Date.now() < deadline, name + " got no task folder");
        await NodeTimersPromises.setTimeout(100);
      }
      folders[name] = record.root;
      for (const checkout of JSON.parse(record.repositories_json)) {
        folders[name + "/" + NodePath.basename(checkout.repositoryPath)] = checkout.worktreePath;
      }
    }
  }
  // A scratch folder is no checkout, so it is recorded on an already launched thread. Node
  // prepares a launch after answering it, so this waits until the later launches are prepared.
  for (const name of Object.keys(scratchCases)) {
    await success("orchestration.dispatchCommand", {
      type: "thread.metadata.update",
      commandId: "folder-" + name,
      threadId: name,
      branch: null,
      worktreePath: folders[name],
    });
  }
  await changeRemovalCases(folders);
  const cases = [
    ...Object.entries(worktreeCases).map(([name, [, how, ...kept]]) => [name, how, kept]),
    ...Object.entries(scratchCases).map(([name, [how, ...kept]]) => [name, how, kept]),
    ...Object.entries(taskCases).map(([name, [how, ...kept]]) => [name, how, kept]),
  ];
  for (const [name, how] of cases) {
    if (how !== "archive") continue;
    await success("orchestration.dispatchCommand", {
      type: "thread.archive",
      commandId: "archive-" + name,
      threadId: name,
    });
  }
  {
    // Marked directly rather than by thread.delete, so both databases are marked alike.
    using db = new NodeSqlite.DatabaseSync(NodePath.join(context.state, "statev2.sqlite"), {
      timeout: 5000,
    });
    const remove = db.prepare(
      `UPDATE orchestration_v2_projection_threads
          SET deleted_at = ?1, payload_json = json_set(payload_json, '$.deletedAt', ?1)
        WHERE thread_id = ?2`,
    );
    for (const [name, how] of cases) {
      if (how === "delete") remove.run("2026-01-01T00:00:00.000Z", name);
    }
  }

  // Each server has its own home, so report paths are compared relative to it.
  const shown = (path) => {
    const inHome = NodePath.relative(context.home, NodePath.resolve(path));
    const relative = inHome.startsWith("..")
      ? NodePath.relative(workspace, NodePath.resolve(path))
      : NodePath.join("home", inHome);
    // Task folder names carry a hash and, from the Rust launch, a random suffix.
    return relative.replaceAll("\\", "/").replace(/-[0-9a-f]{16}(-[\w-]{6})?(?=\/|$)/, "");
  };
  const phase = async (patch, index) => {
    await success("server.updateSettings", { patch });
    await success("server.runStorageCleanup", {});
    const report = await success("server.runStorageCleanup", {});
    const expected = Object.fromEntries(cases.map(([name, , kept]) => [name, kept[index]]));
    const left = {};
    for (const name of Object.keys(expected)) left[name] = await exists(folders[name]);
    NodeAssert.deepEqual(
      left,
      expected,
      "phase " + index + " " + JSON.stringify(report.entries, null, 1),
    );
    for (const [name, path] of Object.entries(folders)) left[name] = await exists(path);
    const kept = report.entries
      .filter((entry) => entry.kind === "worktree" && entry.threadId !== null)
      .map((entry) => [entry.threadId, shown(entry.path), entry.outcome, entry.reason].join(" | "))
      .sort();
    return { left, kept };
  };
  const first = await phase(
    {
      projectSettingsOverrides: { quiet: { worktreeCleanup: { mode: "off" } } },
      storageCleanup: { worktreeUnchanged: true, worktreeOnDelete: true, worktreeOnMerge: true },
    },
    0,
  );
  const second = await phase({ storageCleanup: { worktreeKeepWhen: "tracked-changes" } }, 1);
  const branches = {};
  for (const name of ["core", "quiet", "subs", "merges", "composite/app", "composite/api"]) {
    branches[name] = git(at(...name.split("/")), "branch", "--format=%(refname:short)");
  }
  return { first, second, branches };
}

const removals = new Map();
for (const [label, native] of [
  ["node", undefined],
  ["rust", binary],
]) {
  if (selected && selected !== label) continue;
  NodeTest.test(label + " removal rules", { timeout: 1_800_000 }, async () => {
    await seedRemovalCases();
    await withServer(native, async (context) => {
      const rpc = await session(context);
      const success = async (tag, payload) => {
        const answer = outcome(await rpc.call(tag, payload));
        NodeAssert.ok("value" in answer, tag + " " + JSON.stringify(answer));
        return answer.value;
      };
      try {
        await success("server.updateSettings", { patch: { worktreesDirectory: at("trees") } });
        const seen = await removalRules(context, success);
        removals.set(label, seen);
        if (process.env.T3_PARITY_PRINT) console.log(label, JSON.stringify(seen, null, 1));
      } finally {
        rpc.close();
      }
    });
  });
}

NodeTest.after(() => NodeFSP.rm(workspace, { recursive: true, force: true }));

NodeTest.test("Node and Rust cleaned alike", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  NodeAssert.deepEqual(rust, node);
});

NodeTest.test("Node and Rust removed alike", { skip: selected !== undefined }, () => {
  const node = removals.get("node");
  const rust = removals.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  NodeAssert.deepEqual(rust, node);
});
