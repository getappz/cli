import * as NodeChildProcess from "node:child_process";
import * as NodeAssert from "node:assert/strict";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import { withServer } from "./fixtures/paired_server.mjs";

const args = process.argv.slice(2);
NodeAssert.ok(
  args.length === 0 ||
    (args.length === 1 && args[0] !== "--paired") ||
    (args.length === 2 && args[0] === "--paired"),
  "usage: preview_theme_subscription.mjs [native-binary | --paired native-binary]",
);
const native = args.length ? NodePath.resolve(args.at(-1)) : null;
const implementations = args[0] === "--paired" ? [null, native] : [native];
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-theme-subscription-"));
try {
  for (const implementation of implementations) {
    await withServer(
      implementation,
      { scratch, offline: true, settings: () => ({ providerInstances: {} }) },
      async (server) => {
        const newRepository = NodePath.join(server.home, "new-repository");
        await NodeFSP.mkdir(newRepository);
        NodeChildProcess.execFileSync(
          "git",
          ["init", "--initial-branch=offline-subscription", server.workspace],
          {
            env: server.env,
            windowsHide: true,
            stdio: "pipe",
          },
        );
        const paired = server.cli("pair", "--scope", "orchestration:read");
        const credential = /^Token: (.+)$/m.exec(paired)?.[1]?.trim();
        NodeAssert.ok(credential);
        const browser = await fetch(server.origin + "/api/auth/browser-session", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ credential }),
          signal: AbortSignal.timeout(5000),
        });
        NodeAssert.equal(browser.status, 200);
        await browser.body.cancel();
        const cookie = browser.headers.getSetCookie()[0].split(";", 1)[0];
        const response = await fetch(server.origin + "/api/auth/websocket-ticket/rpc", {
          method: "POST",
          headers: { cookie },
          signal: AbortSignal.timeout(5000),
        });
        NodeAssert.equal(response.status, 200);
        const { ticket } = await response.json();
        const socket = new WebSocket(
          server.origin.replace("http:", "ws:") +
            "/ws?orchestrationProtocol=2&wsTicket=" +
            encodeURIComponent(ticket),
        );
        const signal = AbortSignal.timeout(10_000);
        const cancelled = new Set();
        const lateChunks = [];
        socket.addEventListener("message", (event) => {
          const frame = JSON.parse(event.data);
          if (frame._tag === "Chunk" && cancelled.has(frame.requestId)) lateChunks.push(frame);
        });
        try {
          await NodeEvents.once(socket, "open", { signal });
          for (const subscription of [
            {
              tag: "subscribeHtmlPreviewTheme",
              payload: { threadId: "offline-theme", theme: { appearance: "dark", colors: {} } },
              expected: [[true]],
            },
            {
              tag: "subscribeVcsBranch",
              id: "branch-non-repository",
              payload: { cwd: scratch },
              expected: [[{ refName: null, isRepo: false }]],
            },
            {
              tag: "subscribeVcsBranch",
              id: "branch-repository-created",
              payload: { cwd: newRepository },
              initializeRepository: true,
              expected: [
                [{ refName: null, isRepo: false }],
                [{ refName: "offline-created", isRepo: true }],
              ],
            },
            {
              tag: "subscribeVcsBranch",
              payload: { cwd: server.workspace },
              expected: [
                [{ refName: "offline-subscription", isRepo: true }],
                [{ refName: "offline-updated", isRepo: true }],
              ],
            },
            {
              tag: "subscribeVcsBranch",
              id: "branch-after-cancel",
              payload: { cwd: server.workspace },
              nextBranch: "offline-after-resubscribe",
              expected: [
                [{ refName: "offline-after-cancel", isRepo: true }],
                [{ refName: "offline-after-resubscribe", isRepo: true }],
              ],
            },
          ]) {
            if (subscription.nextBranch) {
              NodeChildProcess.execFileSync("git", ["checkout", "-b", "offline-after-cancel"], {
                cwd: server.workspace,
                env: server.env,
                windowsHide: true,
                stdio: "pipe",
              });
            }
            const id = subscription.id ?? subscription.tag;
            const messages = NodeEvents.on(socket, "message", { signal });
            socket.send(
              JSON.stringify({
                _tag: "Request",
                id,
                tag: subscription.tag,
                headers: [],
                payload: subscription.payload,
              }),
            );
            let received = 0;
            let interrupted = false;
            for await (const [event] of messages) {
              const frame = JSON.parse(event.data);
              if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
              if (frame.requestId !== id) continue;
              if (frame._tag === "Chunk") {
                NodeAssert.deepEqual(frame.values, subscription.expected[received]);
                received++;
                socket.send(JSON.stringify({ _tag: "Ack", requestId: id }));
                if (received < subscription.expected.length) {
                  NodeChildProcess.execFileSync(
                    "git",
                    subscription.initializeRepository
                      ? ["init", "--initial-branch=offline-created"]
                      : ["checkout", "-b", subscription.nextBranch ?? "offline-updated"],
                    {
                      cwd: subscription.payload.cwd,
                      env: server.env,
                      windowsHide: true,
                      stdio: "pipe",
                    },
                  );
                } else {
                  socket.send(JSON.stringify({ _tag: "Interrupt", requestId: id }));
                }
              }
              if (frame._tag === "Exit") {
                NodeAssert.ok(frame.exit.cause.some((cause) => cause._tag === "Interrupt"));
                interrupted = true;
                cancelled.add(id);
                break;
              }
            }
            NodeAssert.equal(received, subscription.expected.length);
            NodeAssert.ok(interrupted);
            NodeAssert.deepEqual(lateChunks, [], "cancelled subscriptions must not emit chunks");
            console.log(
              `${implementation ? "Rust" : "Node"} ${id}: read scope received ${JSON.stringify(subscription.expected)} and interrupt exit`,
            );
          }
        } finally {
          socket.close();
          if (socket.readyState !== WebSocket.CLOSED) await NodeEvents.once(socket, "close");
        }
      },
    );
  }
} finally {
  await NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
