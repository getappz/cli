import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeURL from "node:url";
import * as NodeUtil from "node:util";
import { http, openRpc } from "./connection.mjs";
import { verifyTerminalLifecycle } from "./terminal-lifecycle.mjs";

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
const [bundleFlag, bundlePath, ...extraArgs] = process.argv.slice(2);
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
  const child = spawn(process.execPath, [script], {
    cwd: script === backend ? root : NodePath.dirname(script),
    env,
    stdio: ["pipe", "pipe", "inherit"],
    windowsHide: true,
  });
  const exited = once(child, "exit");
  const lines = createInterface({ input: child.stdout });
  const events = on(lines, "line", { close: ["close"], signal: AbortSignal.timeout(180_000) });
  return {
    send(type, value, threadId, requestId) {
      child.stdin.write(JSON.stringify({ type, value, threadId, requestId }) + "\n");
    },
    async next(type, matches = () => true) {
      try {
        for (;;) {
          const { done, value } = await events.next();
          if (done) throw Error("Bridge exited before " + type);
          const event = JSON.parse(value[0]);
          if (event.type === type && matches(event.value)) return event.value;
          if (event.type === "error") throw Error(event.value);
        }
      } catch (error) {
        throw new Error("Waiting for bridge event " + type, { cause: error });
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
    assert.deepEqual(await bridge.next("ready"), { mode: "existing", origin });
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

const fixture = launchBridge(environment);
let fixtureExit;
try {
  const { mode, origin, home } = await fixture.next("ready");
  assert.equal(mode, "fixture");
  const workspace = await fixture.next("workspace");
  assert.equal(workspace.projects.length, 1);
  assert.equal(workspace.threads.length, 1);
  const { selectedThreadId: firstThread } = workspace;
  const [project] = workspace.projects;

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

  const seedToken = await issue(
    home,
    "orchestration:read",
    "orchestration:operate",
    "terminal:read",
    "terminal:operate",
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

  await verifyTerminalLifecycle({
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
} finally {
  fixtureExit = await fixture.stop();
}
assert.deepEqual(fixtureExit, [0, null]);
console.log(
  "PASS: browsed two existing sessions with read-only access and left the fixture unchanged.",
);
