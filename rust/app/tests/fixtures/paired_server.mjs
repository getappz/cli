// What the paired Node/Rust MCP cases share: one server over disposable state, a fixture Codex
// (needs rustc), and MCP over HTTP.
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const root = NodeURL.fileURLToPath(new URL("../../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const peer = NodeURL.fileURLToPath(new URL("./mcp_session_peer.mjs", import.meta.url));

export async function waitFor(read, label) {
  const deadline = Date.now() + 60_000;
  for (;;) {
    const value = await read();
    if (value) return value;
    NodeAssert.ok(Date.now() < deadline, label());
    await NodeTimersPromises.setTimeout(100);
  }
}

/** A `codex` that lists no MCP servers and runs the session peer as its app server. */
export async function buildFixtureCodex(scratch) {
  const codex = NodePath.join(scratch, "codex" + NodePath.extname(process.execPath));
  await NodeFSP.writeFile(
    NodePath.join(scratch, "codex.rs"),
    `fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--version") { println!("codex-cli 0.159.0"); return; }
    if args.windows(3).any(|args| args == ["mcp", "list", "--json"]) { println!("[]"); return; }
    if args.first().map(String::as_str) != Some("app-server") { std::process::exit(42); }
    let status = std::process::Command::new(${JSON.stringify(process.execPath)})
        .arg(${JSON.stringify(peer)}).status().unwrap();
    std::process::exit(status.code().unwrap_or(1));
}`,
  );
  NodeChildProcess.execFileSync("rustc", [NodePath.join(scratch, "codex.rs"), "-o", codex]);
  return codex;
}

/** A client's RPC socket for one server, signed in with a browser session cookie. */
export async function session({ origin, cookie }) {
  const ticketResponse = await fetch(origin + "/api/auth/websocket-ticket/rpc", {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  const socket = new WebSocket(
    origin.replace("http:", "ws:") +
      "/ws?orchestrationProtocol=2&wsTicket=" +
      encodeURIComponent(ticket),
  );
  await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(10_000) });
  const waiting = new Map();
  socket.addEventListener("message", (event) => {
    const frame = JSON.parse(event.data);
    if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    if (frame._tag === "Exit") waiting.get(frame.requestId)?.(frame.exit);
    // A stream's first chunk is all a case reads.
    if (frame._tag === "Chunk") {
      waiting.get(frame.requestId)?.({ _tag: "Success", value: frame.values[0] });
      socket.send(JSON.stringify({ _tag: "Interrupt", requestId: frame.requestId }));
    }
  });
  let next = 0;
  return {
    close: () => socket.close(),
    call: (tag, payload) => {
      const id = String(++next);
      const exit = new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(tag + " did not answer")), 60_000);
        waiting.set(id, (value) => {
          clearTimeout(timer);
          waiting.delete(id);
          resolve(value);
        });
      });
      socket.send(JSON.stringify({ _tag: "Request", id, tag, headers: [], payload }));
      return exit;
    },
  };
}

/** The HTTP MCP server, as a provider or an outside client reaches it. */
export function overHttp({ url, http_headers }) {
  let session;
  return async (method, params) => {
    const response = await fetch(url, {
      method: "POST",
      headers: {
        ...http_headers,
        accept: "application/json, text/event-stream",
        "content-type": "application/json",
        "mcp-protocol-version": "2025-06-18",
        ...(session ? { "mcp-session-id": session } : {}),
      },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
      signal: AbortSignal.timeout(60_000),
    });
    const text = await response.text();
    NodeAssert.equal(response.status, 200, text);
    session ??= response.headers.get("mcp-session-id");
    return response.headers.get("content-type").startsWith("text/event-stream")
      ? JSON.parse(
          text
            .split("\n")
            .find((line) => line.startsWith("data: "))
            .slice(6),
        )
      : JSON.parse(text);
  };
}

/**
 * Starts Node, or the `native` binary, with one project over a new home under `scratch`, and
 * runs `run`. A native server must not have fallen back to Node for anything.
 */
export async function withServer(native, { scratch, settings, template, offline = false }, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(scratch, "home-"));
  if (template) await NodeFSP.cp(template, home, { recursive: true });
  const state = NodePath.join(home, "userdata");
  const workspace = NodePath.join(home, "workspace");
  await NodeFSP.mkdir(state, { recursive: true });
  await NodeFSP.mkdir(workspace);
  await NodeFSP.writeFile(NodePath.join(state, "settings.json"), JSON.stringify(settings(home)));
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([key]) =>
      /^(PATH|SYSTEMROOT|WINDIR|SYSTEMDRIVE|COMSPEC|PATHEXT|TEMP|TMP|TMPDIR)$/i.test(key),
    ),
  );
  const fallback = NodePath.join(home, "fallback.log");
  const mcpFile = NodePath.join(home, "mcp.json");
  Object.assign(env, {
    HOME: home,
    USERPROFILE: home,
    T3CODE_HOME: home,
    CODEX_HOME: NodePath.join(home, "codex"),
    T3CODE_TELEMETRY_ENABLED: "false",
    RUST_ANYTHING_FALLBACK_LOG: fallback,
    T3_PEER_MCP: mcpFile,
    // Rust queues new turns on a loaded host; Node has no such gate.
    T3CODE_IGNORE_HOST_LOAD: "1",
    CI: "1",
  });
  if (offline)
    Object.assign(env, {
      HTTP_PROXY: "http://127.0.0.1:1",
      HTTPS_PROXY: "http://127.0.0.1:1",
      ALL_PROXY: "http://127.0.0.1:1",
      NO_PROXY: "localhost,127.0.0.1,::1",
      GIT_CONFIG_NOSYSTEM: "1",
      GIT_CONFIG_GLOBAL: NodePath.join(home, "gitconfig"),
    });
  const command = native ?? process.execPath;
  const prefix = native ? [] : [source];
  let child;
  let closed;
  let logs = "";
  const spawn = () => {
    child = NodeChildProcess.spawn(
      command,
      [
        ...prefix,
        "serve",
        "--host",
        "127.0.0.1",
        "--port",
        String(port),
        "--base-dir",
        home,
        "--no-browser",
        "--dev-url",
        "http://127.0.0.1:1",
      ],
      { cwd: root, env, stdio: ["ignore", "pipe", "pipe"], windowsHide: true },
    );
    closed = NodeEvents.once(child, "close");
    void closed.catch(() => {});
    for (const stream of [child.stdout, child.stderr]) {
      stream.setEncoding("utf8").on("data", (chunk) => {
        logs = (logs + chunk).slice(-4096);
      });
    }
  };
  const ready = () =>
    waitFor(
      async () => {
        NodeAssert.equal(child.exitCode, null, logs);
        const response = await fetch(origin + "/.well-known/t3/environment", {
          signal: AbortSignal.timeout(1000),
        }).catch(() => null);
        await response?.body?.cancel();
        return response?.ok;
      },
      () => "Server did not start\n" + logs,
    );
  const stop = async () => {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await closed.catch(() => {});
  };
  /** Ends the server as a crash would and starts it again over the same home. */
  const restart = async () => {
    await stop();
    spawn();
    await ready();
  };
  const cli = (...args) =>
    NodeChildProcess.execFileSync(command, [...prefix, ...args, "--base-dir", home], {
      cwd: root,
      env,
      encoding: "utf8",
      timeout: 60_000,
      windowsHide: true,
    });
  spawn();
  try {
    await ready();
    cli("project", "add", workspace);
    await run({ origin, home, state, workspace, env, mcpFile, cli, restart, logs: () => logs });
    if (native) {
      NodeAssert.equal(await NodeFSP.readFile(fallback, "utf8").catch(() => ""), "");
    }
  } finally {
    await stop();
  }
}
