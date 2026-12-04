import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { previewWorkspace } from "./preview.mjs";

const assert = NodeAssert;
const tick = () => new Promise((resolve) => queueMicrotask(resolve));
const tab = (tabId, threadId = "thread", runtime = "server") => ({
  tabId,
  threadId,
  runtime,
  navStatus: { _tag: "Idle" },
});
const control = { canOperate: true, controller: "you", generation: 3, dialog: null };

function harness(canOperate = true) {
  const calls = [];
  const events = [];
  const sockets = [];
  const inputs = [];
  let subscriptions;
  const abort = new AbortController();
  const service = previewWorkspace({
    origin: "https://example.test",
    threadId: "thread",
    signal: abort.signal,
    scopes: canOperate ? ["orchestration:read", "preview:operate"] : ["orchestration:read"],
    emit: (event, payload) => events.push([event, payload]),
    request: async (path, body) => {
      calls.push([path, body]);
      return { json: async () => ({ ticket: "media-ticket" }) };
    },
    rpc: async (method, payload, callback) => {
      calls.push([method, payload]);
      if (method === "preview.list")
        return {
          sessions: [tab("one"), tab("old", "thread", "desktop"), tab("foreign", "else")],
          serverEpoch: "server",
          revision: 1,
        };
      if (method === "subscribePreviewEvents") subscriptions = callback;
      if (method === "preview.open") return tab("new");
    },
    connect: (target, on) => {
      const socket = {
        target,
        on,
        closed: false,
        stop() {
          this.closed = true;
        },
        send(input) {
          inputs.push(input);
          return true;
        },
      };
      sockets.push(socket);
      return socket;
    },
  });
  const command = (action, value) => service({ action, viewId: "view", ...value });
  return {
    abort,
    calls,
    command,
    events,
    inputs,
    sockets,
    event: (change) => subscriptions(change),
  };
}

NodeTest.test("read-only preview lists hosted tabs and cannot open or send control", async () => {
  const h = harness(false);
  await h.command("view");
  assert.deepEqual(
    h.events.find(([kind]) => kind === "previewTabs")[1].tabs.map((entry) => entry.tabId),
    ["one"],
  );
  await h.command("attach", { tabId: "foreign" });
  assert.equal(h.sockets.length, 0);
  await h.command("open", { url: "https://example.test/demo" });
  assert.equal(
    h.calls.some(([method]) => method === "preview.open"),
    false,
  );
  await h.command("attach", { tabId: "one" });
  assert.equal(h.sockets[0].target.interactive, false);
  assert.equal(h.sockets[0].target.access.query.wsTicket, "media-ticket");
  assert.deepEqual(h.calls.at(-1), ["/api/auth/websocket-ticket/media", {}]);
  const { streamId } = h.events.findLast(([kind]) => kind === "previewActive")[1];
  h.sockets[0].on.onControl(control);
  await h.command("input", { streamId, generation: 3, input: { type: "takeControl" } });
  assert.deepEqual(h.inputs, []);
});

NodeTest.test(
  "opens in the server runtime, rejects stale or uncontrolled input, and coalesces JPEGs",
  async () => {
    const h = harness();
    await h.command("view");
    await h.command("open", { url: "https://example.test/demo" });
    assert.deepEqual(h.calls.find(([method]) => method === "preview.open")[1], {
      threadId: "thread",
      runtime: "server",
      url: "https://example.test/demo",
    });
    const { streamId } = h.events.findLast(([kind]) => kind === "previewActive")[1];
    const socket = h.sockets[0];
    socket.on.onConnectedChange(true);
    socket.on.onControl({ ...control, controller: "agent" });
    const input = { type: "navigate", url: "https://example.test/new" };
    await h.command("input", { streamId, generation: 3, input });
    assert.deepEqual(h.inputs, []);
    await h.command("input", { streamId, generation: 3, input: { type: "takeControl" } });
    socket.on.onControl(control);
    await h.command("input", { streamId, generation: 2, input });
    await h.command("input", { streamId, generation: 3, input });
    assert.deepEqual(h.inputs, [{ type: "takeControl" }, input]);

    for (const sample of [new Uint8Array([255, 216, 1]), new Uint8Array([255, 216, 2])]) {
      socket.on.onFrame(sample.buffer);
    }
    assert.equal(
      h.events.some(([kind]) => kind === "previewFrame"),
      false,
    );
    await h.command("frame", { streamId });
    const pulled = h.events.findLast(([kind]) => kind === "previewFrame")[1];
    assert.equal(pulled.jpeg, "/9gC");
    h.abort.abort();
    assert.ok(socket.closed);
  },
);

NodeTest.test(
  "refreshes a rejected media ticket once, but drops detached tab callbacks",
  async () => {
    const h = harness();
    await h.command("view");
    await h.command("attach", { tabId: "one" });
    const [previous] = h.sockets;
    previous.on.onUnauthorized();
    await tick();
    await tick();
    assert.equal(h.sockets.length, 2);
    previous.on.onFrame(new Uint8Array([255, 216, 1]).buffer);
    await h.command("hide");
    assert.equal(h.sockets[1].closed, true);
    const before = h.events.length;
    h.sockets[1].on.onConnectedChange(true);
    assert.equal(h.events.length, before);
  },
);
