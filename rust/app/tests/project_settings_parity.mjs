// Paired Node/Rust cases for `projects.mutate`: the answers, the stored events and the project
// settings it saves, over disposable folders. No provider runs.
//
//   node rust/app/tests/project_settings_parity.mjs <Rust binary> [node|rust]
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
  "Usage: node rust/app/tests/project_settings_parity.mjs <Rust binary> [node|rust]",
);
// T3_NODE_SOURCE points at a checkout with installed packages when this one has none.
const root =
  process.env.T3_NODE_SOURCE ?? NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const scopes = ["orchestration:read", "orchestration:operate"];
const devCredential = "project-settings-parity-disposable-credential";
// Both servers see the same folders at the same paths, built afresh for each.
const workspace = NodePath.join(
  await NodeFSP.realpath(NodeOS.tmpdir()),
  "t3-projects-parity-" + process.pid,
);
const at = (name) => NodePath.join(workspace, name);
const project = at("project");

async function seedWorkspace() {
  await NodeFSP.rm(workspace, { recursive: true, force: true });
  for (const name of ["other", "moved", "extra", "second"]) {
    await NodeFSP.mkdir(at(name), { recursive: true });
  }
  await NodeFSP.writeFile(at("file.txt"), "x");
  // A folder holding only a bare repository and its worktree.
  const git = (...args) =>
    NodeChildProcess.execFileSync("git", args, { cwd: at("container"), encoding: "utf8" }).trim();
  await NodeFSP.mkdir(at("container"));
  git("init", "-q", "--bare", ".bare");
  await NodeFSP.writeFile(at("container/.git"), "gitdir: ./.bare\n");
  const tree = git("mktree");
  const commit = git("-c", "user.name=t", "-c", "user.email=t@t", "commit-tree", tree, "-m", "x");
  git("worktree", "add", "-q", "--detach", "main", commit);
}

async function withServer(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-projects-"));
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

const script = (id) => ({
  id,
  name: " Build ",
  command: "echo hi",
  icon: "build",
  runOnWorktreeCreate: false,
});
const model = { instanceId: "codex", model: "gpt-5" };
const create = (fields) => ({ type: "project.create", projectId: "p1", ...fields });
const update = (fields) => ({ type: "project.update", projectId: "p1", ...fields });
const extra = { path: at("extra"), name: "Extra" };
const cases = () => [
  ["create missing folder", create({ title: "A", workspaceRoot: project })],
  ["create file", create({ title: "A", workspaceRoot: at("file.txt") })],
  [
    "create",
    create({
      title: "  Padded  ",
      workspaceRoot: project,
      createWorkspaceRootIfMissing: true,
      defaultModelSelection: model,
      scripts: [script("build")],
    }),
  ],
  ["create duplicate", create({ projectId: "p2", title: "B", workspaceRoot: project })],
  ["create container", create({ projectId: "p4", title: "C", workspaceRoot: at("container") })],
  ["create second", create({ projectId: "p3", title: "Second", workspaceRoot: at("second") })],
  [
    "pin and icon",
    update({
      title: "Renamed",
      pinned: true,
      projectIcon: { kind: "lucide", name: "folder-git-2", color: "sky" },
    }),
  ],
  ["pin again", update({ pinned: true })],
  ["monogram long", update({ projectIcon: { kind: "monogram", text: "abc", color: "red" } })],
  ["monogram", update({ projectIcon: { kind: "monogram", text: "AB", color: "red" } })],
  [
    "defaults",
    update({ defaultThreadEnvMode: "worktree", autoPull: true, faviconPath: "logo.PNG" }),
  ],
  [
    "clear defaults",
    update({
      defaultModelSelection: null,
      defaultThreadEnvMode: null,
      faviconPath: null,
      projectIcon: null,
    }),
  ],
  ["script bad id", update({ scripts: [script("Not Valid")] })],
  ["scripts", update({ scripts: [script("build"), script("test-2")] })],
  ["track", update({ trackFolders: [extra] })],
  ["track again", update({ trackFolders: [extra] })],
  ["untrack", update({ untrackFolders: [at("extra")] })],
  ["replace tracked", update({ trackedFolders: [extra] })],
  ["track own", update({ trackFolders: [{ path: project, name: "Self" }] })],
  ["track parent", update({ trackFolders: [{ path: workspace, name: "Up" }] })],
  ["track missing", update({ trackFolders: [{ path: at("gone"), name: "Gone" }] })],
  ["move missing", update({ workspaceRoot: at("gone") })],
  ["move taken", update({ workspaceRoot: at("second") })],
  ["move", update({ workspaceRoot: at("moved") })],
  ["archive", update({ archived: true, pinned: false })],
  ["unarchive", update({ archived: false })],
  ["update unknown", update({ projectId: "nope", title: "x" })],
  ["delete", { type: "project.delete", projectId: "p1" }],
  ["update deleted", update({ title: "x" })],
];

const stamp = /\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z/g;
const timeless = (value) =>
  value === undefined ? null : JSON.parse(JSON.stringify(value).replace(stamp, "<time>"));

const outcomes = new Map();
for (const [label, native] of [
  ["node", undefined],
  ["rust", binary],
]) {
  if (selected && selected !== label) continue;
  NodeTest.test(label + " project mutations", { timeout: 600_000 }, async () => {
    await seedWorkspace();
    await withServer(native, async (context) => {
      const rpc = await session(context);
      const settings = async () => {
        const saved = JSON.parse(
          await NodeFSP.readFile(NodePath.join(context.state, "settings.json"), "utf8").catch(
            () => "{}",
          ),
        );
        return saved.projectSettingsOverrides?.p1 ?? null;
      };
      const seen = {};
      const pins = [];
      try {
        let step = 0;
        for (const [name, mutation] of cases()) {
          const commandId = "parity-" + ++step;
          const answer = outcome(await rpc.call("projects.mutate", { commandId, ...mutation }));
          if (name.startsWith("pin")) pins.push(answer.value?.pinnedAt);
          seen[name] = { answer: timeless(answer), settings: await settings() };
        }
        // A retried command answers again without writing again.
        const retry = { commandId: "parity-3", ...cases()[2][1] };
        seen.retry = outcome(await rpc.call("projects.mutate", retry)).value?.id;
      } finally {
        rpc.close();
      }
      seen.pinKept = typeof pins[0] === "string" && pins[0] === pins[1];
      using db = new NodeSqlite.DatabaseSync(NodePath.join(context.state, "statev2.sqlite"), {
        readOnly: true,
      });
      seen.events = db
        .prepare(
          `SELECT stream_id, event_type, payload_json FROM orchestration_events
            WHERE aggregate_kind='project' AND command_id LIKE 'parity-%' ORDER BY sequence`,
        )
        .all()
        .map((row) => [row.stream_id, row.event_type, timeless(JSON.parse(row.payload_json))]);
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
  // Rust says why where Node only says the mutation failed.
  for (const label of Object.keys(node)) {
    const error = node[label]?.answer?.error;
    if (error?.message === "Failed to mutate project." && rust[label].answer.error) {
      rust[label].answer.error.message = error.message;
    }
  }
  const differences = Object.keys(node)
    .filter((label) => !NodeUtil.isDeepStrictEqual(node[label], rust[label]))
    .map((label) => ({ label, node: node[label], rust: rust[label] }));
  NodeAssert.deepEqual(differences, []);
});
