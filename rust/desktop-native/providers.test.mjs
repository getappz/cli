import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { providerSettingsService } from "./providers.mjs";

const assert = NodeAssert;
const read = "orchestration:read";
const manage = "providers:manage";
const fakeConfig = () => ({
  providerInstances: {
    example: {
      driver: "antigravity",
      displayName: "Fixture provider",
      enabled: true,
      config: { binaryPath: "synthetic-path", authMethod: "oauth-personal" },
      environment: [{ name: "SYNTHETIC_VALUE", value: "fixture-never-echo", sensitive: true }],
    },
  },
});

function duplex(scopes, policy) {
  const states = [];
  const calls = [];
  const streams = new Map();
  let settings = fakeConfig();
  const config = () => ({
    managedPolicy: policy,
    settings,
    providers: [
      {
        instanceId: "example",
        driver: "antigravity",
        enabled: true,
        installed: true,
        status: "ready",
        version: "1.0",
        setup: { canAuthenticate: true, canInstall: true },
        auth: { status: "authenticated", email: "fixture-never-echo", canLogout: true },
        models: [],
      },
    ],
  });
  const rpc = (name, input, chunk, signal) => {
    calls.push({ name, input });
    if (name === "server.getConfig") return Promise.resolve(config());
    if (name === "server.updateSettings") {
      const { instanceId, instance } = input.providerInstanceMutation;
      settings = { providerInstances: { [instanceId]: instance } };
    }
    if (chunk) {
      streams.set(name, { chunk, signal });
      return new Promise((resolve) =>
        signal.addEventListener("abort", () => resolve(), { once: true }),
      );
    }
    return Promise.resolve({
      instanceId: "example",
      phase: "idle",
      flowId: null,
      operationId: null,
    });
  };
  const service = providerSettingsService(rpc, new Set(scopes), (state) => states.push(state));
  let sequence = 0;
  const command = async (action, input) => {
    await service.handle({
      instanceId: "example",
      action,
      requestId: `request-${++sequence}`,
      ...input,
    });
    return states.findLast((state) => state.kind === "reply");
  };
  return { calls, command, streams, states, close: service.close };
}

NodeTest.test(
  "provider status keeps bearer grants, private settings and account details separate",
  async () => {
    const fixture = duplex([read]);
    const readResult = await fixture.command("read");
    assert.equal(readResult.snapshot.canManage, false);
    assert.equal(readResult.snapshot.rows[0].displayName, "Fixture provider");
    assert.doesNotMatch(JSON.stringify(readResult), /fixture-never-echo/);
    await fixture.command("watch");
    assert.equal(fixture.streams.has("provider.auth.subscribe"), false);
    assert.equal(fixture.streams.has("provider.install.subscribe"), true);
    assert.match((await fixture.command("save", { enabled: false })).error, /providers:manage/);
    assert.equal(
      fixture.calls.some(({ name }) => name === "server.updateSettings"),
      false,
    );
    await fixture.command("refresh");
    assert.deepEqual(fixture.calls.find(({ name }) => name === "server.refreshProviders").input, {
      refreshModels: true,
      reloadSecrets: true,
    });
    fixture.close();
    assert.equal(fixture.streams.get("provider.install.subscribe").signal.aborted, true);
  },
);

NodeTest.test(
  "provider mutations require a current visible revision and preserve unrelated settings",
  async () => {
    const fixture = duplex([read, manage]);
    const row = (await fixture.command("read")).snapshot.rows[0];
    assert.match((await fixture.command("save", { revision: "stale" })).error, /changed/);
    const saved = await fixture.command("save", {
      revision: row.revision,
      enabled: false,
      label: "Renamed",
      binaryPath: "new-synthetic-path",
    });
    assert.equal(saved.snapshot.rows[0].enabled, false);
    const request = fixture.calls.find(({ name }) => name === "server.updateSettings").input;
    assert.deepEqual(request.patch, {});
    assert.equal(request.providerInstanceMutation.instance.config.authMethod, "oauth-personal");
    assert.equal(request.providerInstanceMutation.instance.environment[0].name, "SYNTHETIC_VALUE");
    assert.doesNotMatch(JSON.stringify(saved), /fixture-never-echo/);
    fixture.close();
  },
);

NodeTest.test("only the selected provider may operate on the current setup challenge", async () => {
  const fixture = duplex([read, manage]);
  await fixture.command("read");
  await fixture.command("watch");
  const stream = fixture.streams.get("provider.auth.subscribe");
  stream.chunk({
    phase: "waiting",
    flowId: "flow",
    interaction: {
      id: "browser-prompt",
      type: "browser",
      requiresConsent: true,
      url: "javascript:alert(1)",
    },
  });
  const last = fixture.states.at(-1);
  assert.equal(last.state.interaction.url, null);
  assert.match(
    (
      await fixture.command("answer", {
        flowId: "old-flow",
        interactionId: "browser-prompt",
        response: { type: "browser", action: "accept" },
      })
    ).error,
    /changed/,
  );
  assert.equal(
    fixture.calls.some(({ name }) => name === "provider.auth.respond"),
    false,
  );
  stream.chunk({
    phase: "waiting",
    flowId: "flow",
    interaction: {
      id: "browser-prompt",
      type: "browser",
      requiresConsent: true,
      url: "https://example.test/login",
    },
  });
  assert.equal(
    (
      await fixture.command("answer", {
        flowId: "flow",
        interactionId: "browser-prompt",
        response: { type: "browser", action: "accept" },
      })
    ).error,
    undefined,
  );
  assert.deepEqual(fixture.calls.find(({ name }) => name === "provider.auth.respond").input, {
    instanceId: "example",
    flowId: "flow",
    interactionId: "browser-prompt",
    response: { type: "browser", action: "accept" },
  });
  fixture.close();
  assert.equal(stream.signal.aborted, true);
});

NodeTest.test("managed policy blocks setup changes even with a management grant", async () => {
  const fixture = duplex([read, manage], { limits: { providers: { allowedDrivers: ["codex"] } } });
  const row = (await fixture.command("read")).snapshot.rows[0];
  assert.equal(row.allowed, false);
  assert.match((await fixture.command("save", { revision: row.revision })).error, /policy/);
  await fixture.command("watch");
  assert.deepEqual([...fixture.streams.keys()], ["subscribeServerConfig"]);
  fixture.close();
});
