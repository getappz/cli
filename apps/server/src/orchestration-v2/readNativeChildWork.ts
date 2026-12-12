import {
  isProviderNativeSubagentThread,
  type OrchestrationV2GetNativeChildWorkInput,
  type OrchestrationV2GetNativeChildWorkResult,
  type ThreadId,
} from "@t3tools/contracts";
import * as Effect from "effect/Effect";

import { readAntigravityChildWork } from "../provider/acp/AntigravityChildWork.ts";
import { resolveAntigravityInstanceDirectories } from "../provider/antigravityAuthSupport.ts";
import type * as ProjectionStore from "./ProjectionStore.ts";

const NO_CHILDREN: OrchestrationV2GetNativeChildWorkResult = { children: [] };

/** The query itself, apart from its service so the Rust server's Node helper can run it too. */
export const readNativeChildWork = Effect.fn("readNativeChildWork")(function* <E, R>(
  input: OrchestrationV2GetNativeChildWorkInput,
  stateDir: string,
  getThreadRecords: <K extends ProjectionStore.ProjectionRecordField>(
    threadId: ThreadId,
    fields: ReadonlyArray<K>,
    filter?: ProjectionStore.ProjectionRecordFilter,
  ) => Effect.Effect<ProjectionStore.ProjectionRecords<K>, E, R>,
) {
  const { thread } = yield* getThreadRecords(input.threadId, []);
  const parentThreadId = thread.lineage.parentThreadId;
  if (
    !isProviderNativeSubagentThread(thread) ||
    parentThreadId === null ||
    thread.forkedFrom?.type !== "node"
  ) {
    return NO_CHILDREN;
  }
  const subagentId = thread.forkedFrom.nodeId;
  const { subagents } = yield* getThreadRecords(parentThreadId, ["subagents"]);
  const subagent = subagents.find(
    (candidate) => candidate.id === subagentId && candidate.childThreadId === thread.id,
  );
  const nativeTaskId = subagent?.nativeTaskRef?.nativeId;
  if (
    subagent?.driver !== "antigravity" ||
    subagent.origin !== "provider_native" ||
    subagent.runId === null ||
    !nativeTaskId
  ) {
    return NO_CHILDREN;
  }
  const others = subagents.filter(
    (candidate) =>
      candidate.id !== subagent.id &&
      candidate.driver === "antigravity" &&
      candidate.origin === "provider_native" &&
      candidate.providerInstanceId === subagent.providerInstanceId,
  );
  const { runs, providerThreads } = yield* getThreadRecords(
    parentThreadId,
    ["runs", "providerThreads"],
    { runIds: [subagent.runId, ...others.flatMap((other) => other.runId ?? [])] },
  );
  const { attempts } = yield* getThreadRecords(parentThreadId, ["attempts"], {
    attemptIds: runs.flatMap((run) => run.activeAttemptId ?? []),
  });
  const providerThreadOf = (runId: string | null) => {
    const providerThreadId = runs.find((run) => run.id === runId)?.providerThreadId;
    return providerThreads.find((candidate) => candidate.id === providerThreadId);
  };
  // Rollback moves the provider thread to a fresh session; a batch's records stay where it ran.
  const sessionOf = (runId: string | null) => {
    const attemptId = runs.find((run) => run.id === runId)?.activeAttemptId;
    return (
      attempts.find((attempt) => attempt.id === attemptId)?.nativeThreadId ??
      providerThreadOf(runId)?.nativeThreadRef?.nativeId
    );
  };
  const providerThread = providerThreadOf(subagent.runId);
  const rootSessionId = sessionOf(subagent.runId);
  if (!rootSessionId || providerThread?.providerInstanceId !== subagent.providerInstanceId) {
    return NO_CHILDREN;
  }
  const directories = yield* resolveAntigravityInstanceDirectories(
    stateDir,
    subagent.providerInstanceId,
  );
  const children = yield* readAntigravityChildWork({
    profileDirectory: directories.profile,
    rootSessionId,
    nativeTaskId,
    launch: { title: subagent.title, prompt: subagent.prompt },
    // Only batches from the same agent session can share its records.
    siblings: others.flatMap((other) => {
      const id = other.nativeTaskRef?.nativeId;
      return id && sessionOf(other.runId) === rootSessionId
        ? [{ nativeTaskId: id, title: other.title, prompt: other.prompt }]
        : [];
    }),
  });
  return { children };
});
