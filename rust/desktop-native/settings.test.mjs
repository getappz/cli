import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { defaultsService } from "./settings.mjs";

const assert = NodeAssert;
const { test } = NodeTest;

function fixture(scopes = ["orchestration:read", "settings:write"], extra = {}) {
  let settings = {
    defaultAutoPull: false,
    removeAgentCreditsOnMerge: false,
    worktreeSubmodules: null,
    pullRequestMergeMethod: "merge",
    projectSettingsOverrides: { p: { pullRequestMergeMethod: null }, q: { defaultAutoPull: true } },
    ...extra,
  };
  const writes = [];
  const rpc = async (name, input) => {
    if (name === "server.getConfig") return { settings };
    assert.equal(name, "server.updateSettings");
    writes.push(input.patch);
    settings = {
      ...settings,
      ...input.patch,
      projectSettingsOverrides: {
        ...settings.projectSettingsOverrides,
        ...input.patch.projectSettingsOverrides,
      },
    };
    return settings;
  };
  const service = defaultsService(scopes, rpc, async () => ({
    projects: [{ id: "p" }, { id: "q" }],
  }));
  return { service, writes, get: () => settings };
}
const read = (f, projectId) => f.service("readDefaults", "r", { projectId });
const save = (f, projectId, expected, edits) =>
  f.service("saveDefaults", "w", { projectId, expected, edits });

test("settings projects expose inheritance and explicit last selected without private fields", async () => {
  const f = fixture(undefined, { privateMarker: "secret" });
  const view = await read(f, "p");
  assert.equal(view.values.defaultAutoPull, "inherit");
  assert.equal(view.values.pullRequestMergeMethod, "last");
  assert.equal(view.environment.pullRequestMergeMethod, "merge");
  assert.equal(JSON.stringify(view).includes("secret"), false);
  const result = await save(f, "p", view.values, {
    defaultAutoPull: "on",
    pullRequestMergeMethod: "inherit",
  });
  assert.deepEqual(f.writes, [{ projectSettingsOverrides: { p: { defaultAutoPull: true } } }]);
  assert.equal(result.values.pullRequestMergeMethod, "inherit");
  assert.deepEqual(f.get().projectSettingsOverrides.q, { defaultAutoPull: true });
});
test("server save uses a sparse patch and rejects stale, foreign and fabricated fields", async () => {
  const f = fixture();
  const original = (await read(f, null)).values;
  assert.equal(
    (await save(f, null, original, { defaultAutoPull: "on" })).values.defaultAutoPull,
    "on",
  );
  for (const [scope, edits] of [
    [null, { defaultAutoPull: "off" }],
    ["missing", { defaultAutoPull: "off" }],
    [null, { requireConnectDeviceApproval: "off" }],
    [null, { worktreeSubmodules: "unknown" }],
  ]) {
    assert.ok((await save(f, scope, original, edits)).error);
  }
  assert.deepEqual(f.writes, [{ defaultAutoPull: true }]);
});
test("write permissions include scripts already present in a replacing project entry", async () => {
  const f = fixture(undefined, { projectSettingsOverrides: { p: { defaultProjectScripts: [] } } });
  const view = await read(f, "p");
  assert.equal(view.canWrite, false);
  assert.ok((await save(f, "p", view.values, { defaultAutoPull: "on" })).error);
  const limited = fixture(["orchestration:read"]);
  const server = await read(limited, null);
  assert.equal(server.canWrite, false);
  assert.ok((await save(limited, null, server.values, { defaultAutoPull: "on" })).error);
  assert.equal(f.writes.length + limited.writes.length, 0);
});
