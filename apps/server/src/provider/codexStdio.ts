import * as CodexClient from "effect-codex-app-server/client";
import type { CodexStdioFramer } from "effect-codex-app-server/protocol";
import { loadRustAddon } from "../rustAddon.ts";
export { spawnManagedChild as spawnCodexChild } from "../nativeChildProcess.ts";

const Framer = loadRustAddon<{ CodexStdioFramer?: new (limit: number) => CodexStdioFramer }>(
  "T3CODE_RUST_WEBSOCKET_TICKET",
  "RUST_ANYTHING_UNIT_CODEX_STDIO",
  [],
  "websocket_ticket_rs.node",
)?.CodexStdioFramer;

export function layerCodexChildProcess(
  child: CodexClient.CodexChildProcessHandle,
  options: CodexClient.CodexAppServerClientOptions = {},
) {
  return CodexClient.layerChildProcess(
    child,
    Framer ? { ...options, makeIncomingFramer: (limit) => new Framer(limit) } : options,
  );
}
