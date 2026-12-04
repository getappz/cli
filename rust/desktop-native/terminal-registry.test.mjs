import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { terminalRegistry } from "./terminal-registry.mjs";

const assert = NodeAssert;
const { test } = NodeTest;
const size = { rows: 24, cols: 80 };
const first = { threadId: "first", cwd: "/fixture", workspaceRoot: "/fixture", worktreePath: null };
const second = { ...first, threadId: "second" };

function setup(scopes, sessions = []) {
  const calls = [];
  const events = [];
  const listeners = new Set();
  const metadata = new Set();
  const rows = new Map();
  let pid = 100;
  const key = ({ threadId, terminalId }) => JSON.stringify([threadId, terminalId]);
  for (const row of sessions) rows.set(key(row), row);
  const state = (target) => rows.get(key(target));
  const notify = (type, row, extra) => {
    const event = {
      type,
      threadId: row.threadId,
      terminalId: row.terminalId,
      sequence: ++row.sequence,
      ...extra,
    };
    for (const item of listeners) if (item.key === key(row)) item.receive(event);
  };
  const subscribe = (set, listener, signal) => {
    set.add(listener);
    return new Promise((resolve) =>
      signal.addEventListener(
        "abort",
        () => {
          set.delete(listener);
          resolve();
        },
        { once: true },
      ),
    );
  };
  const rpc = async (rpcName, target, receive, signal) => {
    calls.push({ rpcName, target });
    if (rpcName === "subscribeTerminalMetadata") {
      receive({ type: "snapshot", terminals: [...rows.values()] });
      return subscribe(metadata, receive, signal);
    }
    let row = state(target);
    if (rpcName === "terminal.attach" || rpcName === "terminal.observe") {
      if (!row) {
        assert.equal(rpcName, "terminal.attach");
        assert.ok(target.cwd);
        row = {
          ...size,
          ...target,
          history: "",
          label: "",
          supportsConditionalWrites: true,
          status: "running",
          pid: ++pid,
          sequence: 0,
        };
        rows.set(key(row), row);
        for (const listener of metadata) listener({ type: "upsert", terminal: row });
      }
      const result = subscribe(listeners, { key: key(row), receive }, signal);
      receive({ type: "snapshot", snapshot: { ...row } });
      return result;
    }
    if (rpcName === "terminal.write") {
      row.history += target.data;
      notify("output", row, { data: target.data });
      return;
    }
    if (rpcName === "terminal.close") {
      if (row) notify("closed", row);
      rows.delete(key(target));
      for (const listener of metadata) listener({ type: "remove", ...target });
      return;
    }
    throw Error("Unexpected terminal RPC");
  };
  const registry = terminalRegistry(rpc, scopes, (kind, value, threadId) =>
    events.push({ kind, value, threadId }),
  );
  const command = (type, value, threadId = first.threadId, requestId = type) =>
    registry.handle({ type, value, threadId, requestId });
  const snapshot = () => events.findLast(({ kind }) => kind === "terminalSnapshot")?.value;
  const directory = () => events.findLast(({ kind }) => kind === "terminalDirectory")?.value;
  return { registry, command, calls, events, snapshot, directory, rows, notify, rpc };
}

const foreign = {
  ...size,
  ...first,
  terminalId: "other-owner",
  label: "Other client",
  pid: 29,
  sequence: 9,
  status: "running",
  history: "existing screen",
};

test("terminal tabs keep independent processes and replay the same screen on selection and reconnect", async () => {
  const { registry, command, events, snapshot, directory, calls, rows, notify, rpc } = setup(
    ["terminal:read", "terminal:operate"],
    [{ ...foreign }],
  );
  registry.select(first);
  assert.deepEqual(
    directory().terminals.map(({ terminalId, owned }) => [terminalId, owned]),
    [[foreign.terminalId, false]],
  );
  await command("terminalNew", size);
  const a = snapshot();
  assert.equal(a.requestId, "terminalNew");
  await command("terminalWrite", { terminalId: a.terminalId, data: ["A retained"] });
  await command("terminalNew", size);
  const b = snapshot();
  assert.notEqual(b.terminalId, a.terminalId);
  assert.notEqual(b.pid, a.pid);
  await command("terminalWrite", { terminalId: b.terminalId, data: ["B retained"] });
  await command("terminalSelect", { terminalId: a.terminalId });
  assert.equal(snapshot().history, "A retained");
  assert.equal(snapshot().pid, a.pid);
  const bState = [...rows.values()].find((row) => row.terminalId === b.terminalId);
  notify("output", bState, { data: "off-screen output" });
  assert.ok(events.every(({ value }) => value.data !== "off-screen output"));
  const writes = calls.filter(({ rpcName }) => rpcName === "terminal.write").length;
  await command("terminalWrite", { terminalId: b.terminalId, data: ["stale input"] });
  assert.equal(calls.filter(({ rpcName }) => rpcName === "terminal.write").length, writes);
  await command("terminalReconnect", { terminalId: a.terminalId });
  assert.equal(snapshot().requestId, "terminalReconnect");
  assert.equal(snapshot().pid, a.pid);
  assert.equal(snapshot().history, "A retained");
  const replay = events.findLastIndex(({ kind }) => kind === "terminalSnapshot");
  assert.ok(events.findLastIndex(({ kind }) => kind === "terminalActionResult") > replay);
  registry.select(second);
  assert.deepEqual(directory().terminals, []);
  registry.select(first);
  assert.equal(snapshot().pid, a.pid);
  await command("terminalClose", { terminalId: a.terminalId });
  assert.equal(snapshot().terminalId, b.terminalId);
  assert.equal(snapshot().history, "B retained");
  assert.equal(
    calls.find(({ rpcName }) => rpcName === "terminal.close").target.deleteHistory,
    true,
  );
  await registry.close();
  assert.deepEqual(
    [...rows.values()].map(({ terminalId, pid }) => [terminalId, pid]),
    [
      [foreign.terminalId, foreign.pid],
      [b.terminalId, b.pid],
    ],
  );
  const resumedEvents = [];
  const restarted = terminalRegistry(rpc, ["terminal:read"], (kind, value) =>
    resumedEvents.push({ kind, value }),
  );
  restarted.select(first);
  await restarted.handle({
    type: "terminalReconnect",
    threadId: first.threadId,
    value: { terminalId: b.terminalId },
    requestId: "same-server-new-bridge",
  });
  const resumed = resumedEvents.findLast(({ kind }) => kind === "terminalSnapshot").value;
  assert.equal(resumed.pid, b.pid);
  assert.equal(resumed.history, "B retained");
  assert.equal(calls.at(-1).rpcName, "terminal.observe");
  await restarted.close();
});

test("a read-only client observes an existing shell and cannot write, resize or claim ownership", async () => {
  const { registry, command, directory, snapshot, calls, events, rows, notify } = setup(
    ["terminal:read"],
    [{ ...foreign }],
  );
  registry.select(first);
  assert.equal(directory().canRead, true);
  assert.equal(directory().canOperate, false);
  await command("terminalSelect", { terminalId: foreign.terminalId, rows: 10, cols: 50 });
  assert.equal(snapshot().pid, foreign.pid);
  assert.equal(snapshot().history, "existing screen");
  assert.deepEqual(calls.at(-1), {
    rpcName: "terminal.observe",
    target: { threadId: first.threadId, terminalId: foreign.terminalId },
  });
  const row = [...rows.values()][0];
  notify("output", row, { data: "old replay", sequence: foreign.sequence });
  assert.ok(events.every(({ value }) => value.data !== "old replay"));
  await command("terminalWrite", { terminalId: foreign.terminalId, data: ["denied"] });
  await command("terminalResize", { terminalId: foreign.terminalId, rows: 10, cols: 50 });
  await command("terminalClose", { terminalId: foreign.terminalId });
  assert.deepEqual(
    calls.map(({ rpcName }) => rpcName),
    ["subscribeTerminalMetadata", "terminal.observe"],
  );
  await registry.close();
  assert.equal(rows.size, 1);
});

test("shutdown still closes the legacy session", async () => {
  const { registry, command, calls, rows } = setup(
    ["terminal:read", "terminal:operate"],
    [{ ...foreign }],
  );
  registry.select(first);
  await command("open", size);
  assert.equal(rows.size, 2);
  await registry.close();
  assert.equal(rows.size, 1);
  assert.notEqual(calls.at(-1).target.terminalId, foreign.terminalId);
  assert.equal(calls.at(-1).rpcName, "terminal.close");
});
