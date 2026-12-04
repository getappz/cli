import * as NodeCrypto from "node:crypto";
import { getTerminalLabel, nextTerminalId } from "../../packages/shared/src/terminalLabels.ts";
import { projectScriptRuntimeEnv } from "../../packages/shared/src/projectScripts.ts";
import { terminalWriter } from "./terminal-input.mjs";

const legacyCommands = new Set(["open", "write", "resize", "close"]);
const multipleCommands = new Set([
  "terminalNew",
  "terminalSelect",
  "terminalReconnect",
  "terminalRestart",
  "terminalWrite",
  "terminalResize",
  "terminalClose",
]);
export const isTerminalCommand = (type) => legacyCommands.has(type) || multipleCommands.has(type);
const defaultSize = { rows: 24, cols: 80 };
const terminalKey = ({ threadId, terminalId }) => JSON.stringify([threadId, terminalId]);
const stopped = (status) => status === "exited" || status === "error";

function screenSize(size, fallback = defaultSize) {
  const rows = size?.rows ?? fallback.rows;
  const cols = size?.cols ?? fallback.cols;
  if (
    !Number.isInteger(rows) ||
    rows < 1 ||
    rows > 500 ||
    !Number.isInteger(cols) ||
    cols < 1 ||
    cols > 1000
  )
    throw Error("Invalid terminal size.");
  return { rows, cols };
}

export function terminalRegistry(rpc, scopes, emit) {
  const canRead = scopes.includes("terminal:read");
  const canOperate = scopes.includes("terminal:operate");
  const metadataControl = new AbortController();
  const summaryByThread = new Map();
  const routes = new Map();
  // Ownership permits an explicit restart with the saved launch context. Discovery never grants it.
  // Only the legacy single-terminal bridge closes its own PTYs on shutdown.
  const owned = new Map();
  const writers = new Map();
  let current = null;
  let closing = false;

  function summaries(threadId) {
    let rows = summaryByThread.get(threadId);
    if (!rows) summaryByThread.set(threadId, (rows = new Map()));
    return rows;
  }

  function send(view, type, value) {
    if (current === view && !closing) emit(type, value, view.threadId);
  }

  function directory(view) {
    send(view, "terminalDirectory", {
      activeTerminalId: view.route.active,
      canRead,
      canOperate,
      terminals: [...summaries(view.threadId).values()].map((row) => {
        const isOwned = owned.has(terminalKey(row));
        return {
          terminalId: row.terminalId,
          label: row.label || getTerminalLabel(row.terminalId),
          status: row.status,
          pid: row.pid ?? null,
          hasRunningSubprocess: row.hasRunningSubprocess === true,
          owned: isOwned,
          canRestart: canOperate && isOwned && stopped(row.status),
        };
      }),
    });
  }

  function stopAttach(view) {
    const session = view.attachment;
    view.attachment = null;
    if (session) {
      session.abort.abort();
      session.first.reject(Error("Terminal selection changed."));
    }
  }

  function forget(target) {
    const key = terminalKey(target);
    summaries(target.threadId).delete(target.terminalId);
    writers.delete(key);
    owned.delete(key);
    const route = routes.get(target.threadId);
    if (!route) return;
    if (route.legacy === target.terminalId) route.legacy = null;
    if (route.active !== target.terminalId) return;
    if (current?.threadId === target.threadId) {
      const view = current;
      stopAttach(view);
      route.active = null;
      directory(view);
      if (route.mode === "legacy") send(view, "closed", null);
    } else route.active = null;
  }

  function receiveMetadata(event) {
    if (closing) return;
    if (event.type === "snapshot") {
      // An open reserved locally may be queued behind the initial metadata RPC.
      const provisional = [...summaryByThread.values()].flatMap((rows) =>
        [...rows.values()].filter((row) => row.provisional),
      );
      summaryByThread.clear();
      for (const row of [...provisional, ...event.terminals])
        summaries(row.threadId).set(row.terminalId, row);
      if (current) directory(current);
    } else if (event.type === "upsert") {
      const row = event.terminal;
      summaries(row.threadId).set(row.terminalId, row);
      if (current?.threadId === row.threadId) directory(current);
    } else if (event.type === "remove") {
      const view = current;
      const active = view?.threadId === event.threadId && view.route.active === event.terminalId;
      forget(event);
      if (!active && view?.threadId === event.threadId) directory(view);
    }
  }

  if (canRead)
    void rpc("subscribeTerminalMetadata", {}, receiveMetadata, metadataControl.signal).catch(() => {
      if (current && !closing)
        send(current, "terminalActionResult", {
          ok: false,
          error: "Could not load the terminal directory.",
        });
    });

  function writePort(target, snapshot) {
    const key = terminalKey(target);
    const { pid, supportsConditionalWrites } = snapshot;
    if (
      writers.get(key)?.pid === pid &&
      writers.get(key)?.conditional === supportsConditionalWrites
    )
      return;
    const writer = { pid, conditional: supportsConditionalWrites };
    writer.write = terminalWriter((input) => {
      if (writers.get(key) !== writer) return;
      const framed = input.bracketedPaste || input.plainWrite;
      if (framed && !pid) throw Error("Terminal process unavailable");
      if (framed && !supportsConditionalWrites && current?.attachment?.key !== key)
        throw Error("Reopen the terminal to finish the interrupted write");
      return rpc("terminal.write", {
        ...target,
        ...input,
        ...(pid && supportsConditionalWrites ? { expectedPid: pid } : {}),
      });
    });
    writers.set(key, writer);
  }

  function showSnapshot(view, session, snapshot, requestId) {
    if (snapshot.threadId !== view.threadId || snapshot.terminalId !== session.target.terminalId)
      return;
    const { history, status, pid, sequence } = snapshot;
    const row = summaries(view.threadId).get(snapshot.terminalId) ?? session.target;
    summaries(view.threadId).set(snapshot.terminalId, {
      ...row,
      label: snapshot.label ?? row.label,
      cwd: snapshot.cwd ?? row.cwd,
      worktreePath: snapshot.worktreePath ?? row.worktreePath,
      status,
      pid,
      provisional: false,
    });
    session.seq = sequence ?? -1;
    session.size = screenSize(snapshot, session.size);
    session.status = status;
    session.pid = pid;
    writePort(session.target, snapshot);
    directory(view);
    if (session.legacy) {
      if (stopped(status)) send(view, "closed", null);
      else send(view, "snapshot", history);
    } else {
      send(view, "terminalSnapshot", {
        terminalId: snapshot.terminalId,
        requestId,
        history,
        status,
        pid,
        error: snapshot.error,
        ...session.size,
      });
    }
    session.initialized = true;
    session.first.resolve();
  }

  function receiveTerminal(view, session, event) {
    if (current !== view || view.attachment !== session || closing) return;
    const { terminalId } = session.target;
    if (event.type === "snapshot" || event.type === "restarted") {
      showSnapshot(
        view,
        session,
        event.snapshot,
        session.initialized ? undefined : session.requestId,
      );
      return;
    }
    if (!session.initialized || event.threadId !== view.threadId || event.terminalId !== terminalId)
      return;
    if (event.sequence !== undefined) {
      if (event.sequence <= session.seq) return;
      session.seq = event.sequence;
    }
    if (event.type === "output") {
      if (session.legacy) send(view, "output", event.data);
      else send(view, "terminalOutput", { terminalId, data: event.data });
    } else if (event.type === "activity") {
      if (event.cols !== undefined && event.rows !== undefined) {
        const size = screenSize(event);
        if (size.cols !== session.size.cols || size.rows !== session.size.rows) {
          session.size = size;
          if (session.legacy) send(view, "resized", size);
          else send(view, "terminalResized", { terminalId, ...size });
        }
      }
    } else if (event.type === "cleared") {
      if (!session.legacy)
        send(view, "terminalSnapshot", {
          terminalId,
          history: event.pendingControlSequence ?? "",
          status: session.status,
          pid: session.pid,
          ...session.size,
        });
    } else if (event.type === "exited" || event.type === "error") {
      session.status = event.type;
      session.pid = null;
      writers.delete(session.key);
      const row = summaries(view.threadId).get(terminalId);
      if (row) summaries(view.threadId).set(terminalId, { ...row, status: event.type, pid: null });
      directory(view);
      if (session.legacy) {
        if (event.type === "error") send(view, "error", event.message);
        else {
          view.route.legacy = null;
          view.route.active = null;
          stopAttach(view);
          send(view, "closed", null);
        }
      }
    } else if (event.type === "closed") forget(session.target);
  }

  async function activate(view, row, size, { requestId, launch, legacy = false } = {}) {
    stopAttach(view);
    const target = { threadId: view.threadId, terminalId: row.terminalId };
    const session = {
      target,
      key: terminalKey(target),
      abort: new AbortController(),
      first: Promise.withResolvers(),
      size,
      requestId,
      legacy,
      initialized: false,
    };
    view.attachment = session;
    view.route.active = target.terminalId;
    view.route.mode = legacy ? "legacy" : "multiple";
    directory(view);
    const method = canOperate ? "terminal.attach" : "terminal.observe";
    const payload = canOperate ? { ...target, ...size, ...(launch ?? { resume: true }) } : target;
    const timer = setTimeout(
      () => session.first.reject(Error("Timed out opening the terminal.")),
      15_000,
    );
    const disconnected = () => {
      if (session.abort.signal.aborted) return;
      if (!session.initialized) session.first.reject(Error("Could not open the terminal."));
      else if (current === view && view.attachment === session) {
        stopAttach(view);
        view.route.active = null;
        directory(view);
        if (legacy) send(view, "closed", null);
        else
          send(view, "terminalActionResult", {
            terminalId: target.terminalId,
            ok: false,
            error: "Terminal disconnected. Reconnect to restore the view.",
          });
      }
    };
    void rpc(
      method,
      payload,
      (event) => receiveTerminal(view, session, event),
      session.abort.signal,
    ).then(disconnected, disconnected);
    try {
      await session.first.promise;
      return target.terminalId;
    } catch (error) {
      if (view.attachment === session) {
        stopAttach(view);
        view.route.active = null;
        directory(view);
      }
      throw error;
    } finally {
      clearTimeout(timer);
    }
  }

  function launchContext(view) {
    return {
      cwd: view.cwd,
      worktreePath: view.worktreePath,
      env: projectScriptRuntimeEnv({
        project: { cwd: view.workspaceRoot },
        worktreePath: view.worktreePath,
      }),
    };
  }

  async function create(view, size, requestId, legacy) {
    const rows = summaries(view.threadId);
    const terminalId = nextTerminalId([...rows.keys()], NodeCrypto.randomUUID());
    const row = { threadId: view.threadId, terminalId, status: "starting", provisional: true };
    const context = launchContext(view);
    owned.set(terminalKey(row), { threadId: view.threadId, terminalId, context, legacy });
    rows.set(terminalId, row);
    if (legacy) view.route.legacy = terminalId;
    try {
      return await activate(view, row, size, { requestId, launch: context, legacy });
    } catch (error) {
      if (current === view && summaries(view.threadId).get(terminalId)?.provisional) {
        // Keep cleanup ownership until a close is acknowledged, including an uncertain first attach.
        try {
          await rpc("terminal.close", { threadId: view.threadId, terminalId });
          forget(row);
          directory(view);
        } catch {
          summaries(view.threadId).delete(terminalId);
          directory(view);
        }
      }
      throw error;
    }
  }

  function select(target) {
    if (current) stopAttach(current);
    current = null;
    if (!target || closing) return;
    const route = routes.get(target.threadId) ?? {
      active: null,
      legacy: null,
      mode: "multiple",
      size: defaultSize,
    };
    routes.set(target.threadId, route);
    const view = { ...target, route, attachment: null };
    current = view;
    const active = summaries(view.threadId).get(route.active);
    if (active) {
      void activate(view, active, route.size, { legacy: route.mode === "legacy" }).catch(
        (error) => {
          if (route.mode === "legacy") send(view, "error", error.message);
        },
      );
    } else {
      route.active = null;
      directory(view);
    }
  }

  function prune(activeThreadIds) {
    for (const id of routes.keys()) if (!activeThreadIds.has(id)) routes.delete(id);
  }

  async function handle({ type, value, threadId, requestId }) {
    const view = current;
    const legacy = legacyCommands.has(type);
    let terminalId = legacy
      ? type === "open"
        ? view?.route.legacy
        : view?.route.active
      : value?.terminalId;
    const reply = (ok, error) => {
      if (closing) return;
      if (legacy) {
        if (!ok && current === view) emit("error", error);
      } else if (requestId !== undefined || !ok) {
        emit(
          "terminalActionResult",
          { terminalId, requestId, ok, ...(error ? { error } : {}) },
          threadId,
        );
      }
    };
    try {
      if (
        !view ||
        (!legacy && view.threadId !== threadId) ||
        (legacy && threadId !== undefined && view.threadId !== threadId)
      )
        throw Error(legacy ? "Select a thread first." : "Select the terminal's thread first.");
      if (!canOperate && (!canRead || !["terminalSelect", "terminalReconnect"].includes(type)))
        throw Error("Terminal operation requires terminal:operate.");
      if (type === "open" || type === "terminalNew") {
        const size = screenSize(value, view.route.size);
        view.route.size = size;
        const saved = type === "open" && summaries(view.threadId).get(view.route.legacy);
        if (saved && !stopped(saved.status)) {
          terminalId = saved.terminalId;
          if (view.attachment?.target.terminalId !== terminalId)
            await activate(view, saved, size, { requestId, legacy: true });
        } else terminalId = await create(view, size, requestId, legacy);
        return reply(true);
      }
      const row = summaries(view.threadId).get(terminalId);
      if (!row) {
        if (legacy) return;
        throw Error("That terminal is no longer available.");
      }
      if (["terminalSelect", "terminalReconnect", "terminalRestart"].includes(type)) {
        const size = screenSize(value, view.route.size);
        view.route.size = size;
        const ownedSession = owned.get(terminalKey(row));
        if (type === "terminalRestart" && (!ownedSession || !stopped(row.status)))
          throw Error("Only a stopped terminal created by this desktop can restart.");
        const launch =
          type === "terminalRestart"
            ? { ...ownedSession.context, restartIfNotRunning: true }
            : undefined;
        await activate(view, row, size, { requestId, launch });
      } else if (type === "close" || type === "terminalClose") {
        const target = { threadId: view.threadId, terminalId };
        const tabs = [...summaries(view.threadId).values()];
        const index = tabs.indexOf(row);
        const adjacent =
          !legacy && view.route.active === terminalId ? (tabs[index + 1] ?? tabs[index - 1]) : null;
        await rpc("terminal.close", { ...target, ...(legacy ? {} : { deleteHistory: true }) });
        forget(target);
        directory(view);
        if (
          adjacent &&
          current === view &&
          !view.route.active &&
          summaries(view.threadId).has(adjacent.terminalId)
        ) {
          await activate(view, adjacent, view.route.size).catch(() => {});
        }
      } else {
        const session = view.attachment;
        if (
          session?.target.terminalId !== terminalId ||
          !session.initialized ||
          session.status !== "running"
        ) {
          if (legacy) return;
          throw Error("Select a running terminal first.");
        }
        if (type === "resize" || type === "terminalResize") {
          const size = screenSize(value);
          await rpc("terminal.resize", { ...session.target, ...size });
          if (current === view && view.attachment === session) {
            view.route.size = size;
            // The server reports the actual shared grid via activity. Keep legacy resize acknowledgement.
            if (legacy) send(view, "resized", size);
          }
        } else if (type === "write" || type === "terminalWrite") {
          const writer = writers.get(session.key);
          if (!legacy && value.expectedPid !== undefined && value.expectedPid !== session.pid)
            throw Error("The terminal process changed. Reconnect before typing.");
          if (writer && row.pid !== writer.pid)
            throw Error("The terminal process changed. Reconnect before typing.");
          if (writer)
            await writer.write(
              legacy ? value : value.data,
              () =>
                current === view &&
                view.attachment === session &&
                writers.get(session.key) === writer &&
                summaries(view.threadId).get(terminalId)?.pid === writer.pid,
            );
        }
      }
      reply(true);
    } catch (error) {
      reply(
        false,
        error.message.startsWith("{") ? "The terminal request was not confirmed." : error.message,
      );
    }
  }

  async function close() {
    closing = true;
    select(null);
    metadataControl.abort();
    await Promise.allSettled(
      [...owned.values()]
        .filter((entry) => entry.legacy)
        .map(({ threadId, terminalId }) => rpc("terminal.close", { threadId, terminalId })),
    );
    owned.clear();
    summaryByThread.clear();
    writers.clear();
    routes.clear();
  }

  return { select, handle, prune, close };
}
