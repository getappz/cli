import * as NodeTest from "node:test";
import * as NodeAssert from "node:assert/strict";
import { pinnedRows, togglePin } from "./pins.mjs";
NodeTest.test(
  "pinning prepends an accessible active thread and rejects obsolete or read-only actions",
  async () => {
    const p = {
      id: "p",
      projectId: "proj",
      title: "Pinned",
      createdAt: "2026-01-01",
      pinnedAt: "2026-02-01",
      pinOrderKey: "m",
    };
    const a = { ...p, id: "a", pinnedAt: null, pinOrderKey: null };
    const shell = async () => ({ threads: [p, a] });
    const req = { threadId: "a", projectId: "proj", pinned: false };
    const calls = [];
    const rpc = (method, cmd) => {
      calls.push(cmd);
      NodeAssert.equal(method, "orchestration.dispatchCommand");
    };
    await NodeAssert.rejects(togglePin(req, "r", false, shell, rpc));
    await NodeAssert.rejects(togglePin({ ...req, threadId: "p" }, "r", true, shell, rpc));
    await togglePin(req, "r", true, shell, rpc);
    NodeAssert.ok(calls[0].orderKey < p.pinOrderKey);
    NodeAssert.equal(calls[0].type, "thread.pin");
    await togglePin({ ...req, threadId: "p", pinned: true }, "s", true, shell, rpc);
    NodeAssert.equal(calls[1].type, "thread.unpin");
    NodeAssert.deepEqual(
      pinnedRows([a, p, { ...p, id: "settled", settledOverride: "settled" }]).map((t) => t.id),
      ["p"],
    );
  },
);
