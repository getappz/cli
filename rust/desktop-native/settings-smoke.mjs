import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";

export async function verifyDefaults({ issue, launch, projectId, home }) {
  const writer = launch(await issue(home, "settings:write", "orchestration:read"));
  const reader = launch(await issue(home, "orchestration:read"));
  const command = async (bridge, type, scope, props) => {
    const requestId = NodeCrypto.randomUUID();
    bridge.send(type, { projectId: scope, ...props }, undefined, requestId);
    return bridge.next("settingsDefaults", (result) => result.requestId === requestId);
  };
  try {
    await Promise.all([reader.next("workspace"), writer.next("workspace")]);
    const server = await command(writer, "readDefaults", null);
    const before = await command(reader, "readDefaults", projectId);
    NodeAssert.equal(server.canWrite, true);
    NodeAssert.equal(before.canWrite, false);
    NodeAssert.equal(before.values.removeAgentCreditsOnMerge, "inherit");
    const flip = server.values.removeAgentCreditsOnMerge === "off" ? "on" : "off";
    const change = { expected: before.values, edits: { removeAgentCreditsOnMerge: flip } };
    NodeAssert.ok((await command(reader, "saveDefaults", projectId, change)).error);
    const modified = await command(writer, "saveDefaults", projectId, change);
    NodeAssert.equal(modified.values?.removeAgentCreditsOnMerge, flip, modified.error);
    const serverAfter = await command(reader, "readDefaults", null);
    NodeAssert.deepEqual(serverAfter.values, server.values);
    const observed = await command(reader, "readDefaults", projectId);
    NodeAssert.equal(observed.values.removeAgentCreditsOnMerge, flip);
    NodeAssert.ok((await command(writer, "saveDefaults", projectId, change)).error);
    const restored = await command(writer, "saveDefaults", projectId, {
      expected: observed.values,
      edits: { removeAgentCreditsOnMerge: "inherit" },
    });
    NodeAssert.equal(restored.values?.removeAgentCreditsOnMerge, "inherit", restored.error);
    const envEdit = await command(writer, "saveDefaults", null, {
      expected: server.values,
      edits: { removeAgentCreditsOnMerge: flip },
    });
    NodeAssert.equal(envEdit.values?.removeAgentCreditsOnMerge, flip, envEdit.error);
    const inherited = await command(reader, "readDefaults", projectId);
    NodeAssert.equal(inherited.environment.removeAgentCreditsOnMerge, flip);
    NodeAssert.equal(inherited.values.removeAgentCreditsOnMerge, "inherit");
    const reset = await command(writer, "saveDefaults", null, {
      expected: envEdit.values,
      edits: { removeAgentCreditsOnMerge: server.values.removeAgentCreditsOnMerge },
    });
    NodeAssert.deepEqual(reset.values, server.values);
  } finally {
    await Promise.all([reader.stop(), writer.stop()]);
  }
}
