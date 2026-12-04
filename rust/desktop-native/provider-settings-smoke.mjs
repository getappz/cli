import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";

const assert = NodeAssert;
const instanceId = "native-settings-fixture";

export const providerFixtureSettings = {
  providerInstances: {
    codex: { driver: "codex", enabled: false },
    claudeAgent: { driver: "claudeAgent", enabled: false },
    [instanceId]: { driver: "codex", enabled: false, displayName: "Fixture provider" },
  },
};

export async function verifyProviderSettings(launch) {
  const reader = launch(false);
  const manager = launch(true);
  try {
    for (const bridge of [reader, manager]) {
      await bridge.next("ready");
      await bridge.next("workspace");
    }
    async function providerCommand(bridge, args) {
      const requestId = NodeCrypto.randomUUID();
      bridge.send("providerSettings", { instanceId, ...args, requestId });
      return bridge.next(
        "providerSettings",
        (event) => event.kind === "reply" && event.requestId === requestId,
      );
    }
    const statuses = await providerCommand(reader, { action: "read" });
    assert.equal(statuses.snapshot.canManage, false);
    const before = statuses.snapshot.rows.find((row) => row.instanceId === instanceId);
    assert.ok(before);
    assert.equal(before.enabled, false);
    assert.equal(before.displayName, "Fixture provider");
    const edit = {
      action: "save",
      revision: before.revision,
      enabled: false,
      label: "Renamed synthetic provider",
    };
    assert.match((await providerCommand(reader, edit)).error, /providers:manage/);

    const managed = await providerCommand(manager, { action: "read" });
    assert.equal(managed.snapshot.canManage, true);
    const saved = await providerCommand(manager, edit);
    assert.equal(saved.error, undefined);
    assert.equal(
      saved.snapshot.rows.find((row) => row.instanceId === instanceId).displayName,
      edit.label,
    );
    assert.match((await providerCommand(manager, edit)).error, /changed/);
    const after = (await providerCommand(reader, { action: "read" })).snapshot.rows.find(
      (row) => row.instanceId === instanceId,
    );
    assert.equal(after.displayName, edit.label);
    assert.equal(after.enabled, false);
    assert.notEqual(after.revision, before.revision);
  } finally {
    assert.deepEqual(await Promise.all([reader.stop(), manager.stop()]), [
      [0, null],
      [0, null],
    ]);
  }
}
