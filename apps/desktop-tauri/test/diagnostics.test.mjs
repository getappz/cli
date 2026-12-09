import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodeTest from "node:test";
import * as NodeVM from "node:vm";

const page = NodeFS.readFileSync(new URL("../src/diagnostics.html", import.meta.url), "utf8");
const script = page.match(/<script>([\s\S]*?)<\/script>/)[1];

NodeTest.test("diagnostics stays still between manual refreshes", async () => {
  const elements = new Map();
  const intervals = [];
  let refresh;
  let logLine = "Initial log line";
  const getElementById = (id) => {
    if (!elements.has(id)) {
      elements.set(id, {
        style: {},
        addEventListener(event, handler) {
          if (id === "refresh" && event === "click") refresh = handler;
        },
      });
    }
    return elements.get(id);
  };

  await NodeVM.runInNewContext(script, {
    document: { getElementById },
    fetch: async () => ({
      ok: true,
      json: async () => ({
        sidecar: {},
        app: {},
        activation: {},
        preview: { tabs: [] },
        log: { path: "server.log", tail: [logLine] },
      }),
    }),
    setInterval: (handler) => intervals.push(handler),
  });
  await new Promise(setImmediate);
  NodeAssert.equal(getElementById("log").textContent, "Initial log line");

  logLine = "New log line";
  for (const interval of intervals) await interval();
  NodeAssert.equal(getElementById("log").textContent, "Initial log line");

  await refresh();
  NodeAssert.equal(getElementById("log").textContent, "New log line");
});
