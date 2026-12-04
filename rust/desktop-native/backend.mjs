import * as NodeCrypto from "node:crypto";
import * as NodeReadline from "node:readline";
import { existingConnection, http, openRpc } from "./connection.mjs";
import { launchInput, threadOptions } from "./native-thread.mjs";
import { seedFixture, startFixture } from "./fixture.mjs";
import { terminalWriter } from "./terminal-input.mjs";
import { transcriptStream } from "./transcript.mjs";

const { randomUUID: id } = NodeCrypto;
const { createInterface } = NodeReadline;
const emit = (type, value, threadId) =>
  process.stdout.write(JSON.stringify({ type, value, threadId }) + "\n");
const report = (err) => emit("error", String(err));
const lines = createInterface({ input: process.stdin });
let shutdown = () => {};
let exiting = false;
async function stop(code = 0) {
  if (exiting) return;
  exiting = true;
  const timeout = setTimeout(() => process.exit(code), 1000);
  try {
    await shutdown();
  } finally {
    clearTimeout(timeout);
    process.exit(code);
  }
}
lines.on("close", () => void stop());
process.stdout.on("error", () => void stop(1));
for (const sig of ["SIGINT", "SIGTERM"]) process.once(sig, () => void stop());

try {
  const external = existingConnection(process.env);
  const fixture = external ? null : await startFixture();
  const origin = (external ?? fixture).origin;
  const headers = external?.headers ?? {};
  const request = http(origin, headers);
  if (fixture) {
    const auth = await request("/api/auth/browser-session", { credential: fixture.credential });
    headers.cookie = auth.headers
      .getSetCookie()
      .find((c) => c.startsWith("t3_dev_session_"))
      ?.split(";")[0];
    if (!headers.cookie) throw Error("Session cookie missing");
  }
  const rpc = await openRpc(origin, request, () => {
    if (!exiting) {
      report("Disconnected from T3 server");
      void stop(1);
    }
  });
  const initial = fixture ? await seedFixture(rpc, request, fixture.cwd) : null;
  let shell = await readShell();
  let current = null;
  async function readShell() {
    const { projects, threads } = await (await request("/api/orchestration/shell")).json();
    const active = projects.filter((p) => !p.archivedAt);
    const projectIds = new Set(active.map((p) => p.id));
    return {
      projects: active,
      threads: threads.filter((t) => !t.archivedAt && projectIds.has(t.projectId)),
    };
  }
  function workspace() {
    emit("workspace", {
      projects: shell.projects.map(({ id, title }) => ({ id, title })),
      threads: shell.threads.map(({ id, projectId, title }) => ({ id, projectId, title })),
      selectedThreadId: current?.threadId ?? null,
    });
  }
  const terminals = new Map();
  function leave() {
    const old = current;
    current = null;
    old?.abort.abort();
  }
  shutdown = () => {
    leave();
    return Promise.allSettled(
      [...terminals.values()].map(({ terminal }) => rpc("terminal.close", terminal)),
    );
  };
  function select(threadId) {
    const thread = shell.threads.find((t) => t.id === threadId);
    if (threadId !== null && !thread) {
      report("This thread is unavailable. Refresh the workspace.");
      return workspace();
    }
    if (current?.threadId === threadId) return workspace();
    leave();
    if (!thread) return workspace();
    const project = shell.projects.find((p) => p.id === thread.projectId);
    const ctx = {
      threadId,
      cwd: thread.worktreePath || project.workspaceRoot,
      abort: new AbortController(),
      terminal: null,
    };
    current = ctx;
    workspace();
    const scopedError = (err) => {
      if (current === ctx) report(err);
    };
    rpc(
      "orchestration.subscribeThread",
      { threadId },
      transcriptStream(threadId, ctx.abort.signal, (messages) => emit("chat", messages, threadId)),
      ctx.abort.signal,
    ).catch(scopedError);
    const saved = terminals.get(threadId);
    if (saved) void command({ type: "open", value: saved.size, threadId }).catch(scopedError);
  }
  let refreshVersion = 0;
  async function command({ type, value, threadId: expected, requestId }) {
    if (type === "select") return select(value);
    if (type === "threadOptions" || type === "createThread") {
      const projectId = value?.projectId;
      const requestId = value?.requestId;
      const creating = type === "createThread";
      const response = creating ? "threadCreated" : "threadOptions";
      const base = creating
        ? { projectId, requestId }
        : { projectId, models: [], defaultSelection: null };
      let choices;
      try {
        const latest = await readShell();
        const project = latest.projects.find((p) => p.id === projectId);
        if (!project) return emit(response, { ...base, error: "Select an active project." });
        choices = threadOptions(project, await rpc("server.getConfig", {}));
      } catch {
        return emit(response, {
          ...base,
          error: "Could not read this project's configured models.",
        });
      }
      if (!creating) return emit(response, { projectId, ...choices });
      let input;
      try {
        input = launchInput(value, choices);
      } catch (e) {
        return emit(response, { ...base, error: e.message });
      }
      try {
        const { threadId, projection } = await rpc("orchestration.launchThread", input);
        ++refreshVersion;
        shell.threads = [...shell.threads.filter((t) => t.id !== threadId), projection.thread];
        emit(response, { ...base, threadId });
        select(threadId);
      } catch (err) {
        if (String(err).includes("orchestration:operate")) {
          return emit(response, {
            ...base,
            error: "Creating a thread requires orchestration:operate permission.",
          });
        }
        emit(response, {
          ...base,
          uncertain: true,
          error: "Thread creation was not confirmed. Refresh the workspace or retry this request.",
        });
      }
      return;
    }
    if (type === "refresh") {
      const version = ++refreshVersion;
      const latest = await readShell();
      if (version !== refreshVersion) return;
      shell = latest;
      if (current && !shell.threads.some((t) => t.id === current.threadId)) return select(null);
      return workspace();
    }
    const ctx = current;
    if (type === "send") {
      const correlated = typeof requestId === "string";
      const threadId = expected ?? ctx?.threadId;
      try {
        if (!ctx || threadId !== ctx.threadId || (correlated && !expected))
          throw Error("Select a thread first");
        await rpc("orchestration.dispatchCommand", {
          type: "message.dispatch",
          commandId: id(),
          threadId,
          messageId: id(),
          text: value,
          attachments: [],
          dispatchMode: { type: "queue_after_active" },
          createdBy: "user",
          creationSource: "server",
        });
        if (correlated) emit("sendResult", { threadId, requestId, ok: true });
      } catch (err) {
        if (correlated)
          emit("sendResult", {
            threadId,
            requestId,
            ok: false,
            error:
              "Send was not confirmed. Check the thread and session permissions before retrying.",
          });
        else if (current === ctx) report(err);
      }
      return;
    }
    if (!ctx || (expected !== undefined && expected !== ctx.threadId))
      throw Error("Select a thread first");
    const { threadId } = ctx;
    const scopedEmit = (type, value) => {
      if (current === ctx) emit(type, value);
    };
    try {
      switch (type) {
        case "open": {
          if (ctx.terminal) return;
          const saved = terminals.get(threadId);
          const terminal = saved?.terminal ?? { threadId, terminalId: id() };
          const session = saved ?? { terminal };
          session.size = value;
          terminals.set(threadId, session);
          ctx.terminal = terminal;
          try {
            await rpc(
              "terminal.attach",
              { ...terminal, cwd: ctx.cwd, cols: value.cols, rows: value.rows },
              (e) => {
                if (ctx.terminal !== terminal) return;
                if (e.type === "snapshot") {
                  const { pid, supportsConditionalWrites } = e.snapshot;
                  if (!session.write || session.pid !== pid) {
                    session.pid = pid;
                    session.write = terminalWriter((input) => {
                      if (terminals.get(threadId) !== session || session.pid !== pid) return;
                      const framed = input.bracketedPaste || input.plainWrite;
                      if (framed && !pid) throw Error("Terminal process unavailable");
                      if (framed && !supportsConditionalWrites && current?.terminal !== terminal) {
                        throw Error("Reopen the terminal to finish the interrupted write");
                      }
                      return rpc("terminal.write", {
                        ...terminal,
                        ...input,
                        ...(framed && supportsConditionalWrites ? { expectedPid: pid } : {}),
                      });
                    });
                  }
                  scopedEmit("snapshot", e.snapshot.history);
                } else if (e.type === "output") scopedEmit("output", e.data);
                else if (e.type === "error") scopedEmit("error", e.message);
                else if (e.type === "closed" || e.type === "exited") {
                  if (terminals.get(threadId)?.terminal === terminal) terminals.delete(threadId);
                  ctx.terminal = null;
                  scopedEmit("closed", null);
                }
              },
              ctx.abort.signal,
            );
          } catch (e) {
            if (!saved && terminals.get(threadId)?.terminal === terminal)
              terminals.delete(threadId);
            if (ctx.terminal === terminal) ctx.terminal = null;
            throw e;
          }
          return;
        }
        case "write": {
          const session = terminals.get(threadId);
          const write = session?.write;
          if (write && ctx.terminal === session.terminal) {
            await write(
              value,
              () => current === ctx && ctx.terminal === session.terminal && session.write === write,
            );
          }
          return;
        }
        case "resize":
          if (ctx.terminal) {
            await rpc("terminal.resize", { ...ctx.terminal, cols: value.cols, rows: value.rows });
            if (current === ctx && ctx.terminal) terminals.get(threadId).size = value;
            scopedEmit("resized", value);
          }
          return;
        case "close": {
          if (!ctx.terminal) return;
          const terminal = ctx.terminal;
          await rpc("terminal.close", terminal);
          if (terminals.get(threadId)?.terminal === terminal) terminals.delete(threadId);
          if (ctx.terminal === terminal) {
            ctx.terminal = null;
            scopedEmit("closed", null);
          }
        }
      }
    } catch (e) {
      scopedEmit("error", String(e));
    }
  }
  lines.on("line", (line) => {
    try {
      command(JSON.parse(line)).catch(report);
    } catch (e) {
      report(e);
    }
  });
  emit(
    "ready",
    fixture
      ? { mode: "fixture", origin, port: fixture.port, home: fixture.home }
      : { mode: "existing", origin },
  );
  select(initial);
} catch (e) {
  report(e);
  await stop(1);
}
