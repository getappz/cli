// Paired Node/Rust cases for `t3_project_read`, `create`, `update`, `delete`, `clone` and
// `list`, over disposable folders. No provider runs.
//
//   node rust/app/tests/project_tools_parity.mjs <Rust binary> [node|rust]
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
  "Usage: node rust/app/tests/project_tools_parity.mjs <Rust binary> [node|rust]",
);
// T3_NODE_SOURCE points at a checkout with installed packages when this one has none.
const root =
  process.env.T3_NODE_SOURCE ?? NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const read = "orchestration:read";
const operate = "orchestration:operate";
const devCredential = "project-tools-parity-disposable-credential";

async function withServer(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-projects-"));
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
  const exp = iat + 600_000;
  using db = open(state);
  db.prepare(
    `INSERT INTO auth_sessions
      (session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at)
      VALUES (?,'mcp-client',?,'bearer-access-token','Project fixture','bot',?,?)`,
  ).run(sid, JSON.stringify(scopes), new Date(iat).toISOString(), new Date(exp).toISOString());
  if (thread) {
    // Rust only: the rows that bind an MCP session to the thread whose turn issued it.
    db.exec(`CREATE TABLE IF NOT EXISTS native_agent_mcp_sessions(
      session_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT NOT NULL)`);
    db.prepare(`INSERT OR IGNORE INTO native_provider_jobs
      (run_id,thread_id,project_id,selection,mode,prompt,state)
      VALUES (?,?,'seeded','{}','full-access','','running')`).run(thread, thread);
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
    clientInfo: { name: "project parity", version: "1" },
  });
  return {
    tools: async () => (await mcp(request, token, "tools/list", {}, sessionId)).tools,
    call: (name, args) => mcp(request, token, "tools/call", { name, arguments: args }, sessionId),
  };
}

const workspace = NodePath.join(
  await NodeFSP.realpath(NodeOS.tmpdir()),
  "t3-project-parity-" + process.pid,
);
const alpha = NodePath.join(workspace, "alpha");
const beta = NodePath.join(workspace, "beta");
const clone = NodePath.join(workspace, "clone");
const origin = NodePath.join(workspace, "origin.git");

// Both servers see the same folders at the same paths, built afresh for each.
async function seedWorkspace() {
  await NodeFSP.rm(workspace, { recursive: true, force: true, maxRetries: 4 });
  await NodeFSP.mkdir(alpha, { recursive: true });
  NodeChildProcess.execFileSync("git", ["init", "-q", "--bare", "-b", "main", origin]);
}

/** What the tool answered, without the ids and times each server makes up. */
function outcome(result) {
  if (result.rpcError) return { rpcError: result.rpcError.code };
  const value = result.structuredContent ?? JSON.parse(result.content[0].text);
  if (result.isError) return { code: value.code, message: value.message };
  return { value: tidy(value) };
}

function tidy(value) {
  if (Array.isArray(value)) return value.map(tidy);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value).map(([key, item]) => {
      if (key.endsWith("At")) return [key, item !== null];
      if (key === "id" && /^(mcp:|[0-9a-f]{8}-)/.test(item)) return [key, "id"];
      // Node later detects a new project's own icon on read; Rust does not yet.
      if (key === "faviconPath" && /[\\/]assets[\\/]icon\.svg$/.test(item)) return [key, null];
      return [key, tidy(item)];
    }),
  );
}

const idOf = (result) => (result.structuredContent ?? JSON.parse(result.content[0].text)).id;
const model = { instanceId: "codex", model: "gpt-5.4" };
const script = {
  id: "test",
  name: "Test",
  command: "node --test",
  icon: "test",
  runOnWorktreeCreate: false,
};

async function scenario({ state, request }) {
  const home = await NodeFSP.realpath(NodePath.join(state, ".."));
  const seen = {};
  const reader = await client(request, await credential(state, "read-only"));
  const limited = await client(request, await credential(state, "approval-required"));
  const full = await client(request, await credential(state, "full-access"));
  const call = async (name, by, tool, args) => {
    const result = await by.call("t3_project_" + tool, args);
    seen[name] = outcome(result);
    return result;
  };

  const input = { title: "Alpha", workspaceRoot: alpha };
  await call("read-only create", reader, "create", input);
  await call("limited create", limited, "create", input);
  const first = await call("create", full, "create", input);
  NodeAssert.ok(!first.isError, JSON.stringify(first));
  const projectId = idOf(first);
  await call("create again", full, "create", input);
  await call("create missing", full, "create", { title: "Beta", workspaceRoot: beta });
  await call("create with model", full, "create", { ...input, defaultModelSelection: model });
  const made = await call("create folder", full, "create", {
    title: "Beta",
    workspaceRoot: beta,
    createWorkspaceRootIfMissing: true,
    scripts: [script],
  });
  await call("read", reader, "read", { projectId });
  await call("read unknown", reader, "read", { projectId: "nope" });
  await call("update", full, "update", {
    projectId,
    title: "Alpha two",
    pinned: true,
    defaultModelSelection: model,
    scripts: [script],
  });
  await call("read updated", reader, "read", { projectId });
  await call("update unknown", full, "update", { projectId: "nope", title: "x" });
  await call("read-only delete", reader, "delete", { projectId });
  await call("list", reader, "list", {});
  await call("delete", full, "delete", { projectId: idOf(made) });
  await call("read deleted", reader, "read", { projectId: idOf(made) });
  await call("delete unknown", full, "delete", { projectId: "nope" });

  const scratch = NodePath.join(state, "..", "scratch");
  await NodeFSP.mkdir(scratch, { recursive: true });
  const builtIn = await full.call("t3_project_create", {
    title: "No project",
    workspaceRoot: await NodeFSP.realpath(scratch),
  });
  await call("delete scratch", full, "delete", { projectId: idOf(builtIn) });

  await call("clone", full, "clone", { remoteUrl: origin, destinationPath: clone });
  const refused = await full.call("t3_project_clone", {
    remoteUrl: origin,
    destinationPath: clone,
  });
  // Each server words Git's refusal its own way.
  seen["clone onto a clone"] = outcome(refused).code;
  await call("limited clone", limited, "clone", { remoteUrl: origin, destinationPath: beta });

  const named = await call("create from title", full, "create", { title: "Named One" });
  await call("create from title with scripts", full, "create", {
    title: "Named Two",
    scripts: [script],
  });
  await call("read named", reader, "read", { projectId: idOf(named) });

  const offered = (await reader.tools()).map((tool) => tool.name);
  seen.offered = offered.filter((name) => name.startsWith("t3_project_")).sort();
  return JSON.parse(JSON.stringify(seen).replaceAll(JSON.stringify(home).slice(1, -1), "<home>"));
}

const outcomes = new Map();
for (const [label, native] of [
  ["node", undefined],
  ["rust", binary],
]) {
  if (selected && selected !== label) continue;
  NodeTest.test(label + " project tools", { timeout: 600_000 }, async () => {
    await seedWorkspace();
    await withServer(native, async (context) => {
      const seen = await scenario(context);
      outcomes.set(label, seen);
      if (process.env.T3_PARITY_PRINT) console.log(label, JSON.stringify(seen));
    });
  });
}

NodeTest.after(() => NodeFSP.rm(workspace, { recursive: true, force: true, maxRetries: 4 }));

NodeTest.test("Node and Rust answered alike", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  const differences = Object.keys(node)
    .filter((label) => !NodeUtil.isDeepStrictEqual(node[label], rust[label]))
    .map((label) => ({ label, node: node[label], rust: rust[label] }));
  NodeAssert.deepEqual(differences, []);
});
