import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";

function exec(command, args, options) {
  return NodeChildProcess.execFileSync(command, args, {
    encoding: "utf8",
    timeout: 30_000,
    windowsHide: true,
    ...options,
  });
}

function mcpRequest(id, method, params) {
  return { jsonrpc: "2.0", id, method, params };
}

const initialize = mcpRequest(1, "initialize", {
  protocolVersion: "2025-06-18",
  capabilities: {},
  clientInfo: { name: "schedule-fixture", version: "1" },
});

export async function nodeCall({ base, env, origin, repo, access = "auto", modeLimit }, request) {
  async function post(path, body, headers = {}, expectedStatus = 200) {
    const form = body instanceof URLSearchParams;
    const response = await fetch(`${origin}${path}`, {
      method: "POST",
      headers: {
        "content-type": form ? "application/x-www-form-urlencoded" : "application/json",
        ...headers,
      },
      body: form ? body : JSON.stringify(body),
      signal: AbortSignal.timeout(20_000),
    });
    NodeAssert.equal(response.status, expectedStatus, `${path}: ${response.status}`);
    return response;
  }

  const pairing = exec(process.execPath, ["apps/server/src/bin.ts", "pair", "--base-dir", base], {
    cwd: repo,
    env,
  });
  const credential = /^Token: (.+)$/m.exec(pairing)?.[1].trim();
  NodeAssert.ok(credential, "Node CLI should issue a pairing code");
  const redirect = "http://localhost/callback";
  const registration = await post(
    "/oauth/mcp/register",
    { client_name: "Schedule parity fixture", redirect_uris: [redirect] },
    {},
    201,
  );
  const { client_id } = await registration.json();
  const verifier = NodeCrypto.randomBytes(32).toString("base64url");
  const state = NodeCrypto.randomBytes(16).toString("base64url");
  const resource = `${origin}/mcp`;
  const approved = await post("/oauth/mcp/decision", {
    authorization: {
      response_type: "code",
      client_id,
      redirect_uri: redirect,
      code_challenge: NodeCrypto.createHash("sha256").update(verifier).digest("base64url"),
      code_challenge_method: "S256",
      state,
      resource,
    },
    decision: { _tag: "pairing-code", access, code: credential },
  });
  const callback = new URL((await approved.json()).redirectTo);
  NodeAssert.equal(callback.searchParams.get("state"), state);
  const token = await post(
    "/oauth/mcp/token",
    new URLSearchParams({
      grant_type: "authorization_code",
      code: callback.searchParams.get("code"),
      client_id,
      redirect_uri: redirect,
      code_verifier: verifier,
      resource,
    }),
  );
  const { access_token, token_type } = await token.json();
  NodeAssert.equal(token_type, "Bearer");
  NodeAssert.ok(access_token);
  const headers = {
    authorization: `Bearer ${access_token}`,
    accept: "application/json, text/event-stream",
    ...(modeLimit ? { "t3-mode-limit": modeLimit } : {}),
  };
  const initialized = await post("/mcp", initialize, headers);
  const sessionId = initialized.headers.get("mcp-session-id");
  await initialized.body.cancel();
  if (sessionId) headers["mcp-session-id"] = sessionId;
  headers["mcp-protocol-version"] = "2025-06-18";
  const notification = await post(
    "/mcp",
    { jsonrpc: "2.0", method: "notifications/initialized" },
    headers,
    202,
  );
  await notification.body?.cancel();
  const response = await post("/mcp", request, headers);
  if (response.headers.get("content-type")?.includes("text/event-stream")) {
    const event = (await response.text()).split(/\r?\n/).find((line) => line.startsWith("data: "));
    NodeAssert.ok(event, "MCP should return a JSON-RPC event");
    return JSON.parse(event.slice(6));
  }
  return response.json();
}

export async function scheduledMcpIsolationCases(context) {
  const { base, env, native, success, workspace } = context;
  const projectId = "mcp-isolation-project";
  const threadId = "mcp-isolation-caller";
  const runId = "mcp-isolation-caller-run";
  const modelSelection = { instanceId: "codex", model: "gpt-5.4" };
  const git = (cwd, ...args) => exec("git", args, { cwd }).trim();
  git(workspace, "init", "-q", "-b", "main");
  await NodeFSP.writeFile(NodePath.join(workspace, "tracked.txt"), "committed");
  git(workspace, "add", "tracked.txt");
  git(
    workspace,
    "-c",
    "user.name=Fixture",
    "-c",
    "user.email=fixture@example.com",
    "-c",
    "commit.gpgSign=false",
    "commit",
    "-qm",
    "Base",
  );
  await NodeFSP.writeFile(NodePath.join(workspace, "tracked.txt"), "dirty");
  await success("projects.mutate", {
    type: "project.create",
    commandId: "mcp-isolation-create-project",
    projectId,
    title: "MCP isolation",
    workspaceRoot: workspace,
  });
  const db = new NodeSqlite.DatabaseSync(NodePath.join(base, "userdata", "statev2.sqlite"));
  const request = mcpRequest(2, "tools/call", {
    name: "schedule_task",
    arguments: {
      projectId,
      title: "MCP worktree fixture",
      prompt: "Check the current checkout.",
      bindToCurrentThread: false,
      enabled: false,
      schedule: { type: "interval", everyMs: 3_600_000 },
    },
  });
  try {
    let reply;
    if (native) {
      // Seed only the caller's active turn. The bridge issues a real bearer lease and calls /mcp.
      await success("orchestration.launchThread", {
        commandId: "mcp-isolation-launch-caller",
        projectId,
        threadId,
        title: "MCP caller",
        modelSelection,
        runtimeMode: "approval-required",
        interactionMode: "default",
        workspaceStrategy: { type: "root" },
      });
      db.prepare(
        `INSERT INTO native_provider_jobs (run_id,thread_id,project_id,selection,mode,prompt,state)
         VALUES(?,?,?,?,?,?,'running')`,
      ).run(
        runId,
        threadId,
        projectId,
        JSON.stringify(modelSelection),
        "approval-required",
        "Fixture",
      );
      const replies = exec(native, ["__agent-mcp", NodePath.join(base, "userdata"), runId], {
        env,
        input: [initialize, request].map((item) => JSON.stringify(item)).join("\n") + "\n",
      })
        .trim()
        .split("\n")
        .map(JSON.parse);
      reply = replies.find(({ id }) => id === request.id);
    } else {
      reply = await nodeCall(context, request);
    }
    NodeAssert.equal(reply?.id, request.id, JSON.stringify(reply));
    NodeAssert.equal(reply.error, undefined, JSON.stringify(reply));
    NodeAssert.notEqual(reply.result?.isError, true, JSON.stringify(reply));
    const task = reply.result.structuredContent ?? JSON.parse(reply.result.content[0].text);
    NodeAssert.ok(task.scheduledTaskId, JSON.stringify(task));
    NodeAssert.equal(task.boundThreadId ?? null, null);
    const saved = db
      .prepare("SELECT workspace_strategy_json FROM scheduled_tasks WHERE task_id=?")
      .get(task.scheduledTaskId);
    NodeAssert.deepEqual(JSON.parse(saved.workspace_strategy_json), {
      type: "worktree",
      baseRef: "main",
      startFromOrigin: true,
    });
    await success("scheduledTasks.runNow", { id: task.scheduledTaskId });

    const threads = db.prepare(
      `SELECT json_extract(payload_json, '$.worktreePath') AS checkout
       FROM orchestration_v2_projection_threads WHERE project_id=? AND title=?`,
    );
    const runState = db.prepare(
      "SELECT last_run_status, last_run_error FROM scheduled_tasks WHERE task_id=?",
    );
    const deadline = Date.now() + 60_000;
    let checkout;
    while (!(checkout = threads.get(projectId, task.title)?.checkout)) {
      NodeAssert.ok(
        Date.now() < deadline,
        `Scheduled launch did not attach a worktree: ${JSON.stringify(runState.get(task.scheduledTaskId))}`,
      );
      await NodeTimersPromises.setTimeout(100);
    }
    NodeAssert.equal(threads.all(projectId, task.title).length, 1);
    NodeAssert.notEqual(await NodeFSP.realpath(checkout), await NodeFSP.realpath(workspace));
    NodeAssert.equal(git(checkout, "rev-parse", "HEAD"), git(workspace, "rev-parse", "HEAD"));
    NodeAssert.equal(
      await NodeFSP.readFile(NodePath.join(checkout, "tracked.txt"), "utf8"),
      "committed",
    );
    await NodeFSP.writeFile(NodePath.join(checkout, "tracked.txt"), "task changes");
    NodeAssert.equal(
      await NodeFSP.readFile(NodePath.join(workspace, "tracked.txt"), "utf8"),
      "dirty",
    );
    return ["authenticated-mcp-unbound-schedule", "scheduled-rpc-run-isolated-from-dirty-root"];
  } finally {
    db.close();
  }
}
