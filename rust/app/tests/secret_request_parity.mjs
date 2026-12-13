// Paired Node/Rust cases for `request_secret` and `secrets.answerRequest`: a card asked by a
// running thread, answered from the UI, and what reaches the agent. Needs rustc.
//
//   node rust/app/tests/secret_request_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTest from "node:test";

import { withParent } from "./fixtures/paired_parent.mjs";
import { buildFixtureCodex, waitFor } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node secret_request_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-secret-"));
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();
NodeTest.after(() =>
  NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }),
);

const settings = () => ({
  providerInstances: {
    codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
  },
});

async function cases({ agent, db, ui, endTurn }) {
  const seen = {};
  seen.listed = (await agent.tools()).some(({ name }) => name === "request_secret");
  const cards = () =>
    db
      .prepare(
        `SELECT status,payload_json FROM orchestration_v2_projection_turn_items
          WHERE thread_id='parent' AND type='secret_request' ORDER BY ordinal`,
      )
      .all()
      .map(({ status, payload_json }) => ({ ...JSON.parse(payload_json), row: status }));
  const body = (result) => {
    if (result.rpcError) return "rejected";
    if (result.structuredContent) return result.structuredContent;
    const text = result.content?.[0]?.text ?? "";
    return text.startsWith("{") ? JSON.parse(text) : text;
  };
  const refusal = (result) => {
    const value = body(result);
    return value?.code === undefined ? "rejected" : { code: value.code, message: value.message };
  };
  const card = ({ row, secretStatus, label, reason, delivery, fields, url }) => ({
    row,
    secretStatus,
    label,
    reason,
    delivery,
    fields,
    url,
  });
  let asked = 0;
  /** Asks, answers the card from the UI, and returns the tool result. */
  const ask = async (args, answer) => {
    const pending = agent.call("request_secret", { label: "Token", reason: "To test", ...args });
    asked += 1;
    await waitFor(
      () => cards().length === asked,
      () => "No card: " + JSON.stringify(cards()),
    );
    const open = cards()[asked - 1];
    const reply = (value) =>
      ui("secrets.answerRequest", { threadId: "parent", turnItemId: open.id, answer: value });
    const tag = async (value) => {
      const exit = await reply(value);
      return exit._tag === "Success" ? "Success" : exit.cause[0].error?.reason;
    };
    const exits = [];
    for (const value of answer) exits.push(await tag(value));
    const result = body(await pending);
    return { open: card(open), exits, result, closed: card(cards()[asked - 1]) };
  };
  const contents = (file) => NodeFSP.readFile(file, "utf8");

  const file = await ask({ delivery: "file", url: "https://example.com/token" }, [
    { type: "save", values: { other: "x" } },
    // No such secret provider: the card stays open.
    { type: "reference", reference: { provider: "nowhere", reference: "op://v/i/f" } },
    { type: "save", secret: " hunter2 " },
    { type: "decline" },
  ]);
  file.result = { ...file.result, file: await contents(file.result.file) };
  seen.file = file;

  const fields = await ask(
    {
      fields: [
        { name: "email", label: "Email", secret: false },
        { name: "password", label: "Password" },
      ],
    },
    [{ type: "save", values: { email: "a@b.test", password: "pw" } }],
  );
  fields.result = {
    status: fields.result.status,
    email: await contents(fields.result.files.email),
    password: await contents(fields.result.files.password),
  };
  seen.fields = fields;

  const ref = await ask({}, [{ type: "save", secret: "by-ref" }]);
  ref.result.secretRef = /^secret-ref:[0-9a-f]{32}$/.test(ref.result.secretRef);
  seen.ref = ref;

  seen.declined = await ask({}, [{ type: "decline" }]);
  seen.timedOut = await ask({ timeoutMs: 1000 }, []);

  const pasted = async () =>
    body(
      await agent.call("request_secret", {
        label: "Token",
        reason: "Pasted",
        value: "pasted-value",
        clientRequestId: "paste",
      }),
    );
  const first = await pasted();
  seen.pasted = {
    status: first.status,
    value: await contents(first.file),
    retried: (await pasted()).file === first.file,
    cards: cards().length === asked,
  };

  seen.refused = [];
  for (const extra of [
    { fields: [{ name: "a", label: "A" }], delivery: "secretRef" },
    { value: "v", delivery: "secretRef" },
  ])
    seen.refused.push(
      refusal(await agent.call("request_secret", { label: "Token", reason: "No", ...extra })),
    );
  // Node's schema refuses this before the tool runs; Rust's tool does.
  const page = await agent.call("request_secret", {
    label: "Token",
    reason: "No",
    url: "file:///etc/passwd",
  });
  seen.badPage = Boolean(page.rpcError ?? page.isError);
  seen.unknownCard = (
    await ui("secrets.answerRequest", {
      threadId: "parent",
      turnItemId: "absent",
      answer: { type: "decline" },
    })
  ).cause?.[0].error?.reason;
  const open = agent.call("request_secret", { label: "Token", reason: "Left open" });
  await waitFor(
    () => cards().length === asked + 1,
    () => "No card: " + JSON.stringify(cards()),
  );
  await endTurn();
  seen.turnEnded = { result: body(await open), closed: card(cards()[asked]) };
  return seen;
}

for (const [name, native] of [
  ["node", undefined],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && selected !== name) continue;
  NodeTest.test(name + " request_secret", { timeout: 300_000 }, () =>
    withParent(native, { scratch, settings }, async (parent) => {
      const seen = await cases(parent);
      outcomes.set(name, seen);
      if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
      NodeAssert.equal(seen.listed, true);
      NodeAssert.equal(seen.file.result.file, "hunter2");
      NodeAssert.equal(seen.fields.result.password, "pw");
      NodeAssert.equal(seen.declined.result.status, "declined");
      NodeAssert.equal(seen.timedOut.result.status, "timed_out");
    }),
  );
}

/** A ref spent by `t3_mcp_server_update`, which needs a full-access caller. */
async function spendCase({ agent, db, ui, state }) {
  const pending = agent.call("request_secret", { label: "Token", reason: "For a server" });
  const open = () =>
    db
      .prepare(
        `SELECT turn_item_id FROM orchestration_v2_projection_turn_items
          WHERE thread_id='parent' AND type='secret_request'`,
      )
      .get();
  await waitFor(open, () => "No card");
  await ui("secrets.answerRequest", {
    threadId: "parent",
    turnItemId: open().turn_item_id,
    answer: { type: "save", secret: "spend-me" },
  });
  const parse = (result) => {
    const text = result.content?.[0]?.text ?? "";
    return result.structuredContent ?? (text.startsWith("{") ? JSON.parse(text) : text);
  };
  const { secretRef } = parse(await pending);
  const update = async (name) => {
    const result = await agent.call("t3_mcp_server_update", {
      name,
      server: { command: "tool", env: { TOKEN: { secretRef, prefix: "Bearer " } } },
    });
    return result.isError ? parse(result).message : parse(result);
  };
  const saved = await update("first");
  const again = await update("second");
  const files = await NodeFSP.readdir(NodePath.join(state, "secrets"));
  const values = await Promise.all(
    files
      .filter((file) => file.startsWith("mcp-env-"))
      .map((file) => NodeFSP.readFile(NodePath.join(state, "secrets", file), "utf8")),
  );
  const settingsText = await NodeFSP.readFile(NodePath.join(state, "settings.json"), "utf8");
  return { saved, again, values, plain: settingsText.includes("spend-me") };
}

for (const [name, native] of [
  ["node", undefined],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && selected !== name) continue;
  NodeTest.test(name + " secretRef spend", { timeout: 300_000 }, () =>
    withParent(native, { scratch, settings, runtimeMode: "full-access" }, async (parent) => {
      const seen = await spendCase(parent);
      outcomes.set("spend:" + name, seen);
      if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
      NodeAssert.deepEqual(seen.values, ["Bearer spend-me"]);
      NodeAssert.equal(seen.plain, false);
    }),
  );
}

NodeTest.test("Node and Rust decided alike", { skip: selected !== undefined }, () => {
  for (const scenario of ["", "spend:"])
    NodeAssert.deepEqual(outcomes.get(scenario + "rust"), outcomes.get(scenario + "node"));
});
