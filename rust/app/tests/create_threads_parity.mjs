// Paired Node/Rust cases for `create_threads`, called as a thread over disposable state. The only
// provider is a fixture Codex that hands the test the thread's MCP server. Needs rustc.
//
//   node rust/app/tests/create_threads_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTest from "node:test";
import * as NodeUtil from "node:util";

import { withParent } from "./fixtures/paired_parent.mjs";
import { buildFixtureCodex, waitFor } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node create_threads_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-create-threads-"));
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();
NodeTest.after(() =>
  NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }),
);

const settings = (home) => ({
  providerInstances: {
    codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
    off: { driver: "codex", enabled: false, config: { binaryPath: codex } },
    // Each names a CLI that is not there.
    ...Object.fromEntries(
      ["pi", "opencode", "muse"].map((driver) => [
        "no-" + driver,
        { driver, enabled: true, config: { binaryPath: NodePath.join(home, "no-" + driver) } },
      ]),
    ),
  },
});

function failure(result) {
  const text = result.content?.[0]?.text ?? "";
  const body = result.structuredContent ?? (text.startsWith("{") ? JSON.parse(text) : {});
  // A schema refusal carries no code, and each server words it its own way.
  return body.code === undefined ? "rejected" : { code: body.code, message: body.message };
}

/** What a caller sees of a result, without generated ids. */
function outcome(result) {
  if (result.rpcError) return "rejected";
  if (result.isError) return failure(result);
  return result.structuredContent.threads.map(({ threadId: _, link: __, runId, ...rest }) => ({
    ...rest,
    ran: runId !== null,
  }));
}

async function cases({ agent, db }) {
  const seen = {};
  seen.listed = (await agent.tools()).some(({ name }) => name === "create_threads");
  const args = {
    clientRequestId: "one",
    threads: [
      {},
      { title: "Named", runtimeMode: "approval-required", interactionMode: "plan" },
      { prompt: "Go\nmore" },
      { prompt: "x".repeat(100), target: { driverKind: "codex", model: "gpt-5.4" } },
    ],
  };
  const first = await agent.call("create_threads", args);
  // A prompted thread's run status at return depends on timing; the replay reads it once settled.
  seen.created = outcome(first).map((thread) =>
    thread.ran ? { ...thread, status: undefined } : thread,
  );
  const started = db.prepare(
    "SELECT count(*) AS count FROM orchestration_v2_projection_runs WHERE thread_id<>'parent' AND status='running'",
  );
  await waitFor(
    () => started.get().count === 2,
    () => "The prompted threads did not start",
  );
  const replay = await agent.call("create_threads", args);
  seen.replayed = outcome(replay);
  const ids = (result) => result.structuredContent?.threads.map(({ threadId }) => threadId);
  seen["replay kept ids"] = NodeUtil.isDeepStrictEqual(ids(first), ids(replay));

  for (const [label, target] of Object.entries({
    "unknown instance": { providerInstanceId: "absent" },
    "disabled instance": { providerInstanceId: "off" },
    "missing Pi": { providerInstanceId: "no-pi" },
    "missing OpenCode": { providerInstanceId: "no-opencode" },
    "missing Muse": { providerInstanceId: "no-muse" },
    "unknown model": { model: "nope" },
    "unknown driver": { driverKind: "nothing" },
    "driver of another instance": { providerInstanceId: "codex", driverKind: "pi" },
    "unknown option": { options: { nope: "1" } },
    "bad option value": { options: { reasoningEffort: "nope" } },
  })) {
    seen[label] = outcome(await agent.call("create_threads", { threads: [{ target }] }));
  }
  seen["broader runtime"] = outcome(
    await agent.call("create_threads", { threads: [{ runtimeMode: "full-access" }] }),
  );
  // Node's schema refuses these before the tool runs, so only the refusal compares.
  for (const [label, count] of [
    ["no threads", 0],
    ["too many threads", 21],
  ]) {
    const result = await agent.call("create_threads", {
      threads: Array.from({ length: count }, () => ({})),
    });
    seen[label] = Boolean(result.isError);
  }
  seen["partial failure"] = outcome(
    await agent.call("create_threads", {
      clientRequestId: "two",
      threads: [{ title: "Kept" }, { runtimeMode: "full-access" }],
    }),
  );

  seen.records = db
    .prepare(
      `SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id<>'parent'`,
    )
    .all()
    .map(({ payload_json }) => JSON.parse(payload_json))
    .map((thread) => ({
      title: thread.title,
      renamed: thread.titleRenamed ?? false,
      runtimeMode: thread.runtimeMode,
      interactionMode: thread.interactionMode,
      branch: thread.branch,
      worktreePath: thread.worktreePath,
      createdBy: thread.createdBy,
      creationSource: thread.creationSource,
      parent: thread.lineage.parentThreadId,
    }))
    .sort((left, right) => left.title.localeCompare(right.title));
  seen.timeline = db
    .prepare(
      `SELECT payload_json FROM orchestration_v2_projection_turn_items
        WHERE thread_id='parent' AND type='thread_created' ORDER BY ordinal`,
    )
    .all()
    .map(({ payload_json }) => JSON.parse(payload_json))
    .map((item) => ({
      title: item.title,
      status: item.status,
      model: item.targetModel,
      instance: item.targetProviderInstanceId,
      ran: item.targetRunId !== null,
    }));
  return seen;
}

for (const [name, native] of [
  ["node", undefined],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && selected !== name) continue;
  NodeTest.test(name + " create_threads", { timeout: 600_000 }, () =>
    withParent(native, { scratch, settings }, async (parent) => {
      const seen = await cases(parent);
      outcomes.set(name, seen);
      NodeAssert.equal(seen.listed, true);
      NodeAssert.equal(seen.created.length, 4, JSON.stringify(seen.created));
      if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
    }),
  );
}

NodeTest.test("Node and Rust decided alike", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  const differences = Object.keys(node)
    .filter((label) => !NodeUtil.isDeepStrictEqual(node[label], rust[label]))
    .map((label) => ({ label, node: node[label], rust: rust[label] }));
  NodeAssert.deepEqual(differences, []);
});
