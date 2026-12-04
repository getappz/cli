import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";

export async function verifySidebarSearch(bridge, projectId, threadId, messageId) {
  try {
    await bridge.next("ready");
    const directory = await bridge.next("workspace");
    const other = directory.projects.find((project) => project.id !== projectId);
    NodeAssert.ok(other, "search fixture has two active projects");
    for (const scope of [projectId, other.id]) {
      const requestId = NodeCrypto.randomUUID();
      bridge.send("searchThreads", {
        requestId,
        query: "First fixture prompt",
        projectIds: [scope],
      });
      const result = await bridge.next(
        "searchResults",
        (r) => r.requestId === requestId && !r.pending,
      );
      NodeAssert.equal(result.error, undefined);
      const row = result.rows.find((r) => r.threadId === threadId);
      if (scope === projectId) {
        NodeAssert.equal(row?.messageId, messageId);
        NodeAssert.equal(row.findQuery, "First fixture prompt");
      } else NodeAssert.equal(row, undefined);
    }
  } finally {
    await bridge.stop();
  }
}
