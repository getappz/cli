import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeNet from "node:net";
import * as NodeReadline from "node:readline";
import * as NodeURL from "node:url";

const assert = NodeAssert;
const { spawn } = NodeChildProcess;
const { once } = NodeEvents;
const { createConnection } = NodeNet;
const { createInterface } = NodeReadline;
const { fileURLToPath } = NodeURL;
const env = { ...process.env };
delete env.T3_NATIVE_SERVER_URL;
delete env.T3_NATIVE_SESSION_TOKEN;
const child = spawn(
  process.execPath,
  [fileURLToPath(new URL("./backend.mjs", import.meta.url)), "--replay"],
  {
    stdio: ["pipe", "pipe", "inherit"],
    windowsHide: true,
    env,
  },
);
const exited = once(child, "exit");
const prompt = "Play the recorded response.";
const requestId = "live-replay-prompt";
const ending = "send it again as often as you need.";
let selectedThreadId;
let started = false;
const send = (type, value) =>
  child.stdin.write(
    JSON.stringify({
      type,
      value,
      threadId: selectedThreadId,
      ...(type === "send" ? { requestId } : {}),
    }) + "\n",
  );
const timeout = setTimeout(() => child.stdin.end(), 120000);
let port,
  terminal = "",
  resized = false,
  closed = false,
  opening = false,
  confirmed = false,
  reply;
const versions = new Map();
try {
  for await (const line of createInterface({ input: child.stdout })) {
    const { type, value, threadId } = JSON.parse(line);
    if (type === "error") throw Error(value);
    if (type === "ready") {
      assert.equal(value.mode, "fixture");
      port = value.port;
    }
    if (type === "workspace" && !selectedThreadId && value.selectedThreadId) {
      selectedThreadId = value.selectedThreadId;
      send("open", { cols: 80, rows: 24 });
    }
    if (type === "approvals" && threadId === selectedThreadId && !started && value.length === 0) {
      started = true;
      send("send", prompt);
    }
    if (type === "sendResult") {
      assert.deepEqual(value, { threadId: selectedThreadId, requestId, ok: true });
      confirmed = true;
    }
    if (type === "snapshot" && !opening) {
      opening = true;
      send("resize", { cols: 92, rows: 28 });
    }
    if (type === "resized") {
      resized = true;
      send("write", "echo (6 * 71234)\r");
    }
    if (type === "output") {
      terminal += value;
      if (terminal.includes("427404") && !closed) send("close");
    }
    if (type === "closed") closed = true;
    if (type === "chat") {
      assert.equal(
        threadId,
        selectedThreadId,
        "transcript snapshot belongs to the selected thread",
      );
      const ids = new Set();
      for (const message of value) {
        assert.equal(typeof message.id, "string");
        assert.ok(message.id && !ids.has(message.id), "message IDs are present and unique");
        ids.add(message.id);
        assert.equal(typeof message.streaming, "boolean");
        if (message.role !== "assistant" || !message.text) continue;
        if (message.streaming) {
          if (!versions.has(message.id)) versions.set(message.id, new Set());
          versions.get(message.id).add(message.text);
        } else if (message.text.endsWith(ending)) {
          reply = { message, messages: value };
        }
      }
    }
    if (confirmed && reply && closed && resized) break;
  }
  assert.ok(confirmed && reply && closed && resized, "settled Replay, terminal resize and close");
  const { message, messages } = reply;
  const users = messages.filter(({ role }) => role === "user");
  assert.equal(users.length, 1, "one accepted send produces one user message");
  assert.equal(users[0].text, prompt);
  assert.ok(
    messages.indexOf(users[0]) < messages.indexOf(message),
    "user message precedes the reply",
  );
  const prefixes = [...(versions.get(message.id) ?? [])].filter(
    (text) => text.length < message.text.length && message.text.startsWith(text),
  );
  assert.ok(prefixes.length > 1, "multiple partial snapshots grow under the settled message ID");
  assert.match(message.text, /^## Done$/m);
  assert.match(message.text, /I added `clamp` next to `sum`/);
  assert.match(
    message.text,
    /^- Reads the manifest first\n- Asks before it writes\n- Streams a terminal result$/m,
  );
  assert.ok(
    message.text.includes("```ts\nclamp(12, 0, 10); // 10\nclamp(-3, 0, 10); // 0\n```"),
    "fenced TypeScript retains its language, line breaks and text",
  );
  assert.match(message.text, /^\| Test \| `execute` \| 12 passed \|$/m);
  assert.match(terminal, /427404/);
} finally {
  clearTimeout(timeout);
  child.stdin.end();
  await exited;
}
assert.deepEqual(await exited, [0, null]);
const socket = createConnection(port, "127.0.0.1");
try {
  await assert.rejects(once(socket, "connect"), { code: "ECONNREFUSED" });
} finally {
  socket.destroy();
}
console.log(
  "PASS: Replay identity, streaming and Markdown, terminal resize/output/close and port cleanup.",
);
