import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import { nodeCall } from "./scheduled_mcp_isolation_cases.mjs";

const modelSelection = { instanceId: "codex", model: "gpt-5.4" };

/** A refusal as its code and message; Node's text also carries a `_tag`. */
const refusal = (result) => {
  NodeAssert.equal(result.isError, true, JSON.stringify(result));
  const text = result.content?.[0]?.text ?? "";
  try {
    const { code, message } = JSON.parse(text);
    return { code, message };
  } catch {
    return { message: text };
  }
};

/** Thread tools that name a linked environment run there. The launch goes last: it starts work there. */
async function linkedThreadCases({ call, data, link, projectId }) {
  const out = {};
  link("auto");
  out.aboveLinkAccess = refusal(
    await call("t3_thread_launch", {
      projectId,
      title: "Above the link",
      message: "Fixture launch above the link",
      runtimeMode: "full-access",
    }),
  );
  link("full-access");
  out.unknownEnvironment = refusal(
    await call("t3_thread_list", { environmentId: "env-not-linked", projectId }),
  );
  out.list = data(await call("t3_thread_list", { projectId })).threads?.length ?? null;
  out.readMissing = refusal(await call("t3_thread_read", { threadId: "peer-missing-thread" }));
  out.waitMissing = refusal(
    await call("t3_thread_wait", { threadId: "peer-missing-thread", timeoutMs: 100 }),
  );
  out.sendMissing = refusal(
    await call("t3_thread_send", { threadId: "peer-missing-thread", message: "Hello" }),
  );
  // Each fixture call is its own MCP session, so a retry key cannot replay across calls here.
  const launched = data(
    await call("t3_thread_launch", {
      projectId,
      title: "Linked launch",
      message: "Fixture launch over a link",
    }),
  );
  const read = data(await call("t3_thread_read", { threadId: launched.threadId }));
  out.launchedRead = read.thread?.threadId === launched.threadId;
  return out;
}

export async function linkedScheduleCases({ base, env, native, origin, repo, start, success }) {
  const peerBase = NodePath.join(base, "peer");
  const workspace = NodePath.join(peerBase, "workspace");
  const userdata = NodePath.join(peerBase, "userdata");
  const peerNative = process.env.T3_PARITY_LINKED_PEER || null;
  const peerEnv = {
    ...env,
    T3CODE_HOME: peerBase,
    HOME: peerBase,
    USERPROFILE: peerBase,
    RUST_ANYTHING_FALLBACK_LOG: NodePath.join(peerBase, "node-fallback.log"),
  };
  const peer = {};
  const exec = (program, args, options) =>
    NodeChildProcess.execFileSync(program, args, {
      cwd: repo,
      encoding: "utf8",
      timeout: 45_000,
      windowsHide: true,
      ...options,
    });
  const cli = (args, options) =>
    exec(native ?? process.execPath, native ? args : ["apps/server/src/bin.ts", ...args], {
      env,
      ...options,
    });

  await NodeFSP.mkdir(workspace, { recursive: true });
  await NodeFSP.mkdir(userdata);
  await NodeFSP.writeFile(
    NodePath.join(userdata, "settings.json"),
    JSON.stringify({
      linkedEnvironmentsEnabled: true,
      defaultModelSelection: modelSelection,
      providerInstances: {
        codex: {
          driver: "codex",
          config: { binaryPath: NodePath.join(peerBase, "missing-codex") },
        },
      },
    }),
  );
  try {
    await start({ base: peerBase, workspace, env: peerEnv, native: peerNative }, peer);
    const projectId = "peer-schedule-project";
    const taskId = "peer-schedule-seed";
    await success(
      "projects.mutate",
      {
        type: "project.create",
        commandId: "create-peer-schedule-project",
        projectId,
        title: "Peer schedule project",
        workspaceRoot: workspace,
      },
      peer.socket,
    );
    await success(
      "scheduledTasks.upsert",
      {
        id: taskId,
        title: "Remote schedule fixture",
        projectId,
        prompt: "Plan the fixture report.",
        enabled: false,
        schedule: { type: "interval", everyMs: 60_000 },
        modelSelection,
        workspaceStrategy: { type: "root" },
        runtimeMode: "approval-required",
        interactionMode: "plan",
      },
      peer.socket,
    );

    const descriptor = await fetch(peer.origin + "/.well-known/t3/environment");
    const { environmentId } = await descriptor.json();
    const link = (access) => {
      const paired = exec(
        peerNative ?? process.execPath,
        [...(peerNative ? [] : ["apps/server/src/bin.ts"]), "pair", "--base-dir", peerBase],
        { env: peerEnv },
      );
      const code = /^Token: (.+)$/m.exec(paired)?.[1].trim();
      NodeAssert.ok(code, paired);
      cli([
        "environment",
        "link",
        peer.origin,
        "--pairing-code",
        code,
        "--access",
        access,
        "--base-dir",
        base,
      ]);
    };
    const threadId = "peer-schedule-caller";
    const runId = "peer-schedule-caller-run";
    let modeLimit;
    const setPlanLimit = (plan) => {
      modeLimit = plan ? "approval-required/plan" : undefined;
      if (!native) return;
      const db = new NodeSqlite.DatabaseSync(NodePath.join(base, "userdata", "statev2.sqlite"));
      try {
        db.prepare(
          "UPDATE orchestration_v2_projection_threads SET runtime_mode=?, interaction_mode=? WHERE thread_id=?",
        ).run(plan ? "approval-required" : "full-access", plan ? "plan" : "default", threadId);
      } finally {
        db.close();
      }
    };
    if (native) {
      await success("projects.mutate", {
        type: "project.create",
        commandId: "create-peer-schedule-caller-project",
        projectId: "peer-schedule-caller-project",
        title: "Caller project",
        workspaceRoot: NodePath.join(base, "workspace"),
      });
      await success("orchestration.launchThread", {
        commandId: "launch-peer-schedule-caller",
        threadId,
        projectId: "peer-schedule-caller-project",
        title: "Schedule MCP caller",
        modelSelection,
        workspaceStrategy: { type: "root" },
        runtimeMode: "full-access",
        interactionMode: "default",
      });
      const db = new NodeSqlite.DatabaseSync(NodePath.join(base, "userdata", "statev2.sqlite"));
      try {
        db.prepare(
          "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state) VALUES(?,?,?,?,?,?,'running')",
        ).run(
          runId,
          threadId,
          "peer-schedule-caller-project",
          JSON.stringify(modelSelection),
          "full-access",
          "Fixture",
        );
      } finally {
        db.close();
      }
    }

    const call = async (name, args) => {
      const request = {
        jsonrpc: "2.0",
        id: 2,
        method: "tools/call",
        params: { name, arguments: { environmentId, ...args } },
      };
      const reply = native
        ? exec(native, ["__agent-mcp", NodePath.join(base, "userdata"), runId], {
            env,
            input:
              [
                {
                  jsonrpc: "2.0",
                  id: 1,
                  method: "initialize",
                  params: {
                    protocolVersion: "2025-06-18",
                    clientInfo: { name: "fixture", version: "1" },
                    capabilities: {},
                  },
                },
                request,
              ]
                .map((message) => JSON.stringify(message))
                .join("\n") + "\n",
          })
            .trim()
            .split(/\r?\n/)
            .map(JSON.parse)
            .find(({ id }) => id === request.id)
        : await nodeCall({ base, env, origin, repo, access: "full-access", modeLimit }, request);
      NodeAssert.equal(reply?.id, request.id, JSON.stringify(reply));
      return reply.result ?? { isError: true, content: [{ text: reply.error?.message }] };
    };
    const data = (result) => {
      NodeAssert.notEqual(result.isError, true, JSON.stringify(result));
      return result.structuredContent ?? JSON.parse(result.content[0].text);
    };

    link("auto");
    NodeAssert.equal(
      data(await call("list_scheduled_tasks", { projectId })).tasks[0]?.scheduledTaskId,
      taskId,
    );
    NodeAssert.equal(
      (await call("delete_scheduled_task", { scheduledTaskId: taskId })).isError,
      true,
    );
    link("full-access");
    setPlanLimit(true);
    NodeAssert.equal(
      (await call("run_scheduled_task_now", { taskId })).isError,
      true,
      "A plan-mode caller must not manually run a scheduled task",
    );
    NodeAssert.equal(
      data(await call("schedule_task", { scheduledTaskId: taskId, title: "Edited remotely" }))
        .title,
      "Edited remotely",
    );
    setPlanLimit(false);
    const missing = await call("run_scheduled_task_now", { taskId: "missing-schedule" });
    NodeAssert.equal(missing.isError, true);
    NodeAssert.match(JSON.stringify(missing.content), /scheduled task.*not found/i);
    NodeAssert.equal(
      data(await call("delete_scheduled_task", { scheduledTaskId: taskId })).deleted,
      true,
    );
    NodeAssert.deepEqual(data(await call("list_scheduled_tasks", { projectId })).tasks, []);
    const threads = await linkedThreadCases({ call, data, link, projectId });
    return [
      "linked-schedule-read",
      "limited-link-write-denial",
      "full-link-plan-mode-ceiling",
      "full-link-update-run-lookup-delete",
      threads,
    ];
  } finally {
    peer.socket?.close();
    if (peer.child && peer.child.exitCode === null && peer.child.signalCode === null) {
      const exited = NodeEvents.once(peer.child, "exit");
      peer.child.kill();
      await exited;
    }
  }
}
