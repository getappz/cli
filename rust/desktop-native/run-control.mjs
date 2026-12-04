import * as NodeCrypto from "node:crypto";
import { derivePendingBackgroundWork } from "../../packages/shared/src/orchestrationV2PendingBackgroundWork.ts";
import { visibleThreadPullRequests } from "../../packages/shared/src/threadPullRequests.ts";

const live = new Set(["preparing", "starting", "running", "waiting"]);
const stopTimeout = 10_000;

export function runControl(threadId, signal, canOperate, rpc, publish) {
  let target, lock, state;
  function observe(thread) {
    if (signal.aborted || (thread && thread.id !== threadId)) return;
    const status = thread?.activityRunStatus ?? thread?.status;
    const id = thread?.activeRunId ?? thread?.latestRunId ?? null;
    const canStop =
      canOperate &&
      (status === "waiting" ||
        status === "running" ||
        (thread?.activeRunId != null &&
          (status === "preparing" || status === "starting" || status === "queued")));
    const next = JSON.stringify([canStop, id]);
    if (next === target) return;
    target = next;
    lock = undefined;
    state = { canStop, runId: id, version: NodeCrypto.randomUUID() };
    publish(state);
  }
  async function stop(version) {
    function check() {
      if (signal.aborted || !state?.canStop || state.version !== version)
        throw Error("The displayed work changed.");
    }
    check();
    if (lock && (lock.pending || Date.now() < lock.retryAt)) throw Error("Stop already requested.");
    const attempt = { pending: true, retryAt: Date.now() + stopTimeout };
    lock = attempt;
    const dispatch = (cmd) => {
      check();
      return rpc("orchestration.dispatchCommand", {
        ...cmd,
        commandId: NodeCrypto.randomUUID(),
        threadId,
      });
    };
    try {
      const config = await rpc("server.getConfig", {});
      check();
      if (config.environment.capabilities.threadStop === true) {
        await dispatch({ type: "thread.stop" });
        return;
      }
      const p = await rpc("orchestration.getThreadProjection", { threadId });
      check();
      if (p.thread.id !== threadId) throw Error("The displayed thread changed.");
      let run = p.runs.findLast((r) => live.has(r.status));
      if (!run) {
        const latest = p.runs.at(-1);
        if (
          derivePendingBackgroundWork({
            latestRun: latest,
            providerThreads: p.providerThreads,
            turnItems: p.turnItems,
            activeProviderThreadId: p.thread.activeProviderThreadId,
            runs: p.runs,
          }).length
        )
          run = latest;
      }
      if (run) {
        if (state.runId !== null && state.runId !== run.id)
          throw Error("The displayed run changed.");
        await dispatch({ type: "run.interrupt", runId: run.id, holdQueue: true });
      } else {
        for (const link of visibleThreadPullRequests(p.thread.pullRequests ?? [])) {
          if (link.watch !== undefined)
            await dispatch({
              type: "thread.pull-request.watch",
              host: link.host,
              repository: link.repository,
              number: link.number,
              watching: false,
            });
        }
      }
    } catch (error) {
      if (lock === attempt) lock = undefined;
      throw error;
    } finally {
      attempt.pending = false;
    }
  }
  return { observe, stop };
}
