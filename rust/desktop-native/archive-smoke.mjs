import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";

const assert = NodeAssert;
const { randomUUID } = NodeCrypto;

export async function verifyArchive({ launch, threadId, projectId, title, messages }) {
  const reader = launch(false);
  const operator = launch(true);
  async function list(bridge) {
    const id = randomUUID();
    bridge.send("archivedThreads", {}, null, id);
    return (await bridge.next("archivedThreads", (v) => v.requestId === id)).rows;
  }
  async function change(bridge, action, row) {
    const id = randomUUID();
    bridge.send(action, row, null, id);
    return bridge.next("archiveResult", (v) => v.requestId === id);
  }
  try {
    for (const bridge of [reader, operator]) {
      await bridge.next("ready");
      await bridge.next("workspace");
    }
    const rename = async (bridge, original, title) => {
      const id = randomUUID();
      bridge.send("renameThread", { threadId, original, title }, null, id);
      return bridge.next("renameResult", (v) => v.requestId === id);
    };
    const pin = async (bridge, pinned) => {
      const id = randomUUID();
      bridge.send("togglePin", { threadId, projectId, pinned }, null, id);
      return bridge.next("pinResult", (v) => v.requestId === id);
    };
    assert.equal((await pin(reader, false)).ok, false);
    assert.equal((await pin(operator, false)).ok, true);
    assert.equal((await pin(operator, false)).ok, false);
    reader.send("refresh");
    const state = await reader.next("pinnedThreads", (v) => v.ids.includes(threadId));
    assert.equal(state.rows.find((row) => row.id === threadId).title, title);
    assert.equal((await pin(operator, true)).ok, true);
    const edited = "Renamed native thread";
    assert.ok((await rename(reader, title, edited)).error);
    assert.equal((await rename(operator, title, edited)).error, undefined);
    assert.ok((await rename(operator, title, "Stale edit")).error);
    reader.send("refresh");
    assert.equal(
      (await reader.next("workspace")).threads.find((t) => t.id === threadId).title,
      edited,
    );
    assert.equal((await rename(operator, edited, title)).error, undefined);
    const before = await messages(threadId);
    assert.ok(before.length > 0, "archive an existing conversation");
    const target = { threadId, projectId, title };
    assert.equal((await change(reader, "archiveThread", target)).ok, false);
    operator.send("select", threadId);
    await operator.next("workspace", (w) => w.selectedThreadId === threadId);
    const archived = await change(operator, "archiveThread", target);
    assert.equal(archived.ok, true);
    assert.equal(archived.wasSelected, true);
    assert.ok(archived.archivedRow.archivedAt);
    const row = (await list(reader)).find((t) => t.threadId === threadId);
    assert.equal(row.projectId, projectId);
    assert.equal((await change(reader, "restoreThread", row)).ok, false);
    assert.equal(
      (await change(operator, "restoreThread", { ...row, archivedAt: "obsolete archive" })).ok,
      false,
    );
    assert.equal((await change(operator, "restoreThread", row)).ok, true);
    assert.ok(!(await list(reader)).some((t) => t.threadId === threadId));
    operator.send("select", threadId);
    await operator.next("workspace", (w) => w.selectedThreadId === threadId);
    assert.deepEqual(await messages(threadId), before);
  } finally {
    await Promise.all([reader.stop(), operator.stop()]);
  }
}
