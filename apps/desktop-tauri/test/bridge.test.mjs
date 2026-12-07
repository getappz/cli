import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodeTest from "node:test";
import * as NodeVM from "node:vm";

const source = NodeFS.readFileSync(new URL("../src/bridge/init.js", import.meta.url), "utf8");

function install(platform, fetch) {
  const calls = [];
  const callbacks = new Map();
  const window = fetch ? { __T3_NATIVE_SERVER__: "http://127.0.0.1:3000/" } : {};
  const navigator = {
    userAgent: "Mozilla/5.0",
    platform,
    language: "en-US",
    languages: ["en-US", "en"],
  };
  const document = {
    fullscreenElement: null,
    addEventListener() {},
    removeEventListener() {},
  };
  window.navigator = navigator;
  window.document = document;
  window.__TAURI_INTERNALS__ = {
    invoke(command, args) {
      calls.push([command, args]);
      return Promise.resolve(command === "get_local_environment_bearer_token" ? "test-token" : null);
    },
    transformCallback(handler) {
      const id = String(callbacks.size);
      callbacks.set(id, handler);
      return id;
    },
    unregisterCallback(id) {
      callbacks.delete(id);
    },
  };
  const sandbox = { window, navigator, document, console, fetch, URL };
  NodeVM.createContext(sandbox);
  NodeVM.runInContext(source, sandbox);
  return { bridge: window.desktopBridge, calls };
}

NodeTest.test("delivered files use the local environment and the selected thread", async () => {
  const requests = [];
  const { bridge } = install("Win32", async (url, options) => {
    requests.push([url.toString(), options.headers.Authorization]);
    return { ok: true, json: async () => ({ files: [] }) };
  });
  const result = await bridge.getDeliveredFiles("http://127.0.0.1:3000", "thread:a/b");
  NodeAssert.equal(JSON.stringify(result), '{"files":[]}');
  NodeAssert.deepEqual(requests, [["http://127.0.0.1:3000/api/delivered-files?threadId=thread%3Aa%2Fb", "Bearer test-token"]]);
  await NodeAssert.rejects(bridge.getDeliveredFiles("https://example.test", "thread"), /local environment/);
});

NodeTest.test("init script exposes the Electron-shaped desktop bridge", () => {
  const { bridge } = install("Win32");
  NodeAssert.ok(bridge);
  NodeAssert.equal(bridge.getClientPlatform(), "win32");
  NodeAssert.equal(typeof bridge.getAppBranding, "function");
  NodeAssert.equal(typeof bridge.getWindowZoomFactor, "function");
  NodeAssert.equal(JSON.stringify(bridge.getLocalEnvironmentBootstraps()), "[]");
  NodeAssert.equal(typeof bridge.preview.createTab, "function");
  NodeAssert.equal(typeof bridge.appActivation.onRequest, "function");
  NodeAssert.equal(typeof bridge.cliCommand.getState, "function");
});

NodeTest.test("async methods route to Tauri commands", async () => {
  const { bridge, calls } = install("MacIntel");
  NodeAssert.equal(bridge.getClientPlatform(), "darwin");
  await bridge.getClientSettings();
  await bridge.openExternal("https://example.test");
  NodeAssert.deepEqual(
    calls.map(([command]) => command),
    ["get_client_settings", "open_external"],
  );
  NodeAssert.equal(JSON.stringify(calls[1][1]), '{"url":"https://example.test"}');
});

NodeTest.test("app activation routes through Rust commands", async () => {
  const { bridge, calls } = install("Win32");
  const response = { version: 1, requestId: "request-1", ok: true, projectId: "p", threadId: "t" };
  await bridge.appActivation.setReady(true);
  await bridge.appActivation.complete(response);
  NodeAssert.equal(
    JSON.stringify(calls.map(([command]) => command)),
    '["activation_set_ready","activation_complete"]',
  );
  NodeAssert.equal(JSON.stringify(calls[0][1]), '{"ready":true}');
  NodeAssert.equal(JSON.stringify(calls[1][1].response), JSON.stringify(response));
});

NodeTest.test("event subscriptions return an unsubscribe function", () => {
  const { bridge } = install("Linux x86_64");
  const unsubscribe = bridge.onMenuAction(() => {});
  NodeAssert.equal(typeof unsubscribe, "function");
  unsubscribe();
});
