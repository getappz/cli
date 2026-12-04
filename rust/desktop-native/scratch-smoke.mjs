import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeURL from "node:url";
import { http, openRpc } from "./connection.mjs";

const assert = NodeAssert;
const { randomUUID } = NodeCrypto;
const instanceId = "native-replay";
export const scratchFixtureSettings = {
  providerInstances: {
    codex: { driver: "codex", enabled: false },
    claudeAgent: { driver: "claudeAgent", enabled: false },
    [instanceId]: {
      driver: "acpRegistry",
      displayName: "Replay",
      enabled: true,
      config: {
        source: "local",
        commandPath: process.execPath,
        commandArgs: [
          NodeURL.fileURLToPath(
            new URL("../../apps/server/scripts/dev-replay-agent.ts", import.meta.url),
          ),
        ],
      },
    },
  },
};

export async function verifyScratch({ reader, writer, origin, token }) {
  const empty = { projects: [], threads: [], selectedThreadId: null };
  for (const bridge of [reader, writer]) {
    await bridge.next("ready");
    assert.deepEqual(await bridge.next("workspace"), empty);
  }
  assert.deepEqual(await reader.next("scratchAvailability"), { available: false });
  const deniedId = randomUUID();
  reader.send("startScratch", undefined, undefined, deniedId);
  const denied = await reader.next("scratchResult", (v) => v.requestId === deniedId);
  assert.match(denied.error, /unavailable/);
  assert.equal(denied.projectId, undefined);

  const request = http(origin, { authorization: "Bearer " + token });
  const readShell = async () => (await request("/api/orchestration/shell")).json();
  assert.deepEqual((await readShell()).projects, []);
  assert.deepEqual(await writer.next("scratchAvailability"), { available: true });
  let projectId;
  for (let attempt = 0; attempt < 2; attempt++) {
    const requestId = randomUUID();
    writer.send("startScratch", undefined, undefined, requestId);
    const directory = await writer.next("workspace");
    const opened = await writer.next("scratchResult", (v) => v.requestId === requestId);
    assert.ok(opened.projectId, opened.error);
    projectId ??= opened.projectId;
    assert.equal(opened.projectId, projectId, "explicit retry reuses the canonical project");
    assert.deepEqual(directory, {
      projects: [{ id: projectId, title: "No project" }],
      threads: [],
      selectedThreadId: null,
    });
  }
  const [project] = (await readShell()).projects;
  const rpc = await openRpc(origin, request, () => {});
  const { providers } = await rpc("server.refreshProviders", {
    instanceId,
    cwd: project.workspaceRoot,
    refreshModels: true,
  });
  const replay = providers.find((provider) => provider.instanceId === instanceId);
  assert.ok(replay, "the disposable profile enables Replay");
  assert.ok(
    replay.models.some((model) => model.slug === "showcase"),
    "Replay model discovery failed with provider status " + replay.status,
  );
  writer.send("threadOptions", { projectId });
  const choices = await writer.next("threadOptions");
  assert.ok(
    choices.models.some(
      (option) => option.instanceId === instanceId && option.model === "showcase",
    ),
  );
  assert.equal((await readShell()).threads.length, 0, "opening a draft creates no thread");

  const prompt = "Run the recorded response in the scratch workspace.";
  const requestId = randomUUID();
  writer.send("createThread", {
    projectId,
    instanceId,
    model: "showcase",
    prompt,
    requestId,
    runtimeMode: "approval-required",
  });
  const created = await writer.next("threadCreated", (v) => v.requestId === requestId);
  assert.ok(created.threadId, created.error);
  const after = await writer.next("workspace");
  assert.equal(after.selectedThreadId, created.threadId);
  assert.equal(after.threads.length, 1);
  assert.equal(after.threads[0].projectId, projectId);
  await writer.next("chat", (messages) =>
    messages.some((message) => message.role === "user" && message.text === prompt),
  );
  await writer.next("approvals", (rows) => rows.some((row) => row.canRespond));
}
