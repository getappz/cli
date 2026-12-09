import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodeTest from "node:test";
import * as NodeVM from "node:vm";

const source = NodeFS.readFileSync(new URL("../src/bridge/init.js", import.meta.url), "utf8");

function install(platform, browserGlobals = {}) {
  const calls = [];
  const callbacks = new Map();
  const window = { addEventListener() {}, removeEventListener() {}, ...browserGlobals.window };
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
      if (command === "get_local_environment_bearer_token") return Promise.resolve("fixture-token");
      if (command === "preview_read_artifact") {
        return Promise.resolve(Uint8Array.of(137, 80, 78, 71).buffer);
      }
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
  const sandbox = {
    window,
    navigator,
    document,
    console,
    Event,
    URL,
    queueMicrotask,
    ...browserGlobals,
    window,
  };
  NodeVM.createContext(sandbox);
  NodeVM.runInContext(source, sandbox);
  return { bridge: window.desktopBridge, calls };
}

NodeTest.test("Tauri preview registers a custom element and reads PNG bytes", async () => {
  const elements = new Map();
  class Element extends EventTarget {
    style = {};
    isConnected = true;
    offsetParent = {};
    getAttribute() {
      return null;
    }
    getBoundingClientRect() {
      return { left: 0, top: 0, width: 720, height: 500 };
    }
  }
  const { bridge, calls } = install("Win32", {
    HTMLElement: Element,
    MutationObserver: class {
      observe() {}
    },
    customElements: {
      get: (name) => elements.get(name),
      define: (name, element) => {
        NodeAssert.ok(name.includes("-"));
        elements.set(name, element);
      },
    },
  });
  const PreviewElement = elements.get("t3-preview-webview");
  NodeAssert.ok(PreviewElement);
  const preview = new PreviewElement();
  preview.src = "http://127.0.0.1:3000";
  preview.connectedCallback();
  const id = preview.getWebContentsId();
  await Promise.all([
    bridge.preview.registerWebview("tab", id),
    bridge.preview.registerWebview("tab", id),
  ]);
  const commands = calls.map(([command]) => command);
  NodeAssert.equal(commands.filter((command) => command === "preview_register_webview").length, 1);
  NodeAssert.ok(
    commands.indexOf("preview_navigate_by_webcontents") >
      commands.indexOf("preview_register_webview"),
  );
  NodeAssert.deepEqual(
    Array.from(await bridge.preview.readArtifact("capture", 4)),
    [137, 80, 78, 71],
  );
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

NodeTest.test("the combined bridge scopes delivered files to its local Rust gateway", async () => {
  const requests = [];
  const { bridge } = install("Win32", {
    window: { __T3_NATIVE_SERVER__: "http://127.0.0.1:3000/" },
    fetch: async (url, options) => {
      requests.push([url.toString(), options.headers.Authorization]);
      return { ok: true, json: async () => ({ files: [] }) };
    },
  });
  await bridge.getDeliveredFiles("http://127.0.0.1:3000", "thread:a/b");
  NodeAssert.deepEqual(requests, [
    ["http://127.0.0.1:3000/api/delivered-files?threadId=thread%3Aa%2Fb", "Bearer fixture-token"],
  ]);
  await NodeAssert.rejects(
    bridge.getDeliveredFiles("https://other.invalid", "thread"),
    /local environment/,
  );
});

NodeTest.test("bearer token calls are cached and deduplicated across bridge methods", async () => {
  const { bridge, calls } = install("Win32", {
    window: { __T3_NATIVE_SERVER__: "http://127.0.0.1:3000/" },
    fetch: async () => ({ ok: true, json: async () => ({ files: [] }) }),
  });
  const [t1, t2] = await Promise.all([
    bridge.getLocalEnvironmentBearerToken(),
    bridge.getLocalEnvironmentBearerToken(),
  ]);
  await bridge.getDeliveredFiles("http://127.0.0.1:3000", "thread-1");
  NodeAssert.equal(t1, "fixture-token");
  NodeAssert.equal(t2, "fixture-token");
  NodeAssert.equal(
    calls.filter(([command]) => command === "get_local_environment_bearer_token").length,
    1,
  );
});
