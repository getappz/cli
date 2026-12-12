// Paired Node/Rust cases for `workspace.scanFolders` and `workspace.taskFolder`, each in a
// disposable T3 home. No provider runs.
//
//   node rust/app/tests/workspace_folders_parity.mjs <Rust binary> [node|rust]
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
  "Usage: node rust/app/tests/workspace_folders_parity.mjs <Rust binary> [node|rust]",
);
// T3_NODE_SOURCE points at a checkout with installed packages when this one has none.
const root =
  process.env.T3_NODE_SOURCE ?? NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const read = "orchestration:read";
const operate = "filesystem:read";
const devCredential = "workspace-folders-parity-disposable-credential";

async function withServer(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-folders-"));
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
              ["pair", "--base-dir", home, "--scope", read, "--scope", operate],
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

async function scenario(context) {
  const { state } = context;
  const home = await NodeFSP.realpath(NodePath.join(state, ".."));
  const forward = (text) => text.replaceAll("\\", "/");
  const tidy = (value) =>
    JSON.parse(
      JSON.stringify(value, (_, item) =>
        typeof item === "string" ? forward(item).replaceAll(forward(home), "<home>") : item,
      ),
    );
  const at = (...parts) => NodePath.join(home, ...parts);
  const file = async (path, text) => {
    await NodeFSP.mkdir(NodePath.dirname(path), { recursive: true });
    await NodeFSP.writeFile(path, text);
  };
  const repository = (...parts) => file(at(...parts, ".git", "HEAD"), "ref: refs/heads/main\n");

  await repository("ws", "app");
  await repository("ws", "packages", "lib");
  await repository("ws", "packages", ".hidden");
  await repository("ws", "node_modules", "dependency");
  await repository("ws", ".private");
  await repository("ws", "vendored");
  await repository("ws", "deep", "er", "too-deep");
  await file(at("ws", "linked", ".git"), "gitdir: elsewhere\n");
  await file(at("ws", "plain", "readme.txt"), "text\n");
  await file(at("ws", ".gitmodules"), '[submodule "vendored"]\n\tpath = vendored\n\turl = x\n');
  await repository("outside");
  await file(
    at("ws", "team.code-workspace"),
    `{
      // Folders are listed before the ones found beside them.
      "folders": [
        { "path": "app", "name": "  Main app  " },
        { "path": "../outside" },
        { "path": "plain", "name": "" },
        { "path": "linked" },
        { "path": "missing" },
        { "path": "." },
        { "path": ".." },
        { "path": "" },
      ],
    }`,
  );
  await file(at("broken", "bad.code-workspace"), "{ nope");
  await repository("broken", "only");
  await file(at("loose.txt"), "text\n");

  // A task folder as a thread launch records it.
  {
    using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
    db.exec("PRAGMA busy_timeout=3000");
    await NodeFSP.mkdir(at("task", "app"), { recursive: true });
    db.prepare(
      `INSERT INTO task_folders (root,real_root,project_id,project_root,anchor,project_path,
        project_is_worktree,repositories_json,created_at) VALUES (?,?,?,?,?,?,?,?,?)`,
    ).run(
      at("task"),
      at("task"),
      "project-task",
      at("ws"),
      at("ws"),
      at("task", "app"),
      0,
      JSON.stringify([
        { repositoryPath: at("ws", "app"), worktreePath: at("task", "app"), name: "app" },
      ]),
      "2026-01-01T00:00:00.000Z",
    );
  }

  const client = await session(context);
  const answers = [];
  const call = async (label, tag, payload) => {
    const exit = await client.call(tag, payload);
    if (exit._tag !== "Success") {
      const error = exit.cause?.[0]?.error;
      answers.push(
        tidy({
          label,
          error: { tag: error?._tag, operation: error?.operation, text: error?.detail },
        }),
      );
      return;
    }
    answers.push(tidy({ label, value: exit.value }));
  };
  const scan = (label, workspaceRoot) => call(label, "workspace.scanFolders", { workspaceRoot });
  const task = (label, worktreePath) => call(label, "workspace.taskFolder", { worktreePath });
  try {
    await scan("tree", at("ws"));
    await scan("home relative, trailing separator", "~/ws/");
    await scan("unreadable workspace file", at("broken"));
    await scan("inside a repository", at("ws", "app"));
    await scan("missing", at("nowhere"));
    await scan("a file", at("loose.txt"));
    await task("task root", at("task"));
    await task("below the project, not there yet", at("task", "app", "src", "new.ts"));
    await task("beside the task folder", at("task-other"));
    await task("its project", at("ws"));
    await task("relative", "task/app");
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
  NodeTest.test(label + " workspace folders", { timeout: 600_000 }, async () => {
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
