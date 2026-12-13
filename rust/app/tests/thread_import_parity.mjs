// Paired Node/Rust cases for `t3_thread_import`, called over a real link sign-in on disposable
// state. The only provider is a fixture Codex. Needs rustc.
//
//   node rust/app/tests/thread_import_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTest from "node:test";
import * as NodeUtil from "node:util";

import { linkSignIn } from "./fixtures/link_sign_in.mjs";
import { buildFixtureCodex, overHttp, waitFor, withServer } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node thread_import_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-thread-import-"));
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();
NodeTest.after(() =>
  NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }),
);

async function withLink(native, run) {
  const settings = () => ({
    linkedEnvironmentsEnabled: true,
    providerInstances: {
      codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
    },
  });
  await withServer(native, { scratch, settings }, async ({ origin, state }) => {
    using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
    db.exec("PRAGMA busy_timeout=5000");
    const link = async (access) => {
      const post = overHttp({
        url: origin + "/mcp",
        http_headers: { authorization: "Bearer " + (await linkSignIn(origin, db, access)) },
      });
      await post("initialize", {
        protocolVersion: "2025-06-18",
        capabilities: {},
        clientInfo: { name: "thread import parity", version: "1" },
      });
      return {
        call: async (args) => {
          const data = await post("tools/call", { name: "t3_thread_import", arguments: args });
          return data.error ? { isError: true, rpcError: data.error } : data.result;
        },
        tools: async () => (await post("tools/list", {})).result.tools,
      };
    };
    await run({ ...(await link("full-access")), link, db });
  });
}

/** What a caller sees of a result, without generated run ids. */
function outcome(result) {
  if (result.rpcError) return "rejected";
  const text = result.content?.[0]?.text ?? "";
  const body = result.structuredContent ?? (text.startsWith("{") ? JSON.parse(text) : {});
  if (result.isError) {
    // A schema refusal carries no code, and each server words it its own way.
    return body.code === undefined ? "rejected" : { code: body.code, message: body.message };
  }
  const { runId, projectId: _, ...rest } = body;
  return { ...rest, ran: runId !== null };
}

async function cases({ call, tools, link, db }) {
  const seen = {};
  seen.listed = (await tools()).some(({ name }) => name === "t3_thread_import");
  const { project_id: projectId } = db.prepare("SELECT project_id FROM projection_projects").get();
  const request = (handoffId, extra = {}) => ({
    source: { environmentId: "elsewhere", threadId: "thread-there", handoffId },
    projectId,
    title: "Moved " + handoffId,
    modelSelection: { instanceId: "codex", model: "gpt-5.4" },
    messages: [
      { role: "user", text: "Fix it", createdAt: "2026-01-02T03:04:05.000Z" },
      { role: "assistant", text: "Done", createdAt: "2026-01-02T03:05:00.000Z" },
    ],
    ...extra,
  });

  // The thread id derives from the source, so both servers must name it alike.
  seen.created = outcome(await call(request("quiet")));
  seen.replayed = outcome(await call(request("quiet")));
  seen.narrowed = outcome(
    await call(
      request("narrow", {
        runtimeMode: "approval-required",
        interactionMode: "plan",
        messages: [],
      }),
    ),
  );
  const prompted = request("prompted", { continuationPrompt: "Carry on" });
  const first = await call(prompted);
  seen.prompted = outcome(first);
  const again = await call(prompted);
  seen["prompted replay"] = outcome(again);
  seen["replay kept the run"] = again.structuredContent?.runId === first.structuredContent?.runId;
  await waitFor(
    () =>
      db
        .prepare(
          "SELECT count(*) AS count FROM orchestration_v2_projection_runs WHERE status='running'",
        )
        .get().count === 1,
    () => "The continuation did not start",
  );

  // A retry belongs to the link that made the import.
  const other = await link("full-access");
  seen["another link"] = outcome(await other.call(request("quiet")));
  const narrow = await link("auto-accept-edits");
  seen["narrow link listed"] = (await narrow.tools()).some(
    ({ name }) => name === "t3_thread_import",
  );
  seen["narrow link"] = outcome(await narrow.call(request("narrow-link")));
  seen["above the link"] = outcome(
    await narrow.call(request("above", { runtimeMode: "full-access" })),
  );
  const readOnly = await link("read-only");
  seen["read-only link listed"] = (await readOnly.tools()).some(
    ({ name }) => name === "t3_thread_import",
  );
  seen["read-only link"] = outcome(await readOnly.call(request("read-only")));

  for (const [label, extra] of Object.entries({
    "unknown project": { projectId: "absent" },
    "not a worktree": { worktreePath: NodeOS.tmpdir() },
    "bad date": { messages: [{ role: "user", text: "x", createdAt: "yesterday" }] },
  })) {
    seen[label] = outcome(await call(request(label, extra)));
  }
  // Node's schema refuses these before the tool runs, so only the refusal compares.
  for (const [label, extra] of Object.entries({
    "unknown runtime mode": { runtimeMode: "everything" },
    "blank title": { title: "  " },
    "bad role": {
      messages: [{ role: "system", text: "x", createdAt: "2026-01-02T03:04:05.000Z" }],
    },
  })) {
    seen[label] = Boolean((await call(request(label, extra))).isError);
  }

  seen.threads = db
    .prepare("SELECT payload_json FROM orchestration_v2_projection_threads ORDER BY thread_id")
    .all()
    .map(({ payload_json }) => JSON.parse(payload_json))
    .map((thread) => ({
      id: thread.id,
      title: thread.title,
      runtimeMode: thread.runtimeMode,
      interactionMode: thread.interactionMode,
      branch: thread.branch,
      worktreePath: thread.worktreePath,
      createdBy: thread.createdBy,
      creationSource: thread.creationSource,
      historyOrigin: thread.historyOrigin,
      linked: thread.linkOrigin !== undefined,
      parent: thread.lineage.parentThreadId,
    }));
  const rows = (table) =>
    db
      .prepare(`SELECT payload_json FROM ${table} WHERE thread_id LIKE 'thread:import:%'`)
      .all()
      .map(({ payload_json }) => JSON.parse(payload_json));
  seen.messages = rows("orchestration_v2_projection_messages")
    .filter((message) => message.runId === null || message.id.endsWith(":continue"))
    .map((message) => ({
      id: message.id,
      role: message.role,
      text: message.text,
      createdBy: message.createdBy,
      creationSource: message.creationSource,
      ran: message.runId !== null,
      sender: message.linkedSender ?? null,
    }))
    .sort((left, right) => left.id.localeCompare(right.id));
  seen.history = rows("orchestration_v2_projection_turn_items")
    .filter((item) => item.runId === null)
    .map((item) => ({
      id: item.id,
      type: item.type,
      ordinal: item.ordinal,
      status: item.status,
      text: item.text,
      messageId: item.messageId,
    }))
    .sort((left, right) => left.id.localeCompare(right.id));
  return seen;
}

for (const [name, native] of [
  ["node", undefined],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && selected !== name) continue;
  NodeTest.test(name + " t3_thread_import", { timeout: 600_000 }, () =>
    withLink(native, async (link) => {
      const seen = await cases(link);
      outcomes.set(name, seen);
      if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
      NodeAssert.equal(seen.listed, true);
      NodeAssert.equal(seen.created.created, true, JSON.stringify(seen.created));
      NodeAssert.equal(seen.prompted.ran, true, JSON.stringify(seen.prompted));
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
