// Paired Node/Rust cases for the sending side of a thread move: `threadHandoff.options` and the
// MCP `t3_thread_handoff` request card, against one linked environment: Node, or the Rust binary
// with PEER=rust. Needs git and rustc.
//
//   node rust/app/tests/handoff_send_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTest from "node:test";

import { withParent } from "./fixtures/paired_parent.mjs";
import { buildFixtureCodex, waitFor, withServer } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node handoff_send_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-handoff-send-"));
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();

/** Settings for a server whose workspace is a checkout of the same repository as its peer's. */
const settings = (home) => {
  const workspace = NodePath.join(home, "workspace");
  const git = (...args) =>
    NodeChildProcess.execFileSync("git", ["-C", workspace, ...args], { stdio: "ignore" });
  git("init", "--quiet", "--initial-branch=main");
  git("config", "user.email", "test@example.invalid");
  git("config", "user.name", "Test");
  git("config", "commit.gpgsign", "false");
  git("commit", "--quiet", "--allow-empty", "-m", "initial");
  git("remote", "add", "origin", "https://GitHub.com/Acme/Handoff.git");
  return {
    linkedEnvironmentsEnabled: true,
    providerInstances: {
      codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
    },
  };
};

async function cases({ agent, state, ui, endTurn }, peer, name) {
  using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=5000");
  const rpc = async (tag, payload) => {
    const exit = await ui(tag, payload);
    if (exit._tag === "Success") return exit.value;
    const { _tag, reason, message } = exit.cause[0].error ?? {};
    return { error: _tag, reason, message };
  };
  const scrub = (value) =>
    JSON.parse(
      JSON.stringify(value)
        .replaceAll(peer.projectId, "PEER_PROJECT")
        .replaceAll(peer.environmentId, "PEER"),
    );
  const options = async (threadId = "parent") =>
    scrub(await rpc("threadHandoff.options", { threadId }));
  const ask = async (args) => {
    const result = await agent.call("t3_thread_handoff", args);
    if (result.rpcError) return "rejected";
    const body = result.structuredContent ?? JSON.parse(result.content[0].text);
    return scrub(result.isError ? { code: body.code, message: body.message } : body);
  };
  const cards = () =>
    scrub(
      db
        .prepare(
          "SELECT status,payload_json FROM orchestration_v2_projection_turn_items WHERE type='handoff_request' ORDER BY ordinal",
        )
        .all()
        .map(({ status, payload_json }) => {
          const card = JSON.parse(payload_json);
          return {
            row: status,
            status: card.status,
            title: card.title,
            handoffStatus: card.handoffStatus,
            environmentId: card.environmentId ?? null,
            label: card.label ?? null,
            projectId: card.projectId ?? null,
            continuationPrompt: card.continuationPrompt ?? null,
            completed: card.completedAt !== null,
          };
        }),
    );

  const seen = {};
  seen.listed = (await agent.tools()).some(({ name }) => name === "t3_thread_handoff");
  seen.unknownThread = await options("nowhere");
  seen.noLinks = await options();
  seen.askUnlinked = await ask({});
  const linked = await rpc("peerLinks.link", {
    url: peer.origin,
    pairingCode: peer.pairingCode(),
    access: "full-access",
  });
  NodeAssert.equal(linked.environmentId, peer.environmentId, JSON.stringify(linked));
  seen.matched = await options();
  seen.askNamed = await ask({
    environmentId: peer.environmentId,
    projectId: peer.projectId,
    continuationPrompt: "  Finish the tests  ",
  });
  seen.cards = cards();

  // Uncommitted work on a branch of its own goes with the thread.
  const workspace = NodePath.join(state, "..", "workspace");
  NodeChildProcess.execFileSync("git", [
    "-C",
    workspace,
    "switch",
    "--quiet",
    "-c",
    "work-" + name,
  ]);
  await NodeFSP.writeFile(NodePath.join(workspace, "note.txt"), "unfinished");
  const start = async (payload) =>
    scrub(await rpc("threadHandoff.start", { threadId: "parent", ...payload }));
  const environmentId = peer.environmentId;
  const thread = () =>
    JSON.parse(
      db
        .prepare(
          "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id='parent'",
        )
        .get().payload_json,
    );
  seen.startUnlinked = await start({ environmentId: "elsewhere" });
  seen.startBusy = await start({ environmentId });
  seen.startNoCard = await start({ environmentId, turnItemId: "turn-item:none" });
  const card = db
    .prepare(
      "SELECT turn_item_id FROM orchestration_v2_projection_turn_items WHERE type='handoff_request' AND status='waiting'",
    )
    .get().turn_item_id;
  const accepted = await start({ environmentId, turnItemId: card });
  seen.accepted = {
    state: accepted.state ?? accepted,
    projectId: accepted.projectId,
    continuationPrompt: accepted.continuationPrompt,
  };
  seen.startAgain = await start({ environmentId });
  await endTurn();
  const departed = await waitFor(
    () => {
      const { handoff } = thread();
      return ["departed", "failed"].includes(handoff?.state) ? handoff : undefined;
    },
    () => "The thread did not move: " + JSON.stringify(thread().handoff),
  );
  seen.departed = { state: departed.state, lastError: departed.lastError ?? null };
  seen.acceptedCard = cards().at(-1);
  seen.startDeparted = await start({ environmentId });
  const sent = await ui("orchestration.dispatchCommand", {
    type: "message.dispatch",
    commandId: "after-move",
    threadId: "parent",
    messageId: "after-move",
    text: "Still here?",
    attachments: [],
    createdBy: "user",
    creationSource: "web",
    dispatchMode: { type: "start_immediately" },
  });
  seen.sendRefused = sent._tag === "Failure";
  if (departed.state === "departed") {
    using there = new NodeSqlite.DatabaseSync(peer.database, { readOnly: true });
    there.exec("PRAGMA busy_timeout=5000");
    const moved = JSON.parse(
      there
        .prepare("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?")
        .get(departed.threadId).payload_json,
    );
    seen.moved = {
      title: moved.title,
      runtimeMode: moved.runtimeMode,
      branch: moved.branch?.replace(name, "SERVER") ?? null,
      note: await NodeFSP.readFile(NodePath.join(moved.worktreePath, "note.txt"), "utf8"),
      messages: there
        .prepare(
          "SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id=? ORDER BY rowid",
        )
        .all(departed.threadId)
        .map((row) => JSON.parse(row.payload_json))
        .map((message) => [message.role, message.text]),
    };
  }
  return seen;
}

const peerBinary = process.env.PEER === "rust" ? NodePath.resolve(binary) : undefined;
await withServer(peerBinary, { scratch, settings }, async (server) => {
  const descriptor = await (await fetch(server.origin + "/.well-known/t3/environment")).json();
  using db = new NodeSqlite.DatabaseSync(NodePath.join(server.state, "statev2.sqlite"), {
    readOnly: true,
  });
  db.exec("PRAGMA busy_timeout=5000");
  const peer = {
    database: NodePath.join(server.state, "statev2.sqlite"),
    origin: server.origin,
    environmentId: descriptor.environmentId,
    projectId: db.prepare("SELECT project_id FROM projection_projects").get().project_id,
    pairingCode: () => server.cli("pair").match(new RegExp("^Token: (.+)$", "m"))[1].trim(),
  };

  for (const [name, native] of [
    ["node", undefined],
    ["rust", NodePath.resolve(binary)],
  ]) {
    if (selected && selected !== name) continue;
    await NodeTest.test(name + " handoff send", { timeout: 300_000 }, () =>
      withParent(native, { scratch, settings, scopes: ["access:write"] }, async (parent) => {
        const seen = await cases(parent, peer, name);
        outcomes.set(name, seen);
        if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
        NodeAssert.deepEqual(seen.noLinks, { options: [] });
        NodeAssert.equal(seen.matched.options[0].projectId, "PEER_PROJECT");
        NodeAssert.equal(seen.askNamed.state, "proposed");
        NodeAssert.equal(seen.departed.state, "departed", seen.departed.lastError);
        NodeAssert.equal(seen.moved.note, "unfinished");
        NodeAssert.ok(seen.sendRefused);
        NodeAssert.deepEqual(
          seen.cards.map((card) => card.handoffStatus),
          ["cancelled", "pending"],
        );
      }),
    );
  }
});

NodeTest.test("Node and Rust decided alike", { skip: selected !== undefined }, () => {
  NodeAssert.deepEqual(outcomes.get("rust"), outcomes.get("node"));
});

// Not an `after` hook: it would run between the two servers, with the second one still to start.
await NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
