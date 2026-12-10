// Paired Node/Rust cases for folder browsing and the workspace file list, search and write
// methods, over a disposable folder. No provider runs.
//
//   node rust/app/tests/workspace_files_parity.mjs <Rust binary> [node|rust]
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
  "Usage: node rust/app/tests/workspace_files_parity.mjs <Rust binary> [node|rust]",
);
// T3_NODE_SOURCE points at a checkout with installed packages when this one has none.
const root =
  process.env.T3_NODE_SOURCE ?? NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const scopes = [
  "orchestration:read",
  "orchestration:operate",
  "filesystem:read",
  "filesystem:write",
];
const devCredential = "workspace-files-parity-disposable-credential";
// Both servers see the same folder at the same path, built afresh for each.
const workspace = NodePath.join(
  await NodeFSP.realpath(NodeOS.tmpdir()),
  "t3-workspace-parity-" + process.pid,
);
const project = NodePath.join(workspace, "project");

async function seedWorkspace() {
  await NodeFSP.rm(workspace, { recursive: true, force: true });
  const files = {
    ".gitignore": "*.env\nbuild/\n",
    "a.env": "12",
    "build/out.txt": "needle",
    "src/app.ts": "const needle = 1;\r\n// \u{1F600} Needles needle_x\n",
    "src/ui/app10.tsx": "export {}\n",
    "src/ui/app2.tsx": "export {}\n",
    "src/ui/logo.png": "\0",
  };
  for (const [name, contents] of Object.entries(files)) {
    await NodeFSP.mkdir(NodePath.dirname(NodePath.join(project, name)), { recursive: true });
    await NodeFSP.writeFile(NodePath.join(project, name), contents);
  }
  await NodeFSP.mkdir(NodePath.join(workspace, "other"));
  NodeChildProcess.execFileSync("git", ["init", "-q"], { cwd: project });
}

async function withServer(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-files-"));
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

const find = { limit: 20 };
const grep = { limit: 20, caseSensitive: false, wholeWord: false, useRegex: false };
const search = "projects.searchEntries";
const content = "projects.searchContents";
const list = "projects.listEntries";
const write = "projects.writeFile";
const cases = () => [
  ["browse all", "filesystem.browse", { partialPath: workspace + NodePath.sep }],
  ["browse prefix", "filesystem.browse", { partialPath: NodePath.join(workspace, "pro") }],
  ["browse relative", "filesystem.browse", { partialPath: "./src/", cwd: project }],
  ["browse no project", "filesystem.browse", { partialPath: "./src" }],
  ["browse missing", "filesystem.browse", { partialPath: NodePath.join(workspace, "gone", "x") }],
  ["list index", list, { cwd: project }],
  ["list root", list, { cwd: project, directoryPath: "" }],
  ["list folder", list, { cwd: project, directoryPath: "src/ui" }],
  ["list escape", list, { cwd: project, directoryPath: ".." }],
  ["list git", list, { cwd: project, directoryPath: ".git" }],
  ["list no root", list, { cwd: NodePath.join(workspace, "gone") }],
  ["ignored", "projects.listIgnoredFiles", { cwd: project }],
  ["ignored query", "projects.listIgnoredFiles", { cwd: project, query: "A.EN" }],
  ["find app", search, { ...find, cwd: project, query: "app" }],
  ["find path", search, { ...find, cwd: project, query: "@./src/ui" }],
  ["find folders", search, { ...find, cwd: project, query: "u", kind: "directory" }],
  ["find images", search, { ...find, cwd: project, query: "", imageOnly: true }],
  ["find nothing", search, { ...find, cwd: project, query: "zzzz" }],
  ["grep", content, { ...grep, cwd: project, query: "needle" }],
  ["grep word", content, { ...grep, cwd: project, query: "needle", wholeWord: true }],
  ["grep case", content, { ...grep, cwd: project, query: "Needle", caseSensitive: true }],
  ["grep regex", content, { ...grep, cwd: project, query: "need\\w+", useRegex: true }],
  ["grep limit", content, { ...grep, cwd: project, query: "needle", limit: 1 }],
  ["write new", write, { cwd: project, relativePath: "docs/new.md", contents: "new\n" }],
  ["write escape", write, { cwd: project, relativePath: "../x", contents: "" }],
  ["write git", write, { cwd: project, relativePath: ".git/config", contents: "" }],
  [
    "write unknown",
    write,
    { cwd: NodePath.join(workspace, "other"), relativePath: "x", contents: "" },
  ],
];

const outcomes = new Map();
for (const [label, native] of [
  ["node", undefined],
  ["rust", binary],
]) {
  if (selected && selected !== label) continue;
  NodeTest.test(label + " workspace file methods", { timeout: 600_000 }, async () => {
    await seedWorkspace();
    await withServer(native, async (context) => {
      {
        using db = new NodeSqlite.DatabaseSync(NodePath.join(context.state, "statev2.sqlite"));
        db.exec("PRAGMA busy_timeout=3000");
        const now = new Date().toISOString();
        db.prepare(
          `INSERT INTO projection_projects
            (project_id,title,workspace_root,scripts_json,created_at,updated_at)
            VALUES ('files-project','Files',?,'[]',?,?)`,
        ).run(project, now, now);
      }
      const rpc = await session(context);
      const seen = {};
      try {
        for (const [name, tag, payload] of cases()) {
          seen[name] = outcome(await rpc.call(tag, payload));
        }
      } finally {
        rpc.close();
      }
      seen.written = await NodeFSP.readFile(NodePath.join(project, "docs/new.md"), "utf8").catch(
        (error) => error.code,
      );
      outcomes.set(label, seen);
      if (process.env.T3_PARITY_PRINT) console.log(label, JSON.stringify(seen));
    });
  });
}

NodeTest.after(() => NodeFSP.rm(workspace, { recursive: true, force: true }));

NodeTest.test("Node and Rust answered alike", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  // Node's matcher also accepts typos and orders ties its own way, so Rust's path matches only
  // have to be among Node's.
  const paths = (answer) => answer.value.entries.map((entry) => entry.path);
  for (const label of Object.keys(node).filter((name) => name.startsWith("find "))) {
    const found = paths(rust[label]);
    const known = paths(node[label]);
    NodeAssert.ok(found.length > 0 || known.length === 0, label + " found nothing");
    NodeAssert.deepEqual(
      found.filter((path) => !known.includes(path)),
      [],
      label,
    );
  }
  NodeAssert.equal(paths(rust["find app"])[0], paths(node["find app"])[0]);
  // Node caps each file's matches at the limit and so can miss that more matched.
  NodeAssert.equal(rust["grep limit"].value.truncated, true);
  NodeAssert.deepEqual(rust["grep limit"].value.matches, node["grep limit"].value.matches);
  const differences = Object.keys(node)
    .filter((label) => !label.startsWith("find ") && label !== "grep limit")
    .filter((label) => !NodeUtil.isDeepStrictEqual(node[label], rust[label]))
    .map((label) => ({ label, node: node[label], rust: rust[label] }));
  NodeAssert.deepEqual(differences, []);
});
