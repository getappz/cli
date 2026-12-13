// Paired Node/Rust cases for a link whose calling agent runs below full access (`T3-Mode-Limit`),
// on disposable state. The only provider is a fixture Codex. Needs rustc.
//
//   node rust/app/tests/narrowed_link_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTest from "node:test";

import { linkSignIn } from "./fixtures/link_sign_in.mjs";
import { buildFixtureCodex, overHttp, withServer } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node narrowed_link_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-narrowed-link-"));
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();

const WRITES = ["t3_thread_interrupt", "t3_thread_launch", "t3_thread_send"];

function body(result) {
  if (result.rpcError) return { rejected: result.rpcError.message };
  const text = result.content?.[0]?.text ?? "";
  const parsed = result.structuredContent ?? (text.startsWith("{") ? JSON.parse(text) : { text });
  // Node names its error class beside the code; the comparison is the code and message.
  const { _tag: _, ...rest } = parsed;
  return rest;
}

async function cases(link, db) {
  const seen = {};
  const open = await link();
  const supervised = await link("approval-required/default");
  const planner = await link("full-access/plan");
  seen.listed = (await supervised.tools())
    .map(({ name }) => name)
    .filter((name) => WRITES.includes(name))
    .sort();

  const { project_id: projectId } = db.prepare("SELECT project_id FROM projection_projects").get();
  const modes = db.prepare(
    "SELECT runtime_mode, interaction_mode FROM orchestration_v2_projection_threads WHERE thread_id=?",
  );
  const launch = async (client, label, extra = {}) => {
    const result = body(
      await client.call("t3_thread_launch", {
        clientRequestId: label,
        projectId,
        title: label,
        modelSelection: { instanceId: "codex", model: "gpt-5.4" },
        ...extra,
      }),
    );
    seen[label] = result.threadId ? { ...modes.get(result.threadId) } : result;
    return result.threadId;
  };

  const full = await launch(open, "open");
  const own = await launch(supervised, "supervised, mode omitted");
  await launch(supervised, "supervised asks for full access", { runtimeMode: "full-access" });
  await launch(supervised, "supervised picks the agent's mode", {
    modelSelection: {
      instanceId: "codex",
      model: "gpt-5.4",
      options: [{ id: "_t3/session-mode", value: "yolo" }],
    },
  });
  await launch(planner, "planner, mode omitted");
  await launch(planner, "planner asks to leave plan", { interactionMode: "default" });

  for (const [label, client] of Object.entries({ supervised, planner })) {
    for (const [verb, name, extra] of [
      ["send", "t3_thread_send", { message: "hello" }],
      ["interrupt", "t3_thread_interrupt", {}],
      ["stop", "t3_thread_interrupt", { stop: true }],
    ]) {
      const result = body(await client.call(name, { threadId: full, ...extra }));
      seen[`${label} ${verb}s a broader thread`] = result.message
        ? { code: result.code, message: result.message.replaceAll(full, "<thread>") }
        : result;
    }
  }
  seen["nothing reached the broader thread"] = db
    .prepare("SELECT count(*) AS count FROM orchestration_v2_projection_runs WHERE thread_id=?")
    .get(full).count;
  const sent = body(
    await supervised.call("t3_thread_send", { threadId: own, message: "[answer] hello" }),
  );
  seen["supervised sends to its own thread"] = sent.message ? sent : "accepted";
  return seen;
}

async function run(native) {
  const settings = () => ({
    linkedEnvironmentsEnabled: true,
    providerInstances: {
      codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
    },
  });
  let seen;
  await withServer(native, { scratch, settings }, async ({ origin, state }) => {
    using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
    db.exec("PRAGMA busy_timeout=5000");
    const link = async (limit) => {
      const post = overHttp({
        url: origin + "/mcp",
        http_headers: {
          authorization: "Bearer " + (await linkSignIn(origin, db, "full-access")),
          ...(limit ? { "t3-mode-limit": limit } : {}),
        },
      });
      await post("initialize", {
        protocolVersion: "2025-06-18",
        capabilities: {},
        clientInfo: { name: "narrowed link parity", version: "1" },
      });
      return {
        tools: async () => (await post("tools/list", {})).result.tools,
        call: async (name, args) => {
          const data = await post("tools/call", { name, arguments: args });
          return data.error ? { isError: true, rpcError: data.error } : data.result;
        },
      };
    };
    seen = await cases(link, db);
  });
  return seen;
}

for (const [name, native] of [
  ["node", undefined],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && selected !== name) continue;
  await NodeTest.test(`${name} narrowed link`, { timeout: 300_000 }, async () => {
    outcomes.set(name, await run(native));
    console.log(name, JSON.stringify(outcomes.get(name), null, 1));
  });
}

await NodeTest.test("a narrowed link is held to its limits the same way", (context) => {
  if (outcomes.size < 2) return context.skip("one side was not run");
  NodeAssert.deepEqual(outcomes.get("rust"), outcomes.get("node"));
});

await NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
