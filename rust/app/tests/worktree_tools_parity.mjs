// Paired Node/Rust cases for `t3_worktree_list` and `t3_worktree_status`, over a disposable
// repository. No provider runs.
//
//   node rust/app/tests/worktree_tools_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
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
  "Usage: node rust/app/tests/worktree_tools_parity.mjs <Rust binary> [node|rust]",
);
// T3_NODE_SOURCE points at a checkout with installed packages when this one has none.
const root =
  process.env.T3_NODE_SOURCE ?? NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const read = "orchestration:read";
const operate = "orchestration:operate";
const devCredential = "worktree-tools-parity-disposable-credential";

async function withServer(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-worktrees-"));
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
          throw new Error(`Worktree fixture server exited (${code ?? signal})\n${output}`);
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
          throw new Error("Worktree fixture server did not start\n" + output, { cause: error });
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

function open(state) {
  const db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000");
  return db;
}

async function credential(state, access, thread) {
  const sid = NodeCrypto.randomUUID();
  // Rust takes only the exact scopes of an access level.
  const scopes = access === "read-only" ? [read] : [read, operate];
  if (access === "full-access") scopes.push("settings:write", "source-control:write");
  const iat = Date.now();
  const exp = iat + 120_000;
  using db = open(state);
  db.prepare(
    `INSERT INTO auth_sessions
      (session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at)
      VALUES (?,'mcp-client',?,'bearer-access-token','Worktree fixture','bot',?,?)`,
  ).run(sid, JSON.stringify(scopes), new Date(iat).toISOString(), new Date(exp).toISOString());
  if (thread) {
    // Rust only: the rows that bind an MCP session to the thread whose turn issued it.
    db.exec(`CREATE TABLE IF NOT EXISTS native_agent_mcp_sessions(
      session_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT NOT NULL)`);
    db.prepare(`INSERT OR IGNORE INTO native_provider_jobs
      (run_id,thread_id,project_id,selection,mode,prompt,state)
      VALUES (?,?,'wt-project','{}','full-access','','running')`).run(thread, thread);
    db.prepare("INSERT INTO native_agent_mcp_sessions VALUES (?,?,?)").run(sid, thread, thread);
  }
  const key = await NodeFSP.readFile(NodePath.join(state, "secrets/server-signing-key.bin"));
  const claims = {
    v: 1,
    kind: "session",
    sid,
    sub: "mcp-client",
    scopes,
    method: "bearer-access-token",
    rtc: access === "read-only" ? undefined : access,
    // A limited access level below full needs the OAuth grant marker.
    ...(access === "approval-required" ? { mcp: 1 } : {}),
    iat,
    exp,
  };
  const payload = Buffer.from(JSON.stringify(claims)).toString("base64url");
  return payload + "." + NodeCrypto.createHmac("sha256", key).update(payload).digest("base64url");
}

async function mcp(request, token, method, params, sessionId) {
  const response = await request("/mcp", {
    method: "POST",
    headers: {
      authorization: "Bearer " + token,
      accept: "application/json, text/event-stream",
      "content-type": "application/json",
      "mcp-protocol-version": "2025-06-18",
      ...(sessionId ? { "mcp-session-id": sessionId } : {}),
    },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
  });
  const text = await response.text();
  NodeAssert.equal(response.status, 200, text);
  const data = response.headers.get("content-type").startsWith("text/event-stream")
    ? JSON.parse(
        text
          .split("\n")
          .find((line) => line.startsWith("data: "))
          .slice(6),
      )
    : JSON.parse(text);
  if (data.error) return { rpcError: data.error };
  return method === "initialize" ? response.headers.get("mcp-session-id") : data.result;
}

async function client(request, token) {
  const sessionId = await mcp(request, token, "initialize", {
    protocolVersion: "2025-06-18",
    capabilities: {},
    clientInfo: { name: "worktree parity", version: "1" },
  });
  return {
    tools: async () => (await mcp(request, token, "tools/list", {}, sessionId)).tools,
    call: (name, args) => mcp(request, token, "tools/call", { name, arguments: args }, sessionId),
  };
}

const workspace = NodePath.join(
  await NodeFSP.realpath(NodeOS.tmpdir()),
  "t3-worktree-parity-" + process.pid,
);
const project = NodePath.join(workspace, "project");
const tree = NodePath.join(workspace, "tree");
const gone = NodePath.join(workspace, "gone");

// Both servers see the same repository at the same path, built afresh for each.
async function seedWorkspace() {
  await NodeFSP.rm(workspace, { recursive: true, force: true });
  await NodeFSP.mkdir(project, { recursive: true });
  const git = (...args) =>
    NodeChildProcess.execFileSync(
      "git",
      ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", ...args],
      { cwd: project, stdio: "pipe" },
    );
  git("init", "-q", "-b", "main");
  git("commit", "-q", "--allow-empty", "-m", "first");
  git("branch", "other");
  git("worktree", "add", "-q", "-b", "feature", tree);
}

const seededAt = new Date(Date.now() - 120_000).toISOString();

function seedThread(state, id, thread) {
  using db = open(state);
  db.prepare(
    `INSERT OR IGNORE INTO projection_projects
      (project_id,title,workspace_root,scripts_json,created_at,updated_at)
      VALUES ('wt-project','Worktrees',?,'[]',?,?)`,
  ).run(project, seededAt, seededAt);
  const payload = {
    id,
    projectId: "wt-project",
    title: id,
    modelSelection: { instanceId: "codex", model: "gpt-5.4" },
    providerInstanceId: "codex",
    createdBy: "user",
    creationSource: "web",
    runtimeMode: "full-access",
    interactionMode: "default",
    activeProviderThreadId: null,
    forkedFrom: null,
    createdAt: seededAt,
    updatedAt: seededAt,
    archivedAt: null,
    deletedAt: null,
    lineage: { rootThreadId: id, parentThreadId: null, relationshipToParent: null },
    ...thread,
  };
  db.prepare(
    `INSERT INTO orchestration_v2_projection_threads
      (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,
       interaction_mode,created_at,updated_at,archived_at,payload_json)
      VALUES (?,'wt-project',?,'codex','codex','full-access','default',?,?,?,?)`,
  ).run(id, id, seededAt, seededAt, null, JSON.stringify(payload));
}

const status = "t3_worktree_status";
const list = "t3_worktree_list";
const cases = [
  ["list main", list, { threadId: "main" }],
  ["list in worktree", list, { threadId: "tree" }],
  ["list after cleanup", list, { threadId: "gone" }],
  ["list query", list, { threadId: "main", query: "  feat " }],
  ["list first page", list, { threadId: "main", limit: 1 }],
  ["list next page", list, { threadId: "main", limit: 1, cursor: 1 }],
  ["list remote", list, { threadId: "main", refKind: "remote" }],
  ["list no thread", list, {}],
  ["list unknown", list, { threadId: "nope" }],
  ["status outside", status, {}],
];

/** What the tool answered: its result, or the code and message it refused with. */
function outcome(result) {
  if (result.rpcError) return { rpcError: result.rpcError.code };
  const value = result.structuredContent ?? JSON.parse(result.content[0].text);
  if (!result.isError) return { value };
  return { code: value.code, message: value.message };
}

const outcomes = new Map();
for (const [label, native] of [
  ["node", undefined],
  ["rust", binary],
]) {
  if (selected && selected !== label) continue;
  NodeTest.test(label + " worktree tools", { timeout: 600_000 }, async () => {
    await seedWorkspace();
    await withServer(native, async ({ state, request }) => {
      seedThread(state, "main", { branch: null, worktreePath: null });
      seedThread(state, "tree", { branch: "feature", worktreePath: tree });
      seedThread(state, "gone", { branch: "old", worktreePath: gone });
      const outside = await client(request, await credential(state, "read-only"));
      const seen = {};
      for (const [name, tool, args] of cases) {
        seen[name] = outcome(await outside.call(tool, args));
      }
      const offered = (await outside.tools()).map((tool) => tool.name);
      seen.offered = [list, status].filter((name) => offered.includes(name));
      outcomes.set(label, seen);
      if (process.env.T3_PARITY_PRINT) console.log(label, JSON.stringify(seen));
      // Node keeps thread credentials in memory, so a thread's own calls are checked here.
      if (!native) return;
      const own = await client(request, await credential(state, "full-access", "tree"));
      const answer = {
        attached: true,
        worktreePath: tree,
        branch: "feature",
        projectWorkspaceRoot: project,
        defaultStartFromOrigin: true,
      };
      NodeAssert.deepEqual(outcome(await own.call(status, {})), { value: answer });
      NodeAssert.deepEqual(outcome(await own.call(list, {})), seen["list in worktree"]);
      await NodeFSP.writeFile(
        NodePath.join(state, "settings.json"),
        JSON.stringify({
          newWorktreesStartFromOrigin: true,
          projectSettingsOverrides: { "wt-project": { newWorktreesStartFromOrigin: false } },
        }),
      );
      NodeAssert.deepEqual(outcome(await own.call(status, {})), {
        value: { ...answer, defaultStartFromOrigin: false },
      });
    });
  });
}

NodeTest.after(() => NodeFSP.rm(workspace, { recursive: true, force: true }));

NodeTest.test("Node and Rust answered alike", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  const differences = Object.keys(node)
    .filter((label) => !NodeUtil.isDeepStrictEqual(node[label], rust[label]))
    .map((label) => ({ label, node: node[label], rust: rust[label] }));
  NodeAssert.deepEqual(differences, []);
});
