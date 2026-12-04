import { pinnedRows, togglePin } from "./pins.mjs";
import { readImage } from "./image-preview.mjs";
import * as NodeCrypto from "node:crypto";
import * as NodeReadline from "node:readline";
import { archiveEligible, archiveService } from "./archive.mjs";
import { checkedImages, sendWithImages, uploadImages } from "./attachments.mjs";
import { approvalLocks, approvalWorkspace } from "./approval.mjs";
import { composerDraftScope, existingConnection, http, openRpc } from "./connection.mjs";
import { openProject, reopenThread } from "./projects.mjs";
import { launchInput, projectThreadOptions } from "./native-thread.mjs";
import { startManagedLocal } from "./managed-local.mjs";
import { seedFixture, startFixture } from "./fixture.mjs";
import { isTerminalCommand, terminalRegistry } from "./terminal-registry.mjs";
import { transcriptStream } from "./transcript.mjs";
import { questionLocks, questionWorkspace } from "./questions.mjs";
import { runControl } from "./run-control.mjs";
import { createThreadSearch } from "./search.mjs";
import { scratchProject } from "./scratch.mjs";
import { providerSettingsService } from "./providers.mjs";
import { defaultsService } from "./settings.mjs";
import { workspaceFiles } from "./files.mjs";
import { checkpointChanges } from "./diff.mjs";
import { previewWorkspace } from "./preview.mjs";

const { randomUUID: id } = NodeCrypto;
const { createInterface } = NodeReadline;
const emit = (type, value, threadId) =>
  process.stdout.write(JSON.stringify({ type, value, threadId }) + "\n");
const report = (err) => emit("error", String(err));
const lines = createInterface({ input: process.stdin });
let shutdown = () => {};
let stopLocal = () => {};
let exiting = false;
async function stop(code = 0) {
  if (exiting) return;
  exiting = true;
  const timeout = setTimeout(() => process.exit(code), 1000);
  try {
    await shutdown();
  } finally {
    clearTimeout(timeout);
    await stopLocal();
    process.exit(code);
  }
}
lines.on("close", () => void stop());
process.stdout.on("error", () => void stop(1));
for (const sig of ["SIGINT", "SIGTERM"]) process.once(sig, () => void stop());

try {
  const replay = process.argv.includes("--replay");
  const external = replay ? null : existingConnection(process.env);
  const fixture = replay ? await startFixture() : null;
  const local =
    !replay && !external
      ? await startManagedLocal((stop) => {
          stopLocal = stop;
        })
      : null;
  const origin = (external ?? fixture ?? local).origin;
  const headers = (external ?? local)?.headers ?? {};
  const request = http(origin, headers);
  if (fixture) {
    const auth = await request("/api/auth/browser-session", { credential: fixture.credential });
    headers.cookie = auth.headers
      .getSetCookie()
      .find((c) => c.startsWith("t3_dev_session_"))
      ?.split(";")[0];
    if (!headers.cookie) throw Error("Session cookie missing");
  }
  const session = await request("/api/auth/session")
    .then((res) => res.json())
    .catch(() => null);
  const scopes =
    session?.authenticated === true ? (session.permissions ?? session.scopes ?? []) : [];
  const canAnswer = scopes.includes("orchestration:operate");
  const rpc = await openRpc(origin, request, () => {
    if (!exiting) {
      report("Disconnected from T3 server");
      void stop(1);
    }
  });
  const searchThreads = createThreadSearch(rpc, (result) => emit("searchResults", result));
  const initial = fixture ? await seedFixture(rpc, request, fixture.cwd) : null;
  const initialShell = await readShell();
  let shell = initialShell;
  let current = null;
  async function readShell() {
    const { projects, threads, snapshotSequence } = await (
      await request("/api/orchestration/shell")
    ).json();
    const active = projects.filter((p) => !p.archivedAt);
    const projectIds = new Set(active.map((p) => p.id));
    return {
      snapshotSequence,
      projects: active,
      threads: threads.filter((t) => !t.archivedAt && projectIds.has(t.projectId)),
    };
  }
  const archives = archiveService(canAnswer, readShell, rpc);
  const scratch = scratchProject(rpc, canAnswer, (value) => emit("scratchAvailability", value));
  const defaults = defaultsService(scopes, rpc, readShell);
  const providers = providerSettingsService(rpc, new Set(scopes), (value) =>
    emit("providerSettings", value),
  );
  function workspace(live = false) {
    emit(live ? "workspaceChanged" : "workspace", {
      projects: shell.projects.map(({ id, title }) => ({ id, title })),
      threads: shell.threads.map(({ id, projectId, title }) => ({ id, projectId, title })),
      selectedThreadId: current?.threadId ?? null,
    });
    emit(live ? "pinsChanged" : "pinnedThreads", {
      rows: pinnedRows(shell.threads),
      ids: shell.threads.filter((t) => t.pinnedAt).map((t) => t.id),
    });
    emit(live ? "archiveChanged" : "archiveState", {
      canOperate: canAnswer,
      eligible: canAnswer ? shell.threads.filter(archiveEligible).map((t) => t.id) : [],
    });
  }
  const terminals = terminalRegistry(rpc, scopes, emit);
  const locks = approvalLocks();
  const answering = questionLocks();
  function leave() {
    const old = current;
    current = null;
    old?.abort.abort();
    terminals.select(null);
  }
  let stopSidebar = () => {};
  shutdown = () => {
    stopSidebar();
    providers.close();
    leave();
    return terminals.close();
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
      worktreePath: thread.worktreePath ?? null,
    };
    current = ctx;
    workspace();
    const scopedError = (err) => {
      if (current === ctx) report(err);
    };
    const transcript = transcriptStream(threadId, ctx.abort.signal, (messages) =>
      emit("chat", messages, threadId),
    );
    ctx.transcript = transcript;
    ctx.questions = questionWorkspace(
      threadId,
      ctx.abort.signal,
      canAnswer,
      (rows) => emit("questions", rows, threadId),
      (command) => rpc("orchestration.dispatchCommand", command),
      answering,
    );
    ctx.files = workspaceFiles(
      ctx.cwd,
      scopes,
      ctx.abort.signal,
      rpc,
      (result) => emit("fileResult", result, threadId),
      transcript.planContents,
    );
    emit("fileAccess", ctx.files.access, threadId);
    ctx.changes = checkpointChanges(threadId, ctx.abort.signal, rpc, (type, value) =>
      emit(type, value, threadId),
    );
    ctx.stop = runControl(threadId, ctx.abort.signal, canAnswer, rpc, (state) =>
      emit("runControl", state, threadId),
    );
    ctx.approvals = approvalWorkspace(
      thread,
      ctx.abort.signal,
      canAnswer,
      (rows) => emit("approvals", rows, threadId),
      rpc,
      scopedError,
      locks,
      ctx.questions.attach,
      ctx.stop.observe,
    );
    rpc(
      "orchestration.subscribeThread",
      { threadId },
      (item) => {
        transcript(item);
        ctx.changes.receive(item);
        ctx.approvals.receive(item);
      },
      ctx.abort.signal,
    ).catch(scopedError);
    terminals.select({
      threadId,
      cwd: ctx.cwd,
      worktreePath: ctx.worktreePath,
      workspaceRoot: project.workspaceRoot,
    });
  }
  let refreshVersion = 0;
  async function command({ type, value, threadId: expected, requestId, afterDeclines }) {
    if (isTerminalCommand(type))
      return terminals.handle({ type, value, threadId: expected, requestId });
    if (type === "providerSettings") return providers.handle(value);
    if (type === "readDefaults" || type === "saveDefaults")
      return emit("settingsDefaults", await defaults(type, requestId, value));
    if (type === "searchThreads") return searchThreads(value, shell);
    if (type === "select") return select(value);
    if (type === "startScratch") {
      const result = await scratch.open(requestId, async () => {
        await command({ type: "refresh" });
        return shell.projects;
      });
      return emit("scratchResult", result);
    }
    if (type === "archivedThreads") {
      try {
        return emit("archivedThreads", { requestId, rows: await archives.list() });
      } catch {
        return emit("archivedThreads", { requestId, error: "Could not load archived threads." });
      }
    }
    if (type === "togglePin") {
      try {
        await togglePin(value, requestId, canAnswer, readShell, rpc);
        await command({ type: "refresh" });
        emit("pinResult", { requestId, ok: true });
      } catch {
        emit("pinResult", {
          requestId,
          ok: false,
          error: "Could not change the pin. Refresh the workspace and check your permissions.",
        });
      }
      return;
    }
    if (type === "renameThread") {
      try {
        if (
          !canAnswer ||
          typeof requestId !== "string" ||
          !/^[A-Za-z0-9_-]{1,128}$/.test(requestId) ||
          typeof value?.title !== "string" ||
          !value.title.trim()
        )
          throw Error();
        const candidate = (await readShell()).threads.find((t) => t.id === value.threadId);
        if (!candidate || candidate.title !== value.original) throw Error();
        await rpc("orchestration.dispatchCommand", {
          type: "thread.metadata.update",
          commandId: "native-rename-" + requestId,
          threadId: candidate.id,
          title: value.title.trim(),
        });
        await command({ type: "refresh" });
        emit("renameResult", { requestId });
      } catch {
        emit("renameResult", {
          requestId,
          error: "Could not rename this thread. Refresh and check its title and your permissions.",
        });
      }
      return;
    }
    if (type === "archiveThread" || type === "restoreThread") {
      const meta = {
        requestId,
        threadId: value?.threadId,
        projectId: value?.projectId,
        action: type,
      };
      const previous = current;
      try {
        await archives.change(type, value);
      } catch {
        return emit("archiveResult", {
          ...meta,
          ok: false,
          error:
            "Change was not confirmed. Refresh the thread list and check session permissions and thread activity.",
        });
      }
      let archivedRow;
      if (type === "archiveThread") {
        archivedRow = await archives.list().then(
          (rows) => rows.find((row) => row.threadId === value.threadId),
          () => undefined,
        );
      }
      const wasSelected =
        (current === previous || current === null) && previous?.threadId === value.threadId;
      try {
        await command({ type: "refresh" });
      } catch {
        report("Thread changed on the server. Refresh the workspace to update its list.");
      }
      return emit("archiveResult", { ...meta, ok: true, wasSelected, archivedRow });
    }
    if (type === "browseProject" || type === "openProject") {
      const response = type === "browseProject" ? "projectFolders" : "projectOpened";
      const correlation = value?.requestId;
      const cwd = current?.cwd;
      try {
        if (type === "browseProject") {
          const listing = await rpc("filesystem.browse", {
            partialPath: value.path.trim() || "~",
            ...(cwd ? { cwd } : {}),
          });
          return emit(response, { requestId: correlation, ...listing });
        }
        const { projects } = await (await request("/api/orchestration/shell")).json();
        const projectId = await openProject(value, cwd, projects, rpc);
        const latest = await readShell();
        ++refreshVersion;
        shell = latest;
        workspace();
        return emit(response, {
          requestId: correlation,
          projectId,
          threadId: reopenThread(latest.threads, projectId),
        });
      } catch (error) {
        const failures = {
          browseProject:
            "Could not browse this folder. Check the server path and filesystem permissions.",
          openProject:
            "Could not open this project. Check the server path and project permissions.",
        };
        const message = String(error.message);
        return emit(response, {
          requestId: correlation,
          error: [
            "Relative paths require an active project.",
            "Windows-style paths are only supported on Windows.",
            "Enter a project folder.",
          ].includes(message)
            ? message
            : failures[type],
        });
      }
    }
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
        choices = await projectThreadOptions(
          project,
          await rpc("server.getConfig", {}),
          rpc,
          creating ? value.instanceId : undefined,
        );
      } catch {
        return emit(response, {
          ...base,
          error: "Could not read this project's configured models.",
        });
      }
      if (!creating) return emit(response, { projectId, ...choices });
      if (!canAnswer)
        return emit(response, {
          ...base,
          error: "Creating a thread requires orchestration:operate permission.",
        });
      let input;
      let checked;
      try {
        checked = value.images === undefined ? [] : checkedImages(value.images);
        input = launchInput(
          value,
          choices,
          checked.map(({ metadata }) => metadata),
        );
      } catch (e) {
        return emit(response, { ...base, error: e.message });
      }
      try {
        const { threadId, projection, sequence } = checked.length
          ? await uploadImages({ checked, rpc, origin }, (attachments) =>
              rpc("orchestration.launchThread", {
                ...input,
                initialMessage: { ...input.initialMessage, attachments },
              }),
            )
          : await rpc("orchestration.launchThread", input);
        ++refreshVersion;
        shell = {
          ...shell,
          snapshotSequence: Math.max(shell.snapshotSequence ?? 0, sequence ?? 0),
          threads: [...shell.threads.filter((t) => t.id !== threadId), projection.thread],
        };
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
      void scratch.probe();
      const version = ++refreshVersion;
      const latest = await readShell();
      if (version !== refreshVersion) return;
      shell = latest;
      const activeThreadIds = new Set(latest.threads.map((thread) => thread.id));
      terminals.prune(activeThreadIds);
      if (current && !shell.threads.some((t) => t.id === current.threadId)) return select(null);
      return workspace();
    }
    const ctx = current;
    if (type === "preview") {
      if (!ctx || ctx.threadId !== expected) return;
      ctx.preview ??= previewWorkspace({
        origin,
        threadId: ctx.threadId,
        signal: ctx.abort.signal,
        scopes,
        request,
        rpc,
        emit: (kind, payload) => emit(kind, payload, ctx.threadId),
      });
      return ctx.preview(value);
    }
    if (type === "stopThread") {
      const meta = { threadId: expected, requestId };
      try {
        if (!ctx || ctx.threadId !== expected || typeof requestId !== "string" || !requestId)
          throw Error("Select a thread first");
        await ctx.stop.stop(value?.version);
        emit("stopResult", { ...meta, ok: true });
      } catch {
        emit("stopResult", {
          ...meta,
          ok: false,
          error: "Stop was not confirmed. Check the thread before retrying.",
        });
      }
      return;
    }
    if (type === "respondQuestion" || type === "dismissQuestion") {
      const meta = { threadId: expected, requestId, questionRequestId: value?.questionRequestId };
      try {
        if (!ctx || ctx.threadId !== expected || typeof requestId !== "string" || !requestId)
          throw Error("Review the selected thread.");
        await ctx.questions.respond(value, type === "dismissQuestion");
        emit("questionResult", { ...meta, ok: true });
      } catch {
        emit("questionResult", {
          ...meta,
          ok: false,
          error:
            "The question response was not confirmed. Review the current question before responding.",
        });
      }
      return;
    }
    if (type === "respondApproval" || type === "declineApprovals") {
      const single = type === "respondApproval";
      const result = single ? "approvalResult" : "declineApprovalsResult";
      const meta = {
        threadId: expected,
        requestId,
        ...(single ? { approvalId: value?.approvalId } : {}),
      };
      try {
        if (!ctx || ctx.threadId !== expected || typeof requestId !== "string" || !requestId)
          throw Error("Review the selected thread.");
        if (single) await ctx.approvals.respond(value);
        else await ctx.approvals.declineAll(requestId, value?.approvals);
        emit(result, { ...meta, ok: true });
      } catch {
        emit(result, {
          ...meta,
          ok: false,
          error:
            "Approval response was not confirmed. Review the current requests before responding.",
        });
      }
      return;
    }
    if (type === "send") {
      const correlated = typeof requestId === "string";
      const withImages = typeof value === "object" && value !== null;
      const threadId = expected ?? ctx?.threadId;
      try {
        if (!ctx || threadId !== ctx.threadId || (correlated && !expected))
          throw Error("Select a thread first");
        ctx.questions.guardSend();
        ctx.approvals.guardSend(afterDeclines, !withImages);
        if (withImages) {
          if (!correlated) throw Error("Image messages require a correlated send.");
          await sendWithImages({
            value,
            threadId,
            rpc,
            origin,
            canOperate: canAnswer,
            guard: () => {
              if (current !== ctx) throw Error("The selected thread changed during image upload.");
              ctx.questions.guardSend();
              ctx.approvals.guardSend(afterDeclines);
            },
          });
        } else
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
            error: withImages
              ? "The image message was not confirmed. Your draft is available to retry."
              : "Send was not confirmed. Check the thread and session permissions before retrying.",
          });
        else if (current === ctx) report(err);
      }
      return;
    }

    if (type === "readImage") {
      const { messageId, attachmentId } = value ?? {};
      const response = { requestId, attachmentId };
      if (!ctx || expected !== ctx.threadId)
        return emit(
          "imageResult",
          { ...response, error: "Image is unavailable in this thread." },
          expected,
        );
      const { threadId } = ctx;
      const signal = ctx.abort.signal;
      try {
        const image = ctx.transcript.image(messageId, attachmentId);
        const data = await readImage({ image, origin, rpc, signal });
        if (ctx.transcript.image(messageId, attachmentId) === undefined)
          throw Error("Image replaced.");
        if (!signal.aborted) emit("imageResult", { ...response, data }, threadId);
      } catch {
        if (!signal.aborted)
          emit("imageResult", { ...response, error: "Could not preview the image." }, threadId);
      }
      return;
    }
    if (!ctx || (expected !== undefined && expected !== ctx.threadId))
      throw Error("Select a thread first");
    if (type === "workspaceFile" && expected === ctx.threadId)
      return ctx.files.run(requestId, value);
    if (type === "readDiff") return ctx.changes.read(requestId, value);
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
      ? { mode: "fixture", origin, port: fixture.port, home: fixture.home, canUpload: canAnswer }
      : {
          mode: local ? "local" : "existing",
          origin,
          canUpload: canAnswer,
          draftScope: composerDraftScope(origin, session, local?.home),
        },
  );
  select(initial);
  void scratch.probe();
  // Load the richer presentation after the ordinary workspace handshake.
  void import("./sidebar.mjs")
    .then(({ watchSidebar }) => {
      if (exiting) return;
      stopSidebar = watchSidebar({
        rpc,
        initial: initialShell,
        update(value, next) {
          if (next.snapshotSequence < shell.snapshotSequence) return;
          const signature = (state) =>
            JSON.stringify([
              state.projects.map((p) => [p.id, p.title]),
              state.threads.map((t) => [
                t.id,
                t.projectId,
                t.title,
                !!t.pinnedAt,
                archiveEligible(t),
              ]),
            ]);
          const changed = signature(shell) !== signature(next);
          shell = next;
          const removed = current && !shell.threads.some((t) => t.id === current.threadId);
          if (removed) leave();
          if (removed || changed) workspace(true);
          emit("sidebar", value);
        },
        unavailable: () => emit("sidebar", null),
      });
    })
    .catch(() => emit("sidebar", null));
} catch (e) {
  report(e);
  await stop(1);
}
