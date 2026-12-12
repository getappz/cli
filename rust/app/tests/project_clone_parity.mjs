// Paired Node/Rust cases for `projectClone.*` and `subscribeProjectClones`, each in a
// disposable T3 home with a local repository as the remote. No provider runs.
//
//   node rust/app/tests/project_clone_parity.mjs <Rust binary> [node|rust]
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
  "Usage: node rust/app/tests/project_clone_parity.mjs <Rust binary> [node|rust]",
);
// T3_NODE_SOURCE points at a checkout with installed packages when this one has none.
const root =
  process.env.T3_NODE_SOURCE ?? NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const read = "orchestration:read";
const operate = "orchestration:operate";
const devCredential = "project-clone-parity-disposable-credential";

async function withServer(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-clone-"));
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
  let clones = [];
  socket.addEventListener("message", (event) => {
    const frame = JSON.parse(event.data);
    if (frame._tag === "Chunk") {
      socket.send(JSON.stringify({ _tag: "Ack", requestId: frame.requestId }));
      clones = frame.values.at(-1);
    }
    if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    if (frame._tag === "Exit") waiting.get(frame.requestId)?.(frame.exit);
  });
  let next = 0;
  return {
    close: () => socket.close(),
    clones: () => clones,
    watch: () =>
      socket.send(
        JSON.stringify({
          _tag: "Request",
          id: String(++next),
          tag: "subscribeProjectClones",
          headers: [],
          payload: {},
        }),
      ),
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

async function until(label, check) {
  const deadline = Date.now() + 60_000;
  for (;;) {
    const value = await check();
    if (value) return value;
    if (Date.now() >= deadline) throw new Error("Timed out waiting for " + label);
    await NodeTimersPromises.setTimeout(50);
  }
}

function rows(state) {
  using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000");
  return db
    .prepare(
      `SELECT project_id AS id,title,workspace_root AS root FROM projection_projects
        WHERE deleted_at IS NULL ORDER BY title`,
    )
    .all();
}

async function scenario(context) {
  const { state } = context;
  const home = await NodeFSP.realpath(NodePath.join(state, ".."));
  const forward = (text) => text.replaceAll("\\", "/");
  const tidy = (value) =>
    JSON.parse(
      JSON.stringify(value, (key, item) => {
        if (key === "sequence") return undefined;
        if (key.endsWith("At")) return item !== null;
        if (typeof item !== "string") return item;
        return forward(item)
          .replaceAll(forward(home), "<home>")
          .replace(/(127\.0\.0\.1):\d+/, "$1:<port>");
      }),
    );

  const origin = NodePath.join(home, "origin");
  await NodeFSP.mkdir(origin);
  const git = (...args) =>
    NodeChildProcess.execFileSync(
      "git",
      ["-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", ...args],
      { cwd: origin, windowsHide: true },
    );
  git("init", "-b", "main");
  await NodeFSP.writeFile(NodePath.join(origin, "a.txt"), "hello\n");
  git("add", "a.txt");
  git("commit", "-m", "first");

  // Accepts the request and never answers, so a clone from it stays running.
  const sockets = new Set();
  const silent = NodeNet.createServer((socket) => {
    sockets.add(socket);
    socket.on("error", () => {});
    socket.on("close", () => sockets.delete(socket));
  }).listen(0, "127.0.0.1");
  await NodeEvents.once(silent, "listening");
  const slow = `http://login:secret@127.0.0.1:${silent.address().port}/slow.git?token=secret`;

  const client = await session(context);
  const answers = [];
  const call = async (label, tag, payload) => {
    const exit = await client.call(tag, payload);
    if (exit._tag !== "Success") {
      const error = exit.cause?.[0]?.error;
      const text = error?.detail ?? error?.message;
      answers.push(tidy({ label, error: { tag: error?._tag, text } }));
      return;
    }
    answers.push(tidy({ label, value: exit.value ?? null }));
  };
  const start = (label, projectId, name, remoteUrl) =>
    call(label, "projectClone.start", {
      projectId,
      title: name,
      createdAt: "2026-01-01T00:00:00.000Z",
      remoteUrl,
      destinationPath: NodePath.join(home, "clones", name),
    });
  const entry = (id) => client.clones().find((clone) => clone.projectId === id);
  const reaches = async (label, id, phase) => {
    const clone = await until(label, () => (entry(id)?.phase === phase ? entry(id) : null));
    // Git decides how much progress it prints; only the end state is stable.
    const { stage: _, ...kept } = clone;
    answers.push(tidy({ label, clone: kept }));
  };
  const files = async (label, name) =>
    answers.push({
      label,
      files: await NodeFSP.readdir(NodePath.join(home, "clones", name)).then(
        (names) => names.sort(),
        (error) => error.code,
      ),
    });
  const remove = async (label, projectId) => {
    await call(label, "projects.mutate", {
      type: "project.delete",
      commandId: label,
      projectId,
    });
    // Only whether it was accepted: the reply is the project, which other fixtures cover.
    delete answers.at(-1).value;
    await until(label, () => !entry(projectId));
  };
  try {
    client.watch();
    await start("local", "clone-local", "local", origin);
    await reaches("local done", "clone-local", "done");
    await files("local files", "local");
    await start("occupied", "clone-occupied", "local", origin);

    await start("missing", "clone-missing", "missing", NodePath.join(home, "nowhere"));
    await reaches("missing failed", "clone-missing", "failed");
    await call("launch on failed clone", "orchestration.launchThread", {
      commandId: "launch-failed-clone",
      projectId: "clone-missing",
      title: "Refused",
      modelSelection: { instanceId: "codex", model: "gpt-5.4" },
      runtimeMode: "full-access",
      interactionMode: "default",
      workspaceStrategy: { type: "root" },
    });
    await call("retry missing", "projectClone.retry", { projectId: "clone-missing" });
    await reaches("missing failed again", "clone-missing", "failed");

    await start("slow", "clone-slow", "slow", slow);
    await reaches("slow running", "clone-slow", "running");
    await start("same project again", "clone-slow", "elsewhere", origin);
    await call("retry running", "projectClone.retry", { projectId: "clone-slow" });
    await call("cancel", "projectClone.cancel", { projectId: "clone-slow" });
    await reaches("slow cancelled", "clone-slow", "cancelled");
    await files("cancelled files", "slow");
    await call("cancel again", "projectClone.cancel", { projectId: "clone-slow" });
    await call("retry unknown", "projectClone.retry", { projectId: "clone-none" });
    await call("cancel unknown", "projectClone.cancel", { projectId: "clone-none" });

    await call("retry cancelled", "projectClone.retry", { projectId: "clone-slow" });
    await reaches("slow running again", "clone-slow", "running");
    await remove("delete while cloning", "clone-slow");
    await files("deleted files", "slow");
    await remove("delete failed clone", "clone-missing");
    answers.push(tidy({ label: "projects", value: rows(state) }));
  } finally {
    client.close();
    for (const socket of sockets) socket.destroy();
    silent.close();
  }
  return answers;
}

const outcomes = new Map();
for (const [label, native] of [
  ["node", undefined],
  ["rust", binary],
]) {
  if (selected && selected !== label) continue;
  NodeTest.test(label + " project clones", { timeout: 600_000 }, async () => {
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
