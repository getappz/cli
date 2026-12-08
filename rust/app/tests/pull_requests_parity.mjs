import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const args = process.argv.slice(2);
const scenarios = ["missing-project", "linked-threads", "subscribe-refreshes", "live-github"];
if (args[0] === "--compare") {
  NodeAssert.default.ok(args[1], "pass the path to the Rust t3 binary");
  const selected = args.slice(2).length ? args.slice(2) : scenarios;
  for (const scenario of selected) {
    const script = NodeURL.fileURLToPath(import.meta.url);
    const run = (...extra) =>
      JSON.parse(
        NodeChildProcess.execFileSync(process.execPath, [script, ...extra, scenario], {
          encoding: "utf8",
          timeout: 110_000,
          windowsHide: true,
        }),
      );
    NodeAssert.default.deepEqual(run("--native", args[1]), run(), scenario);
    console.log(`${scenario}: matched`);
  }
  process.exit(0);
}

const native = args[0] === "--native" ? NodePath.resolve(args.splice(0, 2)[1]) : null;
const [scenario] = args;
if (![...scenarios, "live-github"].includes(scenario)) {
  console.error(`Unknown scenario: ${scenario}`);
  process.exit(2);
}

const original = NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const base = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-pr-parity-"));
const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
await NodeEvents.once(reservation, "listening");
const { port } = reservation.address();
await new Promise((done) => reservation.close(done));
const origin = `http://127.0.0.1:${port}`;
const repoDir = NodePath.join(base, "repo");
const emptyGhConfig = NodePath.join(base, "empty-gh-config");
const fallback = NodePath.join(base, "fallback.log");
let credential = "pr-parity-fixture-credential-0000";
let child;
let socket;

try {
  await Promise.all([
    NodeFSP.mkdir(repoDir, { recursive: true }),
    NodeFSP.mkdir(emptyGhConfig, { recursive: true }),
  ]);

  NodeChildProcess.execFileSync("git", ["init"], {
    cwd: repoDir,
    windowsHide: true,
    stdio: "ignore",
  });
  NodeChildProcess.execFileSync(
    "git",
    ["remote", "add", "origin", "https://github.com/pingdotgg/t3code.git"],
    {
      cwd: repoDir,
      windowsHide: true,
      stdio: "ignore",
    },
  );

  const env = {
    ...process.env,
    CI: "1",
    NO_COLOR: "1",
    T3CODE_DEV_AUTH_TOKEN: credential,
    T3CODE_HOST_ID: "pr-parity-host",
    T3CODE_TELEMETRY_ENABLED: "false",
    RUST_ANYTHING_FALLBACK_LOG: fallback,
    NODE_DISABLE_COMPILE_CACHE: "1",
  };
  for (const key of Object.keys(env)) {
    if (key.startsWith("T3CODE_RUST_")) delete env[key];
  }
  if (scenario !== "live-github") {
    env.GH_TOKEN = "";
    env.GITHUB_TOKEN = "";
    env.GH_ENTERPRISE_TOKEN = "";
    env.GITHUB_ENTERPRISE_TOKEN = "";
    env.GH_CONFIG_DIR = emptyGhConfig;
  }

  const flags = [
    "serve",
    "--host",
    "127.0.0.1",
    "--port",
    String(port),
    "--base-dir",
    base,
    "--no-browser",
    "--dev-url",
    "http://127.0.0.1:1",
  ];
  child = NodeChildProcess.spawn(
    native ?? process.execPath,
    native ? flags : [original, ...flags],
    {
      env,
      cwd: NodeURL.fileURLToPath(new URL("../../../", import.meta.url)),
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    },
  );

  let stderr = "";
  child.stdout.setEncoding("utf8").on("data", (data) => {
    stderr = (stderr + data).slice(-3000);
  });
  child.stderr.setEncoding("utf8").on("data", (data) => {
    stderr = (stderr + data).slice(-3000);
  });

  const deadline = Date.now() + 70_000;
  while (true) {
    const response = await fetch(`${origin}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1_000),
    }).catch(() => null);
    await response?.body?.cancel();
    if (response?.ok) break;
    NodeAssert.default(
      child.exitCode === null && child.signalCode === null && Date.now() < deadline,
      stderr || `server did not start (code ${child.exitCode}, signal ${child.signalCode})`,
    );
    await NodeTimersPromises.setTimeout(100);
  }

  if (native) {
    const paired = NodeChildProcess.execFileSync(
      native,
      [
        "pair",
        "--scope",
        "orchestration:read",
        "--scope",
        "orchestration:operate",
        "--base-dir",
        base,
      ],
      { encoding: "utf8", env, windowsHide: true, timeout: 15_000 },
    );
    credential = /^Token: (.+)$/m.exec(paired)?.[1];
    NodeAssert.default.ok(credential, "missing pair token");
  }

  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.default.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();

  const ticketResponse = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.default.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  socket = new WebSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(ticket)}`,
  );
  await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5_000) });

  let request = 0;
  async function rpc(tag, payload) {
    const id = String(++request);
    const replies = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(25_000) });
    socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    for await (const [event] of replies) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Exit" && frame.requestId === id) return frame.exit;
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    }
    throw new Error(`WebSocket closed before ${tag} replied`);
  }

  const projectId = "project-pr-parity-1";
  if (scenario !== "missing-project") {
    const created = await rpc("projects.mutate", {
      type: "project.create",
      commandId: "cmd-pr-parity-create-1",
      projectId,
      title: "PR Parity Repo",
      workspaceRoot: repoDir,
    });
    NodeAssert.default.equal(created._tag, "Success", JSON.stringify(created));
  }

  let output;
  if (scenario === "missing-project") {
    const exit = await rpc("pullRequests.detail", {
      projectId: "nonexistent-project-id",
      repository: "acme/web",
      number: 1,
    });
    NodeAssert.default.equal(exit._tag, "Failure", JSON.stringify(exit));
    const err = exit.cause?.[0]?.error;
    output = {
      _tag: exit._tag,
      errorTag: err?._tag ?? null,
      reason: err?.reason ?? null,
    };
  } else if (scenario === "missing-token") {
    const exit = await rpc("pullRequests.detail", {
      projectId,
      host: "github.com",
      repository: "pingdotgg/t3code",
      number: 1,
    });
    NodeAssert.default.equal(exit._tag, "Failure", JSON.stringify(exit));
    const err = exit.cause?.[0]?.error;
    output = {
      _tag: exit._tag,
      errorTag: err?._tag ?? null,
      reason: err?.reason ?? null,
      provider: err?.provider ?? null,
    };
  } else if (scenario === "linked-threads") {
    const exit = await rpc("pullRequests.linkedThreads", {
      projectId,
      host: "github.com",
      repository: "pingdotgg/t3code",
      number: 1,
    });
    NodeAssert.default.equal(exit._tag, "Success", JSON.stringify(exit));
    output = exit;
  } else if (scenario === "subscribe-refreshes") {
    const id = String(++request);
    socket.send(
      JSON.stringify({
        _tag: "Request",
        id,
        tag: "pullRequests.subscribeRefreshes",
        payload: {},
        headers: [],
      }),
    );
    let exitedEarly = null;
    const race = Promise.race([
      (async () => {
        for await (const [event] of NodeEvents.on(socket, "message", {
          signal: AbortSignal.timeout(1_500),
        })) {
          const frame = JSON.parse(event.data);
          if (frame._tag === "Exit" && frame.requestId === id) {
            exitedEarly = frame.exit;
            break;
          }
          if (frame._tag === "Chunk" && frame.requestId === id) {
            socket.send(JSON.stringify({ _tag: "Ack", requestId: id }));
          }
        }
      })().catch(() => {}),
      NodeTimersPromises.setTimeout(400),
    ]);
    await race;
    NodeAssert.default.equal(
      exitedEarly,
      null,
      `stream exited early: ${JSON.stringify(exitedEarly)}`,
    );
    socket.send(JSON.stringify({ _tag: "Interrupt", requestId: id }));
    output = { subscribed: true };
  } else if (scenario === "live-github") {
    const detail = await rpc("pullRequests.detail", {
      projectId,
      host: "github.com",
      repository: "pingdotgg/t3code",
      number: 1,
      allowStale: false,
    });
    const activity = await rpc("pullRequests.activity", {
      projectId,
      host: "github.com",
      repository: "pingdotgg/t3code",
      number: 1,
    });
    NodeAssert.default.equal(detail._tag, "Success", JSON.stringify(detail));
    NodeAssert.default.equal(activity._tag, "Success", JSON.stringify(activity));
    output = {
      detailNumber: detail.value.number,
      detailProvider: detail.value.provider,
      detailState: detail.value.state,
      hasTitle: typeof detail.value.title === "string" && detail.value.title.length > 0,
      hasCommentsArray: Array.isArray(activity.value.comments),
      hasCommitsArray: Array.isArray(activity.value.commits),
      hasReviewThreadsArray: Array.isArray(activity.value.reviewThreads),
    };
  }

  if (native) {
    const log = await NodeFSP.readFile(fallback, "utf8").catch((error) => {
      if (error.code !== "ENOENT") throw error;
      return "";
    });
    NodeAssert.default.equal(log, "", `Rust fell back to Node: ${log}`);
  }

  console.log(JSON.stringify(output));
} finally {
  socket?.close();
  if (child && child.exitCode === null && child.signalCode === null) {
    const exited = NodeEvents.once(child, "exit");
    child.kill();
    await exited;
  }
  await NodeFSP.rm(base, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
