import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";

export async function verifyStop(operator, reader, projectId, rpc) {
  try {
    await operator.next("ready");
    await operator.next("workspace");
    operator.send("createThread", {
      projectId,
      requestId: NodeCrypto.randomUUID(),
      instanceId: "native-replay",
      model: "question",
      prompt: "Replay the planning question.",
    });
    const { threadId, error } = await operator.next("threadCreated");
    NodeAssert.ok(threadId, error);
    const state = await operator.next("runControl", (s) => s.canStop);
    await reader.next("ready");
    await reader.next("workspace");
    reader.send("refresh");
    await reader.next("workspace", (value) =>
      value.threads.some((thread) => thread.id === threadId),
    );
    reader.send("select", threadId);
    const read = await reader.next("runControl", (s) => s.runId !== null);
    NodeAssert.equal(read.canStop, false);
    async function stop(bridge, version) {
      const id = NodeCrypto.randomUUID();
      bridge.send("stopThread", { version }, threadId, id);
      return (await bridge.next("stopResult", (r) => r.requestId === id)).ok;
    }
    NodeAssert.equal(await stop(reader, read.version), false);
    NodeAssert.equal(await stop(operator, "superseded"), false);
    NodeAssert.equal(await stop(operator, state.version), true);
    const until = Date.now() + 15_000;
    while (Date.now() < until) {
      const projection = await rpc("orchestration.getThreadProjection", { threadId });
      if (
        projection.runs.some(
          (r) => r.id === state.runId && (r.status === "interrupted" || r.status === "cancelled"),
        )
      )
        return;
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    NodeAssert.fail("The recording's interrupted run never settled");
  } finally {
    await Promise.allSettled([operator.stop(), reader.stop()]);
  }
}
