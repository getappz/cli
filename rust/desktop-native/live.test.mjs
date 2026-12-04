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
const child = spawn(process.execPath, [fileURLToPath(new URL("./backend.mjs", import.meta.url))], {
  stdio: ["pipe", "pipe", "inherit"],
  windowsHide: true,
});
const exited = once(child, "exit");
const send = (type, value) => child.stdin.write(JSON.stringify({ type, value }) + "\n");
const timeout = setTimeout(() => child.stdin.end(), 120000);
let port,
  terminal = "",
  resized = false,
  closed = false,
  opening = false,
  reply = false;
const versions = new Set();
try {
  for await (const line of createInterface({ input: child.stdout })) {
    const { type, value } = JSON.parse(line);
    if (type === "error") throw Error(value);
    if (type === "ready") {
      port = value.port;
      send("send", "Play the recorded response.");
      send("open", { cols: 80, rows: 24 });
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
      const body = value
        .filter((m) => m.role === "assistant")
        .map((m) => m.text)
        .join("\n");
      if (body) versions.add(body);
      reply = body.includes("send it again as often as you need.");
    }
    if (reply && closed && resized) break;
  }
  assert.ok(
    reply && closed && resized && versions.size > 1,
    "streamed Replay, terminal resize and close",
  );
  assert.match(terminal, /427404/);
} finally {
  clearTimeout(timeout);
  child.stdin.end();
  await exited;
}
const socket = createConnection(port, "127.0.0.1");
try {
  await assert.rejects(once(socket, "connect"), { code: "ECONNREFUSED" });
} finally {
  socket.destroy();
}
console.log(
  "PASS: streamed " +
    versions.size +
    " distinct assistant transcripts; terminal resize, command output, close and port cleanup passed.",
);
