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
        try {
          await NodeEvents.once(socket, "open", { signal });
          const messages = NodeEvents.on(socket, "message", { signal });
          socket.send(
            JSON.stringify({
              _tag: "Request",
              id: "theme",
              tag: "subscribeHtmlPreviewTheme",
              headers: [],
              payload: { threadId: "offline-theme", theme: { appearance: "dark", colors: {} } },
            }),
          );
          let received = false;
          let interrupted = false;
          for await (const [event] of messages) {
            const frame = JSON.parse(event.data);
            if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
            if (frame.requestId !== "theme") continue;
            if (frame._tag === "Chunk") {
              NodeAssert.deepEqual(frame.values, [true]);
              received = true;
              socket.send(JSON.stringify({ _tag: "Ack", requestId: "theme" }));
              socket.send(JSON.stringify({ _tag: "Interrupt", requestId: "theme" }));
            }
            if (frame._tag === "Exit") {
              NodeAssert.ok(frame.exit.cause.some((cause) => cause._tag === "Interrupt"));
              interrupted = true;
              break;
            }
          }
          NodeAssert.ok(received && interrupted);
          console.log(
            `${implementation ? "Rust" : "Node"} subscribeHtmlPreviewTheme: read scope received [true] and interrupt exit`,
          );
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
