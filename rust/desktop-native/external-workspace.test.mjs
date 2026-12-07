import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeURL from "node:url";
import * as NodeUtil from "node:util";
import { http, openRpc } from "./connection.mjs";
import { verifyArchive } from "./archive-smoke.mjs";
import { verifyAttachments } from "./attachments-smoke.mjs";
import { verifyFiles } from "./files-smoke.mjs";
import { verifyDefaults } from "./settings-smoke.mjs";
import { checkpointFixture } from "./diff-smoke.mjs";
import { verifyStop } from "./stop-smoke.mjs";
import { verifySidebarSearch } from "./search-smoke.mjs";
import { verifyTerminalLifecycle } from "./terminal-lifecycle.mjs";
import { scratchFixtureSettings, verifyScratch } from "./scratch-smoke.mjs";
import { verifyPreview } from "./preview-smoke.mjs";
import { startFixture } from "./fixture.mjs";
import { providerFixtureSettings, verifyProviderSettings } from "./provider-settings-smoke.mjs";

const assert = NodeAssert;
const { execFile, spawn } = NodeChildProcess;
const { randomUUID } = NodeCrypto;
const { on, once } = NodeEvents;
const { existsSync } = NodeFS;
const { createInterface } = NodeReadline;
const { fileURLToPath } = NodeURL;
const { promisify } = NodeUtil;

const root = fileURLToPath(new URL("../../", import.meta.url));
const backend = fileURLToPath(new URL("./backend.mjs", import.meta.url));
const serverEntry = existsSync(new URL("../../apps/server/dist/bin.mjs", import.meta.url))
  ? "apps/server/dist/bin.mjs"
  : "apps/server/src/bin.ts";
const sidebarOnly = process.argv.includes("--sidebar-only");
const previewOnly = process.argv.includes("--preview-only");
const scratchOnly = process.argv.includes("--scratch-only");
const settingsOnly = process.argv.includes("--settings-only");
const terminalsOnly = process.argv.includes("--terminals-only");
const filesOnly = process.argv.includes("--files-only");
const providersOnly = process.argv.includes("--providers-only");
const stopOnly = process.argv.includes("--stop-only");
const attachmentsOnly = process.argv.includes("--attachments-only");
assert.ok(
  [
    scratchOnly,
    sidebarOnly,
    previewOnly,
    stopOnly,
    attachmentsOnly,
    filesOnly,
    settingsOnly,
    providersOnly,
    terminalsOnly,
  ].filter(Boolean).length <= 1,
  "Choose one focused fixture",
);
const [bundleFlag, bundlePath, ...extraArgs] = process.argv
  .slice(2)
  .filter(
    (arg) =>
      arg !== "--sidebar-only" &&
      arg !== "--scratch-only" &&
      arg !== "--preview-only" &&
      arg !== "--stop-only" &&
      arg !== "--attachments-only" &&
      arg !== "--files-only" &&
      arg !== "--providers-only" &&
      arg !== "--settings-only" &&
      arg !== "--terminals-only",
  );
assert.ok(
  bundleFlag === undefined ||
    (bundleFlag === "--bundled-runtime" && bundlePath && extraArgs.length === 0),
  "Use --bundled-runtime <path to extracted desktop-runtime/backend.mjs>",
);
const bundled = bundlePath && NodePath.resolve(bundlePath);
if (bundled) {
  const relative = NodePath.relative(root, bundled);
  assert.ok(
    NodePath.isAbsolute(relative) || relative.startsWith(".." + NodePath.sep),
    "Extract the bundle outside the checkout",
  );
}

const environment = { ...process.env };
delete environment.T3_NATIVE_SERVER_URL;
delete environment.T3_NATIVE_SESSION_TOKEN;

function launchBridge(env) {
  const script = env.T3_NATIVE_SERVER_URL && bundled ? bundled : backend;
  const interpreter =
    script === bundled
      ? // oxlint-disable-next-line t3code/no-global-process-runtime -- This relocation check launches the host-specific bundled interpreter.
        NodePath.join(NodePath.dirname(script), NodeOS.platform() === "win32" ? "node.exe" : "node")
      : process.execPath;
  const child = spawn(interpreter, env.T3_NATIVE_SERVER_URL ? [script] : [script, "--replay"], {
    cwd: script === backend ? root : NodePath.dirname(script),
    env,
    stdio: ["pipe", "pipe", "inherit"],
    windowsHide: true,
  });
  const exited = once(child, "exit");
  const lines = createInterface({ input: child.stdout });
  const wait = new AbortController();
  const events = on(lines, "line", { close: ["close"], signal: wait.signal });
  return {
    send(type, value, threadId, requestId) {
      child.stdin.write(JSON.stringify({ type, value, threadId, requestId }) + "\n");
    },
    async next(type, matches = () => true) {
      const timeout = setTimeout(() => wait.abort(), 180_000);
      try {
        for (;;) {
          const { done, value } = await events.next();
          if (done) throw Error("Bridge exited before " + type);
          const event = JSON.parse(value[0]);
          if (process.env.T3_NATIVE_TRACE_TESTS)
            console.error(
              child.pid,
              "waiting",
              type,
              "observed",
              event.type,
              event.type === "runControl"
                ? JSON.stringify(event.value)
                : (event.value?.error ?? ""),
            );
          if (event.type === type && matches(event.value)) return event.value;
          if (event.type === "error") throw Error(event.value);
        }
      } catch (error) {
        throw new Error("Waiting for bridge event " + type, { cause: error });
      } finally {
        clearTimeout(timeout);
      }
    },
    async stop() {
      await events.return();
      child.stdin.end();
      const kill = setTimeout(() => child.kill(), 5000);
      try {
        return await exited;
      } finally {
        clearTimeout(kill);
      }
    },
  };
}

async function issue(home, ...scopes) {
  const result = await promisify(execFile)(
    process.execPath,
    [
      serverEntry,
      "auth",
      "session",
      "issue",
      "--base-dir",
      home,
      "--dev-url",
      "http://127.0.0.1:1",
      "--ttl",
      "10m",
      "--token-only",
      ...scopes.flatMap((scope) => ["--scope", scope]),
    ],
    { cwd: root, env: environment, timeout: 30_000, windowsHide: true },
  );
  const token = result.stdout.trim();
  assert.ok(token && !/\s/.test(token), "token command must return a single credential");
  return token;
}

async function browseExisting(origin, token, expected, firstThread, secondThread) {
  const bridge = launchBridge({
    ...environment,
    T3_NATIVE_SERVER_URL: origin,
    T3_NATIVE_SESSION_TOKEN: token,
  });
  let exit;
  try {
    const { draftScope, ...ready } = await bridge.next("ready");
    assert.match(draftScope, /^[0-9a-f]{64}$/);
    assert.deepEqual(ready, { mode: "existing", origin, canUpload: false });
    assert.deepEqual(await bridge.next("workspace"), { ...expected, selectedThreadId: null });

    bridge.send("select", firstThread);
    assert.equal((await bridge.next("workspace")).selectedThreadId, firstThread);
    const firstChat = await bridge.next("chat");
    assert.ok(
      firstChat.some(({ role, text }) => role === "user" && text === "First fixture prompt"),
    );

    bridge.send("select", secondThread);
    assert.equal((await bridge.next("workspace")).selectedThreadId, secondThread);
    assert.deepEqual(
      await bridge.next("chat"),
      [],
      "the second thread must replace the first transcript",
    );

    bridge.send("send", "This must never be dispatched", firstThread);
    assert.match(await bridge.next("error"), /select a thread first/i);
    bridge.send("send", "Read-only scopes must reject this", secondThread);
    assert.match(await bridge.next("error"), /orchestration:operate/);
    const deniedId = randomUUID();
    const privateDraft = "Unsent private draft";
    bridge.send("send", privateDraft, secondThread, deniedId);
    const denied = await bridge.next("sendResult");
    assert.deepEqual(denied, {
      threadId: secondThread,
      requestId: deniedId,
      ok: false,
      error: "Send was not confirmed. Check the thread and session permissions before retrying.",
    });
    const projectId = expected.projects[0].id;
    bridge.send("threadOptions", { projectId });
    const choices = await bridge.next("threadOptions");
    const option = choices.models.find((m) => m.instanceId === "native-replay");
    assert.ok(option, "fixture's configured model is readable");
    const createId = randomUUID();
    bridge.send("createThread", {
      projectId,
      requestId: createId,
      title: "Refused thread",
      instanceId: option.instanceId,
      model: option.model,
    });
    const refused = await bridge.next("threadCreated");
    assert.equal(refused.requestId, createId);
    assert.match(refused.error, /orchestration:operate/);
    assert.equal(refused.threadId, undefined);
    bridge.send("open", { cols: 80, rows: 24 }, secondThread);
    assert.match(await bridge.next("error"), /terminal:operate/);

    bridge.send("select", firstThread);
    assert.equal((await bridge.next("workspace")).selectedThreadId, firstThread);
    assert.deepEqual(await bridge.next("chat"), firstChat);
  } finally {
    exit = await bridge.stop();
  }
  assert.deepEqual(exit, [0, null]);
}

async function verifyFirstSend(origin, token, readToken, projectId, rpc, shell, changes) {
  const bridge = launchBridge({
    ...environment,
    T3_NATIVE_SERVER_URL: origin,
    T3_NATIVE_SESSION_TOKEN: token,
  });
  try {
    await bridge.next("ready");
    await bridge.next("workspace");
    const before = await shell();
    bridge.send("threadOptions", { projectId });
    const { models, modes } = await bridge.next("threadOptions");
    const model = models.find(
      (option) => option.instanceId === "native-replay" && option.model === "showcase",
    );
    assert.ok(model, "the recorded approval scenario is available");
    assert.equal(
      (await shell()).threads.length,
      before.threads.length,
      "opening a draft does not create a server thread",
    );
    const prompt = "Run the recorded write approval.";
    const draft = {
      projectId,
      instanceId: model.instanceId,
      model: model.model,
      prompt,
      requestId: randomUUID(),
    };
    assert.ok(
      modes[model.instanceId].some((mode) => mode.id === "approval-required" && !mode.reason),
    );
    bridge.send("createThread", { ...draft, runtimeMode: "unknown", requestId: randomUUID() });
    assert.match((await bridge.next("threadCreated")).error, /permission mode/i);
    assert.equal((await shell()).threads.length, before.threads.length);
    draft.runtimeMode = "approval-required";
    bridge.send("createThread", draft);
    const created = await bridge.next("threadCreated");
    assert.ok(created.threadId, created.error);
    const { threadId } = created;
    assert.equal((await bridge.next("workspace")).selectedThreadId, threadId);
    const projection = () => rpc("orchestration.getThreadProjection", { threadId });
    assert.deepEqual(
      (await projection()).messages.filter((m) => m.role === "user").map((m) => m.text),
      [prompt],
    );
    // The explicit retry must resume the first send even if the earlier response was lost.
    bridge.send("createThread", draft);
    assert.equal((await bridge.next("threadCreated")).threadId, threadId);
    assert.equal((await shell()).threads.length, before.threads.length + 1);
    assert.deepEqual(
      (await projection()).messages.filter((m) => m.role === "user").map((m) => m.text),
      [prompt],
    );
    const readOnly = launchBridge({
      ...environment,
      T3_NATIVE_SERVER_URL: origin,
      T3_NATIVE_SESSION_TOKEN: readToken,
    });
    try {
      await readOnly.next("ready");
      await readOnly.next("workspace");
      readOnly.send("select", threadId);
      const [observed] = await readOnly.next("approvals", (rows) => rows.length > 0);
      assert.equal(observed.canRespond, false);
      const declinedId = randomUUID();
      readOnly.send(
        "respondApproval",
        {
          ownerThreadId: observed.ownerThreadId,
          approvalId: observed.requestId,
          version: observed.version,
          decision: observed.options[0].decision,
        },
        threadId,
        declinedId,
      );
      assert.equal(
        (await readOnly.next("approvalResult", (result) => result.requestId === declinedId)).ok,
        false,
      );
      // Reattach so the pending request must also survive selection changes.
      bridge.send("select", null);
      await bridge.next("workspace", (value) => value.selectedThreadId === null);
      bridge.send("select", threadId);
      const actionable = await bridge.next("approvals", (rows) =>
        rows.some((row) => row.requestId === observed.requestId && row.canRespond),
      );
      const request = actionable.find((row) => row.requestId === observed.requestId);
      assert.equal(request.ownerThreadId, threadId);
      const option = request.options.find((option) => option.decision === "accept");
      assert.ok(option, "the recorded operation offers one-time approval");
      const stale = randomUUID();
      bridge.send(
        "respondApproval",
        {
          ownerThreadId: threadId,
          approvalId: request.requestId,
          version: "obsolete",
          decision: option.decision,
        },
        threadId,
        stale,
      );
      assert.equal(
        (await bridge.next("approvalResult", (result) => result.requestId === stale)).ok,
        false,
      );
      await changes.modify();
      const respond = randomUUID();
      bridge.send(
        "respondApproval",
        {
          ownerThreadId: request.ownerThreadId,
          approvalId: request.requestId,
          version: request.version,
          decision: option.decision,
        },
        threadId,
        respond,
      );
      assert.equal(
        (await bridge.next("approvalResult", (result) => result.requestId === respond)).ok,
        true,
      );
      await readOnly.next("approvals", (rows) =>
        rows.every((row) => row.requestId !== observed.requestId),
      );
      await bridge.next("chat", (rows) =>
        rows.some(
          (row) =>
            row.role === "assistant" &&
            !row.streaming &&
            row.text.endsWith("send it again as often as you need."),
        ),
      );
      await changes.verify(readOnly, threadId);
    } finally {
      await readOnly.stop();
    }
  } finally {
    await bridge.stop();
  }
}

async function verifyProject(origin, operator, reader, home) {
  const path = NodePath.join(home, "native sample");
  const open = { requestId: randomUUID(), path };
  for (const token of [reader, operator]) {
    const bridge = launchBridge({
      ...environment,
      T3_NATIVE_SERVER_URL: origin,
      T3_NATIVE_SESSION_TOKEN: token,
    });
    try {
      await bridge.next("ready");
      await bridge.next("workspace");
      bridge.send("openProject", open);
      const result = await bridge.next(
        "projectOpened",
        (item) => item.requestId === open.requestId,
      );
      if (token === reader) {
        assert.ok(result.error);
        assert.equal(existsSync(path), false);
        continue;
      }
      assert.ok(result.projectId, result.error);
      bridge.send("refresh");
      const snapshot = await bridge.next("workspace", (value) =>
        value.projects.some((p) => p.id === result.projectId),
      );
      assert.equal(snapshot.projects.find((p) => p.id === result.projectId).title, "native sample");
      bridge.send("openProject", { path, requestId: randomUUID() });
      assert.equal((await bridge.next("projectOpened")).projectId, result.projectId);
      const requestId = randomUUID();
      bridge.send("browseProject", { requestId, path: home + NodePath.sep });
      const folders = await bridge.next("projectFolders", (item) => item.requestId === requestId);
      assert.ok(
        folders.entries?.some((folder) => folder.name === "native sample"),
        folders.error || JSON.stringify(folders),
      );
    } finally {
      await bridge.stop();
    }
  }
}

async function verifyQuestion(origin, token, projectId) {
  const bridge = launchBridge({
    ...environment,
    T3_NATIVE_SERVER_URL: origin,
    T3_NATIVE_SESSION_TOKEN: token,
  });
  try {
    await bridge.next("ready");
    await bridge.next("workspace");
    bridge.send("createThread", {
      projectId,
      requestId: randomUUID(),
      prompt: "Replay the planning question.",
      instanceId: "native-replay",
      model: "question",
    });
    const created = await bridge.next("threadCreated");
    assert.ok(created.threadId, created.error);
    const { threadId } = created;
    const rows = await bridge.next("questions", (rows) =>
      rows.some((row) => row.state === "ready" && row.responseCapability === "live"),
    );
    const row = rows.find((row) => row.state === "ready" && row.responseCapability === "live");
    assert.equal(row.ownerThreadId, threadId);
    const question = row.questions.find((q) => q.id === "schema_vs_ui_flexibility");
    assert.ok(question, "structured question retains the agent's question ID");
    const selected = "Strict schemas (Recommended)";
    assert.ok(question.options.some((option) => option.label === selected));
    const requestId = randomUUID();
    bridge.send(
      "respondQuestion",
      {
        ownerThreadId: threadId,
        questionRequestId: row.requestId,
        version: row.version,
        answers: { [question.id]: selected },
      },
      threadId,
      requestId,
    );
    const confirmed = await bridge.next(
      "questionResult",
      (answer) => answer.requestId === requestId,
    );
    assert.equal(confirmed.ok, true, confirmed.error);
    await bridge.next("chat", (messages) =>
      messages.some(
        (message) =>
          message.role === "assistant" &&
          !message.streaming &&
          message.text.includes("plan questions fixture complete"),
      ),
    );
  } finally {
    await bridge.stop();
  }
}

const fixture = providersOnly || scratchOnly ? null : launchBridge(environment);
let fixtureExit;
async function runFixture() {
  const { mode, origin, home } = await fixture.next("ready");
  assert.equal(mode, "fixture");
  const workspace = await fixture.next("workspace");
  assert.equal(workspace.projects.length, 1);
  assert.equal(workspace.threads.length, 1);
  const { selectedThreadId: firstThread } = workspace;
  if (sidebarOnly) {
    const token = await issue(home, "orchestration:read", "orchestration:operate");
    const rpc = await openRpc(origin, http(origin, { authorization: "Bearer " + token }), () => {});
    const reader = launchBridge({
      ...environment,
      T3_NATIVE_SERVER_URL: origin,
      T3_NATIVE_SESSION_TOKEN: await issue(home, "orchestration:read"),
    });
    try {
      await reader.next("ready");
      await reader.next("workspace");
      const first = await reader.next("sidebar");
      assert.ok(first?.combined.includes(firstThread), "Initial active thread from the real shell");
      assert.ok(first.groups.some((g) => g.members.includes(workspace.projects[0].id)));
      reader.send("select", firstThread);
      await reader.next("workspace", (value) => value.selectedThreadId === firstThread);
      await rpc("orchestration.dispatchCommand", {
        type: "thread.settle",
        commandId: randomUUID(),
        threadId: firstThread,
      });
      const settled = await reader.next("sidebar", (v) => v?.settled.includes(firstThread));
      assert.ok(!settled.combined.includes(firstThread));
      reader.send("refresh");
      assert.equal(
        (await reader.next("workspace")).selectedThreadId,
        firstThread,
        "repository enrichment and live shelf movement preserve thread selection",
      );
      await rpc("orchestration.dispatchCommand", {
        type: "thread.unsettle",
        commandId: randomUUID(),
        threadId: firstThread,
        reason: "user",
      });
      await reader.next(
        "sidebar",
        (v) => v?.combined.includes(firstThread) && !v.settled.includes(firstThread),
      );
    } finally {
      await reader.stop();
    }
    return;
  }
  if (previewOnly) {
    const read = await issue(home, "orchestration:read");
    const operate = await issue(home, "orchestration:read", "preview:operate");
    const scoped = (token) =>
      launchBridge({
        ...environment,
        T3_NATIVE_SERVER_URL: origin,
        T3_NATIVE_SESSION_TOKEN: token,
      });
    const reader = scoped(read);
    const operator = scoped(operate);
    try {
      await verifyPreview({ thread: firstThread, reader, operator });
    } finally {
      await Promise.all([reader.stop(), operator.stop()]);
    }
    return;
  }
  const [project] = workspace.projects;
  if (settingsOnly || (!stopOnly && !attachmentsOnly && !filesOnly && !terminalsOnly)) {
    await verifyDefaults({
      home,
      projectId: project.id,
      issue,
      launch: (token) =>
        launchBridge({
          ...environment,
          T3_NATIVE_SERVER_URL: origin,
          T3_NATIVE_SESSION_TOKEN: token,
        }),
    });
    if (settingsOnly) return;
  }
  if (filesOnly || (!stopOnly && !attachmentsOnly && !terminalsOnly)) {
    await verifyFiles({
      home,
      threadId: firstThread,
      issue,
      launch: (token) =>
        launchBridge({
          ...environment,
          T3_NATIVE_SERVER_URL: origin,
          T3_NATIVE_SESSION_TOKEN: token,
        }),
    });
    if (filesOnly) return;
  }
  if (stopOnly || attachmentsOnly) {
    const writer = await issue(home, "orchestration:operate", "orchestration:read");
    const reader = await issue(home, "orchestration:read");
    const scoped = (token) =>
      launchBridge({
        ...environment,
        T3_NATIVE_SERVER_URL: origin,
        T3_NATIVE_SESSION_TOKEN: token,
      });
    const rpc = await openRpc(
      origin,
      http(origin, { authorization: "Bearer " + writer }),
      () => {},
    );
    if (stopOnly) {
      await verifyStop(scoped(writer), scoped(reader), project.id, rpc);
    } else {
      await verifyAttachments({
        launch: (operate) => scoped(operate ? writer : reader),
        threadId: firstThread,
        projectId: project.id,
        home,
        messages: async (threadId) =>
          (await rpc("orchestration.getThreadProjection", { threadId })).messages,
      });
    }
    return;
  }

  if (!terminalsOnly) {
    await fixture.next("approvals", (rows) => rows.length === 0);
    const acceptedId = randomUUID();
    fixture.send("send", "First fixture prompt", firstThread, acceptedId);
    assert.deepEqual(await fixture.next("sendResult"), {
      threadId: firstThread,
      requestId: acceptedId,
      ok: true,
    });
    await fixture.next("chat", (messages) =>
      messages.some(
        ({ role, text }) =>
          role === "assistant" && text.includes("send it again as often as you need."),
      ),
    );
  }

  const seedToken = await issue(
    home,
    "orchestration:read",
    "orchestration:operate",
    "terminal:read",
    "terminal:operate",
    "filesystem:read",
  );
  const request = http(origin, { authorization: "Bearer " + seedToken });
  const rpc = await openRpc(origin, request, () => {});
  const secondTitle = "Second existing session";
  const creator = launchBridge({
    ...environment,
    T3_NATIVE_SERVER_URL: origin,
    T3_NATIVE_SESSION_TOKEN: seedToken,
  });
  let secondThread;
  try {
    await creator.next("ready");
    await creator.next("workspace");
    creator.send("threadOptions", { projectId: project.id });
    const opts = await creator.next("threadOptions");
    const replay = opts.models.find((m) => m.instanceId === "native-replay");
    assert.ok(replay, "server advertises its configured replay model");
    const create = {
      projectId: project.id,
      requestId: randomUUID(),
      title: secondTitle,
      instanceId: replay.instanceId,
      model: replay.model,
    };
    creator.send("createThread", create);
    const result = await creator.next("threadCreated");
    assert.equal(result.requestId, create.requestId);
    assert.ok(result.threadId, result.error);
    secondThread = result.threadId;
    assert.equal((await creator.next("workspace")).selectedThreadId, secondThread);
    creator.send("createThread", create);
    assert.equal(
      (await creator.next("threadCreated")).threadId,
      secondThread,
      "explicit retry reuses its receipt",
    );
    const { thread } = await rpc("orchestration.getThreadProjection", { threadId: secondThread });
    assert.equal(thread.runtimeMode, "approval-required");
    assert.equal(thread.interactionMode, "default");
    assert.equal(thread.modelSelection.instanceId, replay.instanceId);
    assert.equal(thread.modelSelection.model, replay.model);
  } finally {
    await creator.stop();
  }
  const verifyTerminals = () =>
    verifyTerminalLifecycle({
      fixture,
      rpc,
      launch: () =>
        launchBridge({
          ...environment,
          T3_NATIVE_SERVER_URL: origin,
          T3_NATIVE_SESSION_TOKEN: seedToken,
        }),
      firstThread,
      secondThread,
    });
  if (terminalsOnly) return verifyTerminals();
  const readToken = await issue(home, "orchestration:read");
  const read = http(origin, { authorization: "Bearer " + readToken });
  const session = await (await read("/api/auth/session")).json();
  assert.equal(session.authenticated, true);
  assert.deepEqual(session.permissions, ["orchestration:read"]);

  const shell = () => read("/api/orchestration/shell").then((response) => response.json());
  const messages = async (threadId) =>
    (await rpc("orchestration.getThreadProjection", { threadId })).messages;
  const before = await shell();
  assert.equal(before.projects.length, 1);
  assert.equal(before.threads.length, 2);
  const beforeMessages = await Promise.all([messages(firstThread), messages(secondThread)]);
  const titleById = new Map([
    [firstThread, workspace.threads[0].title],
    [secondThread, secondTitle],
  ]);
  await browseExisting(
    origin,
    readToken,
    {
      projects: [{ id: project.id, title: project.title }],
      threads: before.threads.map(({ id }) => {
        assert.ok(titleById.has(id), "fixture shell contains only the existing threads");
        return { id, projectId: project.id, title: titleById.get(id) };
      }),
    },
    firstThread,
    secondThread,
  );
  const after = await shell();
  assert.deepEqual(after.projects, before.projects, "browsing must leave projects unchanged");
  assert.deepEqual(after.threads, before.threads, "browsing must leave thread metadata unchanged");
  assert.deepEqual(
    await Promise.all([messages(firstThread), messages(secondThread)]),
    beforeMessages,
  );

  await verifyTerminals();

  const changes = await checkpointFixture(home);
  await verifyFirstSend(origin, seedToken, readToken, project.id, rpc, shell, changes);
  await verifyQuestion(origin, seedToken, project.id);
  await verifyProject(origin, seedToken, readToken, home);
  await verifyAttachments({
    launch: (operate) =>
      launchBridge({
        ...environment,
        T3_NATIVE_SERVER_URL: origin,
        T3_NATIVE_SESSION_TOKEN: operate ? seedToken : readToken,
      }),
    threadId: secondThread,
    projectId: project.id,
    home,
    messages,
  });
  const firstMessage = beforeMessages[0].find(
    (m) => m.role === "user" && m.text === "First fixture prompt",
  );
  assert.ok(firstMessage);
  await verifySidebarSearch(
    launchBridge({
      ...environment,
      T3_NATIVE_SERVER_URL: origin,
      T3_NATIVE_SESSION_TOKEN: readToken,
    }),
    project.id,
    firstThread,
    firstMessage.id,
  );

  await verifyArchive({
    launch: (operate) =>
      launchBridge({
        ...environment,
        T3_NATIVE_SERVER_URL: origin,
        T3_NATIVE_SESSION_TOKEN: operate ? seedToken : readToken,
      }),
    threadId: firstThread,
    projectId: project.id,
    title: (await shell()).threads.find((thread) => thread.id === firstThread).title,
    messages,
  });

  await verifyStop(
    launchBridge({
      ...environment,
      T3_NATIVE_SERVER_URL: origin,
      T3_NATIVE_SESSION_TOKEN: seedToken,
    }),
    launchBridge({
      ...environment,
      T3_NATIVE_SERVER_URL: origin,
      T3_NATIVE_SESSION_TOKEN: readToken,
    }),
    project.id,
    rpc,
  );

  const badToken = "invalid-fixture-token";
  const unauthorized = launchBridge({
    ...environment,
    T3_NATIVE_SERVER_URL: origin,
    T3_NATIVE_SESSION_TOKEN: badToken,
  });
  try {
    const failure = await unauthorized.next("error");
    assert.match(failure, /HTTP (401|403)/);
    assert.ok(!failure.includes(badToken), "bridge diagnostics must not expose credentials");
  } finally {
    assert.deepEqual(await unauthorized.stop(), [1, null]);
  }
}
if (scratchOnly) {
  const profile = await startFixture({ initialSettings: scratchFixtureSettings });
  let reader;
  let writer;
  try {
    const read = await issue(profile.home, "orchestration:read");
    const token = await issue(profile.home, "orchestration:read", "orchestration:operate");
    const launch = (credential) =>
      launchBridge({
        ...environment,
        T3_NATIVE_SERVER_URL: profile.origin,
        T3_NATIVE_SESSION_TOKEN: credential,
      });
    reader = launch(read);
    writer = launch(token);
    await verifyScratch({ reader, writer, origin: profile.origin, token });
  } finally {
    try {
      await Promise.all([reader?.stop(), writer?.stop()]);
    } finally {
      profile.stop();
    }
  }
} else if (providersOnly) {
  // The provider setup smoke uses a fresh profile with both default providers disabled.
  const profile = await startFixture({ initialSettings: providerFixtureSettings });
  try {
    const reader = await issue(profile.home, "orchestration:read");
    const manager = await issue(profile.home, "orchestration:read", "providers:manage");
    await verifyProviderSettings((canManage) =>
      launchBridge({
        ...environment,
        T3_NATIVE_SERVER_URL: profile.origin,
        T3_NATIVE_SESSION_TOKEN: canManage ? manager : reader,
      }),
    );
  } finally {
    profile.stop();
  }
} else {
  try {
    await runFixture();
  } finally {
    fixtureExit = await fixture.stop();
  }
  assert.deepEqual(fixtureExit, [0, null]);
}
console.log(
  sidebarOnly
    ? "PASS: read, settle and restore updated the native sidebar from the live shell stream."
    : previewOnly
      ? "PASS: server-hosted preview, scoped input, JPEG frames and remote navigation"
      : scratchOnly
        ? "PASS: empty profile scratch project, scoped access, draft and first Replay send"
        : terminalsOnly
          ? "PASS: legacy terminal cleanup, independent tabs and reconnect after bridge exit"
          : providersOnly
            ? "PASS: disabled provider status, read-only denial, scoped configuration and stale-save protection"
            : settingsOnly
              ? "PASS: scoped server and project settings, inheritance, stale edits and read-only access"
              : filesOnly
                ? "PASS: file tree, text read/save, edit conflict and permission denial"
                : stopOnly
                  ? "PASS: read-only denial, stale Stop rejection, operator Stop and settled run"
                  : attachmentsOnly
                    ? "PASS: read-only upload denial, failed upload retry, signed image read and attachment-only first send"
                    : "PASS: project browse and reopen, scoped search, first-send retry, approval and question responses, checkpoint diffs, archive and restore, read-only denial and terminal ownership.",
);
