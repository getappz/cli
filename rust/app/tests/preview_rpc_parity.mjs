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
const scenarios = ["preview-sessions"];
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
if (!scenarios.includes(scenario)) {
  console.error(`Unknown scenario: ${scenario}`);
  process.exit(2);
}

const original = NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const base = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-preview-parity-"));
const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
await NodeEvents.once(reservation, "listening");
const { port } = reservation.address();
await new Promise((done) => reservation.close(done));
const origin = `http://127.0.0.1:${port}`;
const fallback = NodePath.join(base, "fallback.log");
let credential = "preview-parity-fixture-credential-0000";
let child;
let socket;

try {
  const env = {
    ...process.env,
    CI: "1",
    NO_COLOR: "1",
    T3CODE_DEV_AUTH_TOKEN: credential,
    T3CODE_HOST_ID: "preview-parity-host",
    T3CODE_TELEMETRY_ENABLED: "false",
    RUST_ANYTHING_FALLBACK_LOG: fallback,
    NODE_DISABLE_COMPILE_CACHE: "1",
  };
  for (const key of Object.keys(env)) {
    if (key.startsWith("T3CODE_RUST_")) delete env[key];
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
    const paired = NodeChildProcess.execFileSync(native, ["pair", "--base-dir", base], {
      encoding: "utf8",
      env,
      windowsHide: true,
      timeout: 15_000,
    });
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
  const replies = new Map();
  const events = [];
  let waitingForEvents = null;
  socket.addEventListener("message", (message) => {
    const frame = JSON.parse(message.data);
    if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    if (frame._tag === "Exit") replies.get(frame.requestId)?.(frame.exit);
    if (frame._tag === "Chunk") {
      events.push(...frame.values);
      socket.send(JSON.stringify({ _tag: "Ack", requestId: frame.requestId }));
      waitingForEvents?.();
    }
  });
  const send = (tag, payload) => {
    const id = String(++request);
    socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    return id;
  };
  const rpc = (tag, payload) =>
    new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`${tag} timed out`)), 25_000);
      replies.set(send(tag, payload), (exit) => {
        clearTimeout(timer);
        resolve(exit);
      });
    });
  const ok = async (tag, payload) => {
    const exit = await rpc(tag, payload);
    NodeAssert.default.equal(exit._tag, "Success", `${tag}: ${JSON.stringify(exit)}`);
    return exit.value ?? null;
  };
  const failed = async (tag, payload) => {
    const exit = await rpc(tag, payload);
    NodeAssert.default.equal(exit._tag, "Failure", `${tag}: ${JSON.stringify(exit)}`);
    NodeAssert.default.equal(exit.cause[0]._tag, "Fail", `${tag}: ${JSON.stringify(exit)}`);
    return exit.cause[0].error;
  };

  send("subscribePreviewEvents", {});
  const threadId = "thread-preview-parity";
  const results = {};
  results.profiles = await ok("preview.reportProfiles", {
    profiles: [{ id: " work ", name: " Work ", kind: "incognito" }],
    defaultProfileId: "work",
    recordingFrameRate: 60,
  });
  results.savedProfiles = JSON.parse(
    await NodeFSP.readFile(
      NodePath.join(base, "userdata/server-browser/reported-profiles.json"),
      "utf8",
    ),
  );
  NodeAssert.default.deepEqual(results.savedProfiles, {
    profiles: [{ id: "work", name: "Work", kind: "persistent" }],
    defaultProfileId: "work",
  });
  results.invalidProfiles = [];
  for (const payload of [
    { profiles: [], defaultProfileId: "default", recordingFrameRate: 24 },
    { profiles: [], defaultProfileId: "bad\u0000id" },
    { profiles: [{ id: "a", name: "", kind: "persistent" }], defaultProfileId: "a" },
  ]) {
    results.invalidProfiles.push((await rpc("preview.reportProfiles", payload))._tag);
  }
  // oxlint-disable-next-line t3code/no-global-process-runtime -- This standalone subprocess comparison targets the host OS.
  if (NodeOS.platform() === "win32") {
    results.stopLocalServer = await failed("preview.stopLocalServer", { pid: process.pid, port });
    NodeAssert.default.equal(results.stopLocalServer.reason, "unsupported");
    results.invalidStop = (await rpc("preview.stopLocalServer", { pid: 0, port }))._tag;
  }
  const blank = await ok("preview.open", { threadId });
  const local = await ok("preview.open", {
    threadId: `  ${threadId}  `,
    url: " localhost:5173/app ",
    viewport: { _tag: "preset", presetId: "pixel-7", width: 412, height: 915, extra: true },
    profileId: "default",
    colorScheme: "dark",
    zoomFactor: 1.25,
    reveal: true,
  });
  results.opened = [blank, local];
  // Tabs without a server runtime stay unloaded, so these reach no network.
  results.normalized = [];
  for (const url of [
    "example.com",
    "example.com:8080/x?y#z",
    "app.localhost:3000/a",
    "127.1:443",
    "http:/example.com",
    "https:example.com",
  ]) {
    results.normalized.push((await ok("preview.open", { threadId: "other", url })).navStatus.url);
  }
  results.badUrls = [];
  for (const url of ["file:///etc/hosts", "gopher://example.com", "http://[bad"]) {
    results.badUrls.push(await failed("preview.open", { threadId, url }));
  }
  const tab = { threadId, tabId: local.tabId };
  results.status = [];
  for (const navStatus of [
    { _tag: "Success", url: "http://localhost:5173/app", title: "App" },
    {
      _tag: "LoadFailed",
      url: "http://localhost:5173/app",
      title: "",
      code: -102,
      description: "ERR_CONNECTION_REFUSED",
      download: { id: "d1", fileName: "a.pdf" },
    },
    { _tag: "Idle" },
  ]) {
    results.status.push(
      await ok("preview.reportStatus", {
        ...tab,
        navStatus,
        canGoBack: true,
        canGoForward: false,
      }),
    );
  }
  results.missingTab = await failed("preview.resize", {
    threadId,
    tabId: "tab_missing",
    viewport: { _tag: "fill" },
  });
  results.resized = await ok("preview.resize", {
    ...tab,
    viewport: { _tag: "freeform", width: 800, height: 600 },
  });
  results.adjusted = [
    await ok("preview.adjust", {
      ...tab,
      colorScheme: "light",
      zoomFactor: 2,
      hardReload: true,
      clear: "cache",
    }),
    await ok("preview.adjust", { ...tab, hardReload: false }),
  ];
  results.undecodable = [];
  for (const [tag, payload] of [
    ["preview.resize", { ...tab, viewport: { _tag: "freeform", width: 10, height: 600 } }],
    ["preview.adjust", { ...tab, zoomFactor: 1.2 }],
    ["preview.open", { threadId: "   " }],
  ]) {
    results.undecodable.push((await rpc(tag, payload))._tag);
  }
  results.listed = await ok("preview.list", { threadId });
  await ok("preview.close", tab);
  await ok("preview.close", tab);
  results.afterOne = await ok("preview.list", { threadId });
  await ok("preview.close", { threadId });
  results.afterAll = await ok("preview.list", { threadId });

  const deadlineForEvents = Date.now() + 10_000;
  while (events.at(-1)?.revision !== results.afterAll.revision) {
    NodeAssert.default(Date.now() < deadlineForEvents, `events: ${JSON.stringify(events)}`);
    await new Promise((resolve) => {
      waitingForEvents = resolve;
      setTimeout(resolve, 100);
    });
  }
  results.events = events.filter((event) => event.revision <= results.afterAll.revision);

  // Last, because Node's server browser loads this tab and publishes its own events for it.
  const hosted = await ok("preview.open", { threadId, runtime: "server", url: "localhost:1" });
  results.hosted = hosted;
  results.serverTab = await failed("preview.reportStatus", {
    threadId,
    tabId: hosted.tabId,
    navStatus: { _tag: "Idle" },
    canGoBack: false,
    canGoForward: false,
  });
  await ok("preview.close", { threadId });

  const epoch = results.afterAll.serverEpoch;
  const output = JSON.parse(
    JSON.stringify(results)
      .replaceAll(epoch, "<epoch>")
      .replaceAll(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z/g, "<time>"),
  );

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
