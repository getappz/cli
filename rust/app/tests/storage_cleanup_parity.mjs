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
import * as NodeUtil from "node:util";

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
        void NodeTimersPromises.setTimeout(30_000, undefined, { ref: false }).then(() =>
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

NodeTest.after(() => NodeFSP.rm(workspace, { recursive: true, force: true }));

NodeTest.test("Node and Rust cleaned alike", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  NodeAssert.deepEqual(rust, node);
});
