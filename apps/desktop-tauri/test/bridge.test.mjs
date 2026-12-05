import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodeTest from "node:test";
import * as NodeVM from "node:vm";

const source = NodeFS.readFileSync(new URL("../src/bridge/init.js", import.meta.url), "utf8");

function install(platform) {
  const calls = [];
  const callbacks = new Map();
  const window = {};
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
      return Promise.resolve(null);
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
  const sandbox = { window, navigator, document, console };
  NodeVM.createContext(sandbox);
  NodeVM.runInContext(source, sandbox);
  return { bridge: window.desktopBridge, calls };
}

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
