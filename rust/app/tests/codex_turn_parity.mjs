import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodeSqlite from "node:sqlite";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";
import { checkQueuePromotion, checkQueueSteering } from "./queue_steering_cases.mjs";

const queue = process.argv.includes("--queue");
const forceStop = process.argv.includes("--force-stop");
const [build] = process.argv.slice(2).filter((arg) => !arg.startsWith("--"));
const original = NodePath.resolve(
  process.env.T3_CLI_PARITY_ORIGINAL ??
    NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url)),
);
const peer = NodeURL.fileURLToPath(
  new URL(
    queue ? "./fixtures/queue_steering_peer.mjs" : "./fixtures/codex_turn_peer.mjs",
    import.meta.url,
  ),
);
const scratch = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-codex-turn-"));
const cwd = NodePath.join(scratch, "workspace");
NodeFS.mkdirSync(cwd);
const home = NodePath.join(scratch, "home");
NodeFS.mkdirSync(NodePath.join(home, "userdata"), { recursive: true });
const trace = NodePath.join(scratch, "trace.jsonl");
NodeFS.writeFileSync(trace, "");
const gate = NodePath.join(scratch, "release");
const startTool = NodePath.join(scratch, "start-tool");
const outputThread = NodePath.join(scratch, "output-thread");
const stopGate = NodePath.join(scratch, "stop-gate");
const steerGate = NodePath.join(scratch, "steer-gate");
const provider = NodePath.join(scratch, "codex" + NodePath.extname(process.execPath));
const launcher = NodePath.join(scratch, "launcher.rs");
NodeFS.writeFileSync(
  launcher,
  `fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if std::env::current_exe().unwrap().file_stem().unwrap() == "op" {
        assert!(args.iter().any(|arg| arg == "read"), "Unsupported op fixture arguments");
        print!("fixture title secret");
        return;
    }
    if std::env::var_os("T3_FIXTURE_MANAGED_CODEX").is_some()
        && (args.iter().any(|arg| arg == "--output-last-message")
            || args.windows(3).any(|args| args == ["mcp", "list", "--json"])) {
        let status = std::process::Command::new(std::env::var_os("T3_CODEX_TURN_NODE").unwrap())
            .arg(std::env::var_os("T3_CODEX_MANAGED_TITLE").unwrap())
            .args(&args).status().unwrap();
        std::process::exit(status.code().unwrap_or(1));
    }
    if args.iter().any(|arg| arg == "--version") {
        let exe = std::env::current_exe().unwrap();
        println!("{}", match exe.file_stem().unwrap().to_str().unwrap() {
            "agy" => "1.5.9",
            "opencode" => "1.18.32",
            "opencode2" => "2.2.5",
            "muse" => "muse 1.2.3",
            "pi" => "0.75.0",
            "claude" => "2.1.153 (Claude Code)",
            _ => "codex-cli 0.159.0",
        });
        return;
    }
    if args.windows(3).any(|args| args == ["mcp", "list", "--json"]) {
        println!("[]");
        return;
    }
    if matches!(args.first().map(String::as_str), Some("--print" | "-p")) {
        assert!(args.windows(2).any(|args| args == ["--tools", ""]));
        assert!(args.windows(2).any(|args| args == ["--permission-mode", "dontAsk"]));
        assert!(args.iter().any(|arg| arg == "--no-session-persistence"));
        let prompt = std::io::read_to_string(std::io::stdin()).unwrap();
        assert!(prompt.contains("parity title"));
        println!("{}", r#"{"type":"result","subtype":"success","is_error":false,"structured_output":{"title":"Claude fixture title"}}"#);
        return;
    }
    if args.first().map(String::as_str) == Some("exec") {
        // A one-shot turn, which compaction uses, stays open until the server stops it.
        if !args.iter().any(|arg| arg == "--output-last-message") {
            std::thread::sleep(std::time::Duration::from_secs(120));
            return;
        }
        let output = args.iter().position(|arg| arg == "--output-last-message").unwrap();
        assert!(args.iter().any(|arg| arg == "--ephemeral"));
        assert!(args.iter().any(|arg| arg == "read-only"));
        let prompt = std::io::read_to_string(std::io::stdin()).unwrap();
        assert!(prompt.contains("parity title"));
        std::fs::write(&args[output + 1], r#"{"title":"Generated fixture title"}"#).unwrap();
        return;
    }
    let mode = args.first().map(String::as_str);
    let peer_mode = if mode == Some("serve") {
        let exe = std::env::current_exe().unwrap();
        match exe.file_stem().unwrap().to_str().unwrap() {
            "muse" => {
                assert!(args.iter().any(|arg| arg == "--disable-shell"));
                assert!(args.iter().any(|arg| arg == "--disable-write"));
                assert!(!args.iter().any(|arg| arg == "--trust-workspace"));
                "muse-title"
            }
            "opencode" => "opencode-title",
            "opencode2" => "opencode2-title",
            _ => panic!("Unexpected serve fixture"),
        }
    } else if mode == Some("--mode") {
        if ["--no-session", "--no-extensions", "--no-tools", "--offline"].iter()
            .all(|flag| args.iter().any(|arg| arg == flag)) {
            if std::env::var_os("T3_FIXTURE_EXPECT_PRIVATE").is_some() {
                let exe = std::env::current_exe().unwrap();
                assert_eq!(exe.parent().unwrap().file_name().unwrap(), "private-bin");
                assert_eq!(std::env::var("T3_FIXTURE_PRIVATE_TITLE").unwrap(), "pi private env");
                assert!(args.windows(2).any(|args| args == ["--theme", "fixture theme"]));
                assert!(!args.iter().any(|arg| ["--tools", "--extension", "blocked"].contains(&arg.as_str())));
                assert!(std::env::var_os("T3_MCP_BEARER_TOKEN").is_none());
            }
            "pi-title"
        } else { "pi-probe" }
    } else if matches!(mode, Some("app-server" | "acp")) {
        &args[0]
    } else {
        eprintln!("Unsupported fixture CLI arguments");
        std::process::exit(42);
    };
    let status = std::process::Command::new(std::env::var_os("T3_CODEX_TURN_NODE").unwrap())
        .arg(std::env::var_os("T3_CODEX_TURN_PEER").unwrap())
        .arg(peer_mode).args(args.iter().skip(1)).status().unwrap();
    std::process::exit(status.code().unwrap_or(1));
}`,
);
NodeChildProcess.execFileSync("rustc", [launcher, "-o", provider]);
NodeFS.copyFileSync(provider, NodePath.join(scratch, "op" + NodePath.extname(process.execPath)));
// A managed title child must see only the private runtime, and its token helper must answer.
const managedTitle = NodePath.join(scratch, "managed-title.cjs");
NodeFS.writeFileSync(
  managedTitle,
  `const assert = require("node:assert/strict");
const fs = require("node:fs");
const { execFileSync } = require("node:child_process");
const args = process.argv.slice(2);
for (const name of ["ACCESS_TOKEN", "OPENAI_API_KEY", "OPENAI_BASE_URL", "T3CODE_CODEX_LAUNCH_ARGS"]) {
  assert.equal(process.env[name], undefined, name);
}
assert.equal(process.env.T3_FIXTURE_TITLE_SECRET, "fixture title secret");
assert.match(
  process.env.CODEX_HOME.replaceAll("\\\\", "/"),
  /providers\\/codex\\/fixture_managed_codex\\/shadow$/,
);
assert.ok(args.includes('model_provider="openai_token_sharing"'));
const provider = args.find((arg) => arg.startsWith("model_providers.openai_token_sharing="));
const [, command, helper] = provider.match(/auth=\\{command=(.*?),args=(\\[.*?\\]),timeout_ms=/);
const token = execFileSync(JSON.parse(command), JSON.parse(helper), { encoding: "utf8" });
assert.equal(token.trim(), "fixture-access");
const output = args.indexOf("--output-last-message");
if (output === -1) console.log("[]");
else {
  assert.match(fs.readFileSync(0, "utf8"), /parity title/);
  fs.writeFileSync(args[output + 1], JSON.stringify({ title: "Managed fixture title" }));
}
`,
);
const claude = NodePath.join(scratch, "claude" + NodePath.extname(process.execPath));
NodeFS.copyFileSync(provider, claude);
const pi = NodePath.join(scratch, "pi" + NodePath.extname(process.execPath));
NodeFS.copyFileSync(provider, pi);
const agy = NodePath.join(scratch, "agy" + NodePath.extname(process.execPath));
NodeFS.copyFileSync(provider, agy);
const opencode = NodePath.join(scratch, "opencode" + NodePath.extname(process.execPath));
NodeFS.copyFileSync(provider, opencode);
const opencode2 = NodePath.join(scratch, "opencode2" + NodePath.extname(process.execPath));
NodeFS.copyFileSync(provider, opencode2);
const muse = NodePath.join(scratch, "muse" + NodePath.extname(process.execPath));
NodeFS.copyFileSync(provider, muse);
const siblingProvider = NodePath.join(
  scratch,
  "codex-sibling" + NodePath.extname(process.execPath),
);
if (forceStop) NodeFS.copyFileSync(provider, siblingProvider);
const env = {
  ...Object.fromEntries(
    Object.entries(process.env).filter(([key]) =>
      /^(PATH|SYSTEMROOT|WINDIR|SYSTEMDRIVE|COMSPEC|PATHEXT|TEMP|TMP|TMPDIR)$/i.test(key),
    ),
  ),
  // Node imports global Antigravity config into provider profiles, so give the spawned server a fixture home.
  HOME: home,
  USERPROFILE: home,
  T3CODE_HOME: home,
  CODEX_HOME: NodePath.join(home, "codex"),
  PATH: scratch + NodePath.delimiter + process.env.PATH,
  NO_COLOR: "1",
  CI: "1",
  T3CODE_TELEMETRY_ENABLED: "false",
  // These checks keep several turns open at once; host load must not hold a new one past waitFor.
  T3CODE_IGNORE_HOST_LOAD: "1",
  ...(forceStop ? { T3_CODEX_FORCE_STOP: "1" } : {}),
  T3_CODEX_TURN_NODE: process.execPath,
  T3_CODEX_MANAGED_TITLE: managedTitle,
  T3_CODEX_TURN_PEER: peer,
  T3_CODEX_TURN_TRACE: trace,
  T3_CODEX_TURN_GATE: gate,
  T3_CODEX_START_TOOL: startTool,
  T3_CODEX_STEER_GATE: steerGate,
  T3_CODEX_STOP_GATE: stopGate,
  T3_CODEX_TURN_OUTPUT_THREAD: outputThread,
};
const fallback = NodePath.join(scratch, "fallback.log");
if (build) {
  NodeFS.writeFileSync(fallback, "");
  env.T3_FIXTURE_EXPECT_PRIVATE = "1";
  env.RUST_ANYTHING_FALLBACK_LOG = fallback;
  env.T3_OBSCURA_EXE = provider;
}
NodeFS.writeFileSync(
  NodePath.join(home, "userdata", "settings.json"),
  JSON.stringify({
    defaultRuntimeMode: "approval-required",
    ...(forceStop
      ? {
          providerInstances: {
            "codex-sibling": {
              driver: "codex",
              enabled: true,
              config: { binaryPath: siblingProvider },
            },
          },
        }
      : {}),
  }),
);
const executable = build ? NodePath.resolve(build) : process.execPath;
const prefix = build ? [] : [original];
const cli = (...args) =>
  JSON.parse(
    NodeChildProcess.execFileSync(executable, [...prefix, ...args, "--json"], {
      env,
      cwd,
      encoding: "utf8",
      timeout: 45_000,
      windowsHide: true,
    }),
  );
function rpcSocket(url) {
  const socket = new WebSocket(url);
  socket.addEventListener("message", ({ data }) => {
    if (JSON.parse(data)._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
  });
  return socket;
}
async function rpc(socket, request) {
  const messages = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(10_000) });
  socket.send(JSON.stringify({ _tag: "Request", headers: [], ...request }));
  for await (const [{ data }] of messages) {
    const frame = JSON.parse(data);
    if (frame._tag === "Exit" && frame.requestId === request.id) return frame.exit;
  }
  throw Error(`Missing RPC reply for ${request.id}`);
}
const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
await NodeEvents.once(reservation, "listening");
const { port } = reservation.address();
await new Promise((done) => reservation.close(done));
const child = NodeChildProcess.spawn(
  executable,
  [
    ...prefix,
    "serve",
    "--host",
    "127.0.0.1",
    "--port",
    String(port),
    "--no-browser",
    "--dev-url",
    "http://127.0.0.1:1",
  ],
  {
    env,
    cwd,
    stdio: ["ignore", "pipe", "pipe"],
    windowsHide: true,
  },
);
const closed = NodeEvents.once(child, "close");
const origin = `http://127.0.0.1:${port}`;
let logs = "";
for (const stream of [child.stdout, child.stderr]) {
  stream.setEncoding("utf8").on("data", (chunk) => {
    logs = (logs + chunk).slice(-4000);
  });
}
let observation;
try {
  const deadline = Date.now() + 90_000;
  while (true) {
    const response = await fetch(`${origin}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1000),
    }).catch(() => null);
    await response?.body?.cancel();
    if (response?.ok) break;
    NodeAssert.default.ok(
      child.exitCode === null && Date.now() < deadline,
      logs || "Server did not start",
    );
    await NodeTimersPromises.setTimeout(100);
  }
  NodeChildProcess.execFileSync(executable, [...prefix, "project", "add", cwd], {
    env,
    cwd,
    timeout: 45000,
  });
  using db = new NodeSqlite.DatabaseSync(NodePath.join(home, "userdata", "statev2.sqlite"), {
    readOnly: true,
  });
  db.exec("PRAGMA busy_timeout=5000");
  const status = (runId) =>
    db.prepare("SELECT status FROM orchestration_v2_projection_runs WHERE run_id=?").get(runId)
      ?.status;
  async function waitFor(read, label) {
    const end = Date.now() + 20_000;
    for (;;) {
      const value = read();
      if (value) return value;
      NodeAssert.default.ok(Date.now() < end, `${label}\n${JSON.stringify(observation)}\n${logs}`);
      await NodeTimersPromises.setTimeout(30);
    }
  }
  if (queue) {
    const context = { build, cli, cwd, gate, home, status, trace, waitFor };
    await checkQueueSteering(context);
    await checkQueuePromotion({ ...context, origin, rpc: rpcOnce });
    if (build) NodeAssert.default.equal(NodeFS.readFileSync(fallback, "utf8"), "");
  } else if (forceStop) {
    await checkForceStop(db, status, waitFor);
    await checkForceStopApprovals(db, status, waitFor);
    if (build) NodeAssert.default.equal(NodeFS.readFileSync(fallback, "utf8"), "");
  } else {
    await checkTurn(db, status, waitFor, (value) => {
      observation = value;
    });
  }
} finally {
  NodeFS.writeFileSync(startTool, "");
  NodeFS.writeFileSync(gate, "");
  NodeFS.writeFileSync(steerGate, "");
  NodeFS.writeFileSync(stopGate, "");
  child.kill();
  await closed;
  await NodeFS.promises
    .rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    .catch((error) => {
      if (error.code !== "EBUSY" && error.code !== "EPERM") throw error;
    });
}

async function checkTurn(db, status, waitFor, observe) {
  const liveTurn = db.prepare(`SELECT 1 FROM orchestration_v2_projection_provider_turns t
    JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id=t.run_attempt_id
    WHERE a.run_id=? AND t.status='running'`);
  const fresh = cli(
    "thread",
    "start",
    cwd,
    "parity first",
    "--provider",
    "codex",
    "--model",
    "gpt-5.6-luna",
  );
  const text = await waitFor(() => {
    NodeAssert.default.notEqual(
      status(fresh.runId),
      "failed",
      "Fresh turn failed before app-server progress",
    );
    return db
      .prepare(`SELECT json_extract(payload_json,'$.text') AS text
      FROM orchestration_v2_projection_turn_items WHERE run_id=? AND type='assistant_message' AND status='running'`)
      .get(fresh.runId)?.text;
  }, "Assistant delta did not reach the projection");
  NodeAssert.default.equal(text, "Codex ");
  NodeFS.writeFileSync(startTool, "");
  const commandItem = () =>
    db
      .prepare(`SELECT status,json_extract(payload_json,'$.output') AS output
    FROM orchestration_v2_projection_turn_items WHERE run_id=? AND type='command_execution'
    AND json_extract(payload_json,'$.input')='echo fixture'`)
      .get(fresh.runId);
  const progress = await waitFor(() => {
    const command = commandItem();
    observe(command);
    if (command?.status === "running" && (!build || command.output === "fixture\n")) {
      return { text, tool: "running" };
    }
  }, "Running command did not reach the projection");
  NodeFS.writeFileSync(gate, "");
  await waitFor(() => status(fresh.runId) === "completed", "Fresh turn did not complete");
  const tool = commandItem();
  NodeAssert.default.equal(tool?.status, "completed");
  NodeAssert.default.equal(tool?.output, "fixture\n");
  const resumed = cli("thread", "send", fresh.threadId, "parity resumed", "--wait");
  const cancelled = cli("thread", "send", fresh.threadId, "parity cancel");
  const requests = () =>
    NodeFS.readFileSync(trace, "utf8").trim().split("\n").filter(Boolean).map(JSON.parse);
  await waitFor(
    () => requests().some(({ prompt }) => prompt === "parity cancel"),
    "Cancel turn did not start",
  );

  const pair = NodeChildProcess.execFileSync(
    executable,
    [...prefix, "pair", "--scope", "orchestration:operate", "--scope", "orchestration:read"],
    {
      env,
      cwd,
      encoding: "utf8",
      timeout: 30_000,
    },
  );
  const credential = /^Token: (.+)$/m.exec(pair)?.[1];
  NodeAssert.default.ok(credential);
  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.default.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();
  const ticket = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.default.equal(ticket.status, 200);
  const { ticket: wsTicket } = await ticket.json();
  const socket = rpcSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(wsTicket)}`,
  );
  try {
    await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5000) });
    const answer = await rpc(socket, {
      id: "cancel",
      tag: "orchestration.dispatchCommand",
      payload: {
        type: "run.interrupt",
        commandId: "fixture-interrupt",
        threadId: fresh.threadId,
        runId: cancelled.runId,
      },
    });
    NodeAssert.default.equal(answer._tag, "Success", JSON.stringify(answer));
  } finally {
    socket.close();
  }
  const interrupt = await waitFor(
    () => requests().find(({ method }) => method === "turn/interrupt"),
    "Codex did not receive turn/interrupt",
  );
  await waitFor(() => status(cancelled.runId) === "interrupted", "Cancellation did not settle");
  const calls = requests();
  const native = calls.filter(({ method }) => method === "turn/start");
  NodeAssert.default.equal(native.length, 3);
  NodeAssert.default.equal(new Set(native.map(({ threadId }) => threadId)).size, 1);
  NodeAssert.default.equal(calls.filter(({ method }) => method === "thread/start").length, 1);
  NodeAssert.default.ok(
    calls
      .filter(({ method }) => method === "thread/resume")
      .every(({ threadId }) => threadId === native[0].threadId),
  );
  if (build) {
    NodeAssert.default.equal(new Set(native.map(({ pid }) => pid)).size, 1);
    const opened = calls.filter(({ method }) => ["thread/start", "thread/resume"].includes(method));
    NodeAssert.default.deepEqual(
      opened.map(({ deliveryRun }) => deliveryRun),
      [fresh.runId, resumed.runId, cancelled.runId],
    );
    NodeAssert.default.deepEqual(
      opened.map(({ previewStatus }) => previewStatus),
      [200, 200, 200],
    );
    NodeAssert.default.deepEqual(
      opened.map(({ previousPreviewStatus }) => previousPreviewStatus),
      [undefined, 401, 401],
    );
    const recovered = cli("thread", "send", fresh.threadId, "parity resumed", "--wait");
    NodeAssert.default.equal(status(recovered.runId), "completed");
    NodeAssert.default.notEqual(
      requests()
        .filter(({ method }) => method === "turn/start")
        .at(-1).pid,
      native[0].pid,
    );
  }
  NodeAssert.default.equal(interrupt.threadId, native[0].threadId);
  NodeAssert.default.equal(interrupt.turnId, "12345678-1234-4abc-8123-123456789ab2");
  const replies = db
    .prepare(`SELECT json_extract(payload_json,'$.text') AS text
    FROM orchestration_v2_projection_turn_items WHERE run_id IN (?,?) AND type='assistant_message'
    ORDER BY ordinal`)
    .all(fresh.runId, resumed.runId)
    .map(({ text }) => text);
  NodeAssert.default.deepEqual(replies, ["Codex parity", "Codex parity"]);
  if (build)
    NodeAssert.default.equal(NodeFS.readFileSync(fallback, "utf8"), "", "Rust delegated to Node");
  const outcome = {
    statuses: [status(fresh.runId), resumed.status, status(cancelled.runId)],
    prompts: native.map(({ prompt }) => prompt),
    progress,
    toolOutput: tool.output,
    replies,
    interrupt,
  };
  const expected = JSON.parse(
    NodeFS.readFileSync(new URL("./fixtures/codex_turn_oracle.json", import.meta.url)),
  );
  NodeAssert.default.deepEqual(outcome, expected);
  const controlTicket = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  }).then((response) => response.json());
  const control = rpcSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(controlTicket.ticket)}`,
  );
  try {
    await NodeEvents.once(control, "open", { signal: AbortSignal.timeout(5000) });
    const dispatch = async (
      payload,
      tag = "orchestration.dispatchCommand",
      expected = "Success",
    ) => {
      const exit = await rpc(control, {
        id: payload.commandId,
        tag,
        payload: { threadId: fresh.threadId, ...payload },
      });
      NodeAssert.default.equal(exit._tag, expected, JSON.stringify(exit));
    };
    const pending = (run, kind) =>
      db
        .prepare(
          `SELECT q.runtime_request_id FROM orchestration_v2_projection_runtime_requests q
        JOIN orchestration_v2_projection_nodes n USING(node_id)
        WHERE n.run_id=? AND q.status='pending' AND q.kind=?`,
        )
        .get(run, kind)?.runtime_request_id;
    const projectId = db.prepare("SELECT project_id FROM projection_projects").get().project_id;
    const automaticAcceptance = { action: "accept", content: { persist: "once" } };
    for (const [runtimeMode, scenario, decision, expected] of [
      [
        "approval-required",
        "form",
        "acceptAlways",
        { action: "accept", content: { persist: "always" }, _meta: { persist: "always" } },
      ],
      ["full-access", "form", null, automaticAcceptance],
      ["full-access", "invalid", null, { action: "cancel" }],
      ["full-access", "url", null, { action: "cancel" }],
      // Node has no registered T3-owned request with this prompt. Rust reserves the name.
      [
        "full-access",
        "t3",
        build ? "decline" : null,
        build ? { action: "decline" } : automaticAcceptance,
      ],
    ]) {
      const threadId = `fixture-mcp-${runtimeMode}-${scenario}`;
      await dispatch(
        {
          commandId: threadId,
          threadId,
          projectId,
          title: "MCP elicitation",
          modelSelection: { instanceId: "codex", model: "gpt-6-astra" },
          runtimeMode,
          interactionMode: "default",
          workspaceStrategy: { type: "root" },
          initialMessage: { text: `parity elicitation ${scenario}`, attachments: [] },
        },
        "orchestration.launchThread",
      );
      const { run_id: runId } = await waitFor(
        () =>
          db
            .prepare("SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=?")
            .get(threadId),
        `${threadId} did not create a run`,
      );
      if (decision !== null) {
        const reply = {
          type: "runtime-request.respond",
          threadId,
          commandId: `${threadId}-reply`,
          requestId: await waitFor(
            () => pending(runId, "mcp-elicitation"),
            `${threadId} did not ask for approval`,
          ),
          decision,
        };
        if (build && decision === "decline") {
          await dispatch(
            { ...reply, commandId: `${threadId}-feedback`, feedback: "Try again." },
            "orchestration.dispatchCommand",
            "Failure",
          );
          NodeAssert.default.equal(pending(runId, "mcp-elicitation"), reply.requestId);
        }
        await dispatch(reply);
      }
      await waitFor(() => status(runId) === "completed", `${threadId} did not settle`);
      NodeAssert.default.deepEqual(
        requests()
          .filter((call) => call.method === "request-reply")
          .at(-1),
        { method: "request-reply", ...expected },
      );
      NodeAssert.default.equal(
        db
          .prepare(
            `SELECT count(*) AS requests FROM orchestration_v2_projection_runtime_requests
         JOIN orchestration_v2_projection_nodes USING(node_id) WHERE run_id=?`,
          )
          .get(runId).requests,
        decision === null ? 0 : 1,
        threadId,
      );
    }
    console.log("MCP elicitation policy checks passed");

    for (const decision of ["accept", "decline"]) {
      const approval = cli("thread", "send", fresh.threadId, `parity ${decision}`);
      await dispatch({
        type: "runtime-request.respond",
        commandId: `fixture-${decision}`,
        requestId: await waitFor(
          () => pending(approval.runId, "file-change"),
          "Approval was not projected",
        ),
        decision,
      });
      await waitFor(() => status(approval.runId) === "completed", "Approval reply did not settle");
      NodeAssert.default.ok(requests().some((call) => call.decision === decision));
    }
    if (build) {
      const approval = cli("thread", "send", fresh.threadId, "parity decline");
      const requestId = await waitFor(() => pending(approval.runId, "file-change"));
      const readRequest = () =>
        JSON.parse(
          db
            .prepare(
              "SELECT payload_json FROM orchestration_v2_projection_runtime_requests WHERE runtime_request_id=?",
            )
            .get(requestId).payload_json,
        );
      const decline = {
        type: "runtime-request.respond",
        commandId: "fixture-approval-feedback",
        threadId: fresh.threadId,
        requestId,
        decision: "decline",
        feedback: "Please ask before changing this file.",
      };
      const replyCount = requests().filter((call) => call.method === "request-reply").length;
      for (const [label, overrides] of [
        ["accept", { decision: "accept" }],
        ["blank", { feedback: "  " }],
        ["null", { feedback: null }],
      ]) {
        await dispatch(
          { ...decline, ...overrides, commandId: `fixture-feedback-${label}` },
          "orchestration.dispatchCommand",
          "Failure",
        );
        NodeAssert.default.equal(readRequest().status, "pending");
      }
      await dispatch(decline);
      await dispatch(decline);
      await waitFor(() => status(approval.runId) === "completed");
      const request = readRequest();
      NodeAssert.default.equal(request.responseCapability.supportsFeedback, true);
      NodeAssert.default.equal(request.status, "resolved");
      NodeAssert.default.equal(request.feedback, decline.feedback);
      const messageId = `approval-feedback:${requestId}`;
      const message = JSON.parse(
        db
          .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?",
          )
          .get(messageId).payload_json,
      );
      NodeAssert.default.equal(message.nodeId, request.nodeId);
      NodeAssert.default.equal(message.role, "user");
      NodeAssert.default.equal(message.text, decline.feedback);
      const item = JSON.parse(
        db
          .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?",
          )
          .get(`item:${messageId}`).payload_json,
      );
      NodeAssert.default.equal(item.inputIntent, "steer");
      NodeAssert.default.equal(item.providerTurnId, request.providerTurnId);
      NodeAssert.default.equal(item.text, decline.feedback);
      NodeAssert.default.deepEqual(
        requests()
          .filter((call) => call.method === "request-reply")
          .slice(replyCount),
        [{ method: "request-reply", decision: "decline" }],
      );
      NodeAssert.default.ok(
        !requests().some((call) => JSON.stringify(call).includes(decline.feedback)),
      );
      console.log("Composer approval feedback checks passed");
    }
    const permission = cli("thread", "send", fresh.threadId, "parity permission");
    await dispatch({
      type: "runtime-request.respond",
      commandId: "fixture-permission",
      requestId: await waitFor(
        () => pending(permission.runId, "command"),
        "Permission request was not projected",
      ),
      decision: "decline",
    });
    await waitFor(
      () => status(permission.runId) === "completed",
      "Permission reply did not settle",
    );
    NodeAssert.default.deepEqual(
      requests().find((call) => call.permissions !== undefined)?.permissions,
      {},
    );
    for (const answer of ["yes", null]) {
      const question = cli("thread", "send", fresh.threadId, `parity input ${answer}`);
      const requestId = await waitFor(
        () => pending(question.runId, "user_input"),
        "Question was not projected",
      );
      const request = db
        .prepare(
          "SELECT node_id FROM orchestration_v2_projection_runtime_requests WHERE runtime_request_id=?",
        )
        .get(requestId);
      const item = JSON.parse(
        db
          .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE node_id=?",
          )
          .get(request.node_id).payload_json,
      );
      await dispatch(
        answer === null
          ? {
              type: "runtime-request.respond",
              ...(build ? { decision: "cancel" } : { decision: "cancel", answers: {} }),
              commandId: "fixture-input-dismiss",
              requestId,
            }
          : {
              type: "runtime-request.respond",
              commandId: "fixture-input-answer",
              requestId,
              answers: { [item.questions[0].id]: [answer] },
            },
      );
      await waitFor(
        () => status(question.runId) === "completed",
        `Question answer ${answer} did not settle`,
      );
      NodeAssert.default.ok(
        requests().some(
          (call) =>
            JSON.stringify(call.answers) ===
            JSON.stringify(answer === null ? {} : { choice: { answers: [answer] } }),
        ),
      );
    }
    const attachmentRun = cli("thread", "send", fresh.threadId, "parity input attachment");
    const attachmentRequest = await waitFor(() => pending(attachmentRun.runId, "user_input"));
    const { questionId } = db
      .prepare(
        `SELECT json_extract(i.payload_json, '$.questions[0].id') AS questionId
       FROM orchestration_v2_projection_turn_items i
       JOIN orchestration_v2_projection_runtime_requests q USING(node_id)
       WHERE q.runtime_request_id=?`,
      )
      .get(attachmentRequest);
    const attachmentId = "pending-12345678-1234-4abc-8123-123456789abc-txt";
    const attachmentDir = NodePath.join(home, "userdata", "attachments");
    NodeFS.mkdirSync(attachmentDir, { recursive: true });
    NodeFS.writeFileSync(NodePath.join(attachmentDir, `${attachmentId}.txt`), "fixture");
    await dispatch({
      type: "runtime-request.respond",
      commandId: "fixture-input-attachment",
      requestId: attachmentRequest,
      attachmentsByQuestionId: {
        [questionId]: [
          {
            type: "file",
            id: attachmentId,
            name: "fixture.txt",
            mimeType: "text/plain",
            sizeBytes: 7,
          },
        ],
      },
    });
    await waitFor(() => status(attachmentRun.runId) === "completed");
    const answered = JSON.parse(
      db
        .prepare(
          `SELECT i.payload_json FROM orchestration_v2_projection_turn_items i
       JOIN orchestration_v2_projection_runtime_requests q USING(node_id) WHERE q.runtime_request_id=?`,
        )
        .get(attachmentRequest).payload_json,
    ).questionAnswer;
    const storedAttachment = answered.attachmentsByQuestionId[questionId][0];
    NodeAssert.default.notEqual(storedAttachment.id, attachmentId);
    const reference = NodePath.join(attachmentDir, `${storedAttachment.id}.txt`);
    NodeAssert.default.equal(NodeFS.readFileSync(reference, "utf8"), "fixture");
    NodeAssert.default.match(
      requests()
        .filter((call) => call.method === "request-reply")
        .at(-1).answers.choice.answers[0],
      /^Attached file "fixture\.txt": /,
    );
    for (const [scenario, kind, decision, expected] of [
      [
        "legacy",
        "command",
        "decline",
        { decision: { denied: { rejection: "User declined the request." } } },
      ],
      ["patch", "file-change", "accept", { decision: "approved" }],
      ["legacy session", "command", "acceptForSession", { decision: "approved_for_session" }],
      ["legacy reused", "command", null, { decision: "approved_for_session" }],
    ]) {
      const run = cli("thread", "send", fresh.threadId, `parity ${scenario}`);
      if (decision !== null) {
        const requestId = await waitFor(
          () => pending(run.runId, kind),
          `${scenario} request was not projected`,
        );
        if (scenario === "patch") {
          const { prompt } = db
            .prepare(
              `SELECT json_extract(i.payload_json,'$.prompt') AS prompt
             FROM orchestration_v2_projection_turn_items i
             JOIN orchestration_v2_projection_runtime_requests q USING(node_id)
             WHERE q.runtime_request_id=?`,
            )
            .get(requestId);
          NodeAssert.default.equal(prompt, "delete fixture.txt");
        }
        await dispatch({
          type: "runtime-request.respond",
          commandId: `fixture-${scenario.replaceAll(" ", "-")}`,
          requestId,
          decision,
        });
      }
      await waitFor(() => status(run.runId) === "completed");
      NodeAssert.default.deepEqual(
        requests()
          .filter((call) => call.method === "request-reply")
          .at(-1),
        { method: "request-reply", ...expected },
      );
    }
    const rejected = cli("thread", "send", fresh.threadId, "parity steer rejected");
    await waitFor(() => liveTurn.get(rejected.runId), "Rejected steer target was not ready");
    const queue = async (position) =>
      dispatch({
        type: "message.dispatch",
        commandId: `fixture-steer-${position}`,
        messageId: `fixture-steer-${position}-message`,
        createdBy: "user",
        creationSource: "web",
        text: `parity steer queue ${position}`,
        attachments: [],
        dispatchMode: { type: "queue_after_active" },
      });
    await queue("before");
    await dispatch({
      type: "message.dispatch",
      commandId: "fixture-steer-rejected",
      messageId: "fixture-steer-followup",
      createdBy: "user",
      creationSource: "web",
      text: "parity steer followup",
      attachments: [],
      dispatchMode: { type: "steer_active", targetRunId: rejected.runId },
    });
    await queue("after");
    NodeFS.writeFileSync(steerGate, "");
    await waitFor(
      () => requests().some(({ prompt }) => prompt === "parity steer followup"),
      "Rejected steering was not run as a follow-up",
    );
    await waitFor(
      () =>
        db
          .prepare(
            "SELECT status FROM orchestration_v2_projection_runs WHERE json_extract(payload_json,'$.userMessageId')=?",
          )
          .get("fixture-steer-followup")?.status === "completed",
    );
    await waitFor(() => requests().some(({ prompt }) => prompt === "parity steer queue after"));
    NodeAssert.default.deepEqual(
      requests()
        .map(({ prompt }) => prompt)
        .filter(
          (text) => text === "parity steer followup" || text?.startsWith("parity steer queue "),
        ),
      ["parity steer queue before", "parity steer followup", "parity steer queue after"],
    );
    const steered = cli("thread", "send", fresh.threadId, "parity steer target");
    await waitFor(() => liveTurn.get(steered.runId), "Steer target was not ready");
    await dispatch({
      type: "message.dispatch",
      commandId: "fixture-steer",
      messageId: "fixture-steer-message",
      createdBy: "user",
      creationSource: "web",
      text: "parity steering input",
      attachments: [],
      dispatchMode: { type: "steer_active", targetRunId: steered.runId },
    });
    await waitFor(
      () =>
        requests().find(
          ({ method, input }) =>
            method === "turn/steer" && input[0].text === "parity steering input",
        ),
      "Steering did not reach the in-flight Codex turn",
    );
    await waitFor(() => status(steered.runId) === "completed", "Steered run did not settle");
    NodeAssert.default.equal(
      db
        .prepare("SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id=?")
        .get("fixture-steer-message").run_id,
      steered.runId,
    );
    for (const mode of ["steer_active", "restart_active"]) {
      const messageId = `fixture-late-${mode}`;
      const send = (targetRunId, suffix = "", expected = "Success") =>
        dispatch(
          {
            type: "message.dispatch",
            commandId: `${messageId}${suffix}`,
            messageId: `${messageId}${suffix}`,
            createdBy: "user",
            creationSource: "web",
            text: "parity resumed",
            attachments: [],
            dispatchMode: { type: mode, targetRunId },
          },
          "orchestration.dispatchCommand",
          expected,
        );
      const runForMessage = db.prepare(
        "SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id=?",
      );
      await send("unknown-run", "-unknown", "Failure");
      NodeAssert.default.equal(runForMessage.get(`${messageId}-unknown`), undefined);
      const before = requests().length;
      await send(steered.runId);
      const { run_id: followupId } = runForMessage.get(messageId);
      NodeAssert.default.notEqual(followupId, steered.runId);
      await waitFor(
        () => status(followupId) === "completed",
        "Late active delivery did not settle",
      );
      const trace = requests().slice(before);
      NodeAssert.default.ok(
        trace.some(({ method, prompt }) => method === "turn/start" && prompt === "parity resumed"),
      );
      NodeAssert.default.ok(
        !trace.some(({ method }) => method === "turn/steer" || method === "turn/interrupt"),
      );
    }
    const unread = cli("thread", "send", fresh.threadId, "parity steer stop");
    await waitFor(() => liveTurn.get(unread.runId), "Unread steer target was not ready");
    await dispatch({
      type: "message.dispatch",
      commandId: "fixture-steer-unread",
      messageId: "fixture-steer-unread-message",
      createdBy: "user",
      creationSource: "web",
      text: "parity steer unread",
      attachments: [],
      dispatchMode: { type: "steer_active", targetRunId: unread.runId },
    });
    await waitFor(() =>
      requests().some(
        ({ method, input }) => method === "turn/steer" && input[0].text === "parity steer unread",
      ),
    );
    await dispatch({
      type: "run.interrupt",
      commandId: "fixture-steer-stop",
      runId: unread.runId,
    });
    NodeFS.writeFileSync(stopGate, "");
    await waitFor(() => {
      const item = db
        .prepare(
          `SELECT status FROM orchestration_v2_projection_turn_items
           WHERE thread_id=? AND json_extract(payload_json,'$.messageId')=?`,
        )
        .get(fresh.threadId, "fixture-steer-unread-message");
      observation = { run: status(unread.runId), item, controls: requests().slice(-5) };
      return item?.status === "cancelled";
    }, "Stop did not cancel the unread steering item");
    NodeAssert.default.ok(
      db
        .prepare(
          `SELECT 1 FROM orchestration_v2_projection_turn_items
       WHERE run_id=? AND type='system_notice'
       AND json_extract(payload_json,'$.message') LIKE '%before Stop%'`,
        )
        .get(unread.runId),
    );
    NodeAssert.default.ok(!requests().some(({ prompt }) => prompt === "parity steer unread"));
    await dispatch({
      type: "message.dispatch",
      commandId: "fixture-restart-stopped-turn",
      messageId: "fixture-restart-stopped-turn",
      createdBy: "user",
      creationSource: "web",
      text: "parity resumed",
      attachments: [],
      dispatchMode: { type: "restart_active", targetRunId: unread.runId },
    });
    const resumedAfterStop = db
      .prepare("SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id=?")
      .get("fixture-restart-stopped-turn").run_id;
    NodeAssert.default.notEqual(resumedAfterStop, unread.runId);
    await waitFor(
      () => status(resumedAfterStop) === "completed",
      "Restart after Stop did not settle",
    );
    const stopped = cli("thread", "send", fresh.threadId, "parity cancel");
    await waitFor(() => requests().filter(({ prompt }) => prompt === "parity cancel").length === 2);
    await waitFor(
      () =>
        db
          .prepare(
            "SELECT 1 FROM orchestration_v2_projection_run_attempts WHERE run_id=? AND status='running'",
          )
          .get(stopped.runId),
      "Active attempt was not projected",
    );
    const interrupts = requests().filter(({ method }) => method === "turn/interrupt").length;
    await dispatch({
      type: "message.dispatch",
      commandId: "fixture-restart",
      messageId: "fixture-restart-message",
      createdBy: "user",
      creationSource: "web",
      text: "parity replacement",
      attachments: [],
      deliveryIntent: "restart",
      dispatchMode: { type: "start_immediately" },
    });
    await waitFor(
      () =>
        requests().filter(({ method }) => method === "turn/interrupt").length === interrupts + 1,
      "Restart did not interrupt the active turn",
    );
    await waitFor(
      () =>
        requests().find(({ prompt }) => prompt === "parity replacement")?.threadId ===
        interrupt.threadId,
      "Restart did not send the replacement in the existing Codex session",
    );
    await waitFor(
      () => status(stopped.runId) === "completed",
      "Replacement did not complete the original run",
    );
    NodeAssert.default.equal(
      db
        .prepare("SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id=?")
        .get("fixture-restart-message").run_id,
      stopped.runId,
    );
    NodeAssert.default.deepEqual(
      db
        .prepare(
          "SELECT status FROM orchestration_v2_projection_run_attempts WHERE run_id=? ORDER BY attempt_ordinal",
        )
        .all(stopped.runId)
        .map(({ status }) => status),
      ["superseded", "completed"],
    );
    const waiting = cli("thread", "send", fresh.threadId, "parity input stop");
    const waitingRequest = await waitFor(
      () => pending(waiting.runId, "user_input"),
      "Input request was not projected before stopping",
    );
    await dispatch({
      type: "run.interrupt",
      commandId: "fixture-interrupt-pending-input",
      runId: waiting.runId,
    });
    await waitFor(
      () =>
        db
          .prepare(
            "SELECT status FROM orchestration_v2_projection_runtime_requests WHERE runtime_request_id=?",
          )
          .get(waitingRequest).status === "cancelled",
      "Stopping did not cancel the outstanding input",
    );
    const titleThread = "fixture-auto-title";

    await dispatch(
      {
        commandId: "fixture-title-launch",
        threadId: titleThread,
        projectId,
        title: "Title seed",
        generateTitle: true,
        modelSelection: { instanceId: "codex", model: "gpt-6-astra" },
        runtimeMode: "approval-required",
        interactionMode: "default",
        workspaceStrategy: { type: "root" },
        initialMessage: { text: "parity title held", attachments: [] },
      },
      "orchestration.launchThread",
    );
    const titleState = db.prepare(
      `SELECT t.title, r.run_id, r.status, json_extract(t.payload_json, '$.titleRegeneration') AS pending,
        json_extract(t.payload_json, '$.lastTitleRegeneration') AS outcome
        FROM orchestration_v2_projection_threads t
        LEFT JOIN orchestration_v2_projection_runs r USING(thread_id) WHERE t.thread_id=?`,
    );
    const titled = await waitFor(() => {
      observation = titleState.get(titleThread);
      return observation &&
        (observation.outcome ||
          (observation.pending === null && observation.title !== "Title seed"))
        ? observation
        : undefined;
    }, "Automatic title generation did not settle");
    NodeAssert.default.equal(titled.title, "Generated fixture title", titled.outcome);
    NodeAssert.default.equal(titled.pending, null);
    // Launch naming is not a regeneration in Node's projection.
    if (build) NodeAssert.default.equal(JSON.parse(titled.outcome).status, "renamed");
    else NodeAssert.default.equal(titled.outcome, null);

    NodeAssert.default.ok(!["completed", "failed", "interrupted"].includes(titled.status));
    await dispatch({
      type: "run.interrupt",
      threadId: titleThread,
      commandId: "fixture-interrupt-title-turn",
      runId: titled.run_id,
    });
    await waitFor(() => status(titled.run_id) === "interrupted");

    const settingsPath = NodePath.join(home, "userdata", "settings.json");
    const settings = JSON.parse(NodeFS.readFileSync(settingsPath, "utf8"));
    settings.providerInstances ??= {};
    settings.providerInstances.claudeAgent = {
      driver: "claudeAgent",
      config: { binaryPath: claude },
    };
    settings.providerInstances.antigravity = {
      driver: "antigravity",
      enabled: true,
      config: { binaryPath: agy },
    };
    settings.providerInstances.pi = { driver: "pi", enabled: true, config: { binaryPath: pi } };
    settings.providerInstances.opencode = {
      driver: "opencode",
      enabled: true,
      config: { binaryPath: opencode },
    };
    const checkPiShim = build && NodePath.sep === "\\";
    const encode = (value) => Buffer.from(value).toString("base64url");
    const secrets = NodePath.join(NodePath.dirname(settingsPath), "secrets");
    NodeFS.mkdirSync(secrets, { recursive: true });
    const slot = ["opencode", "opencode", "serverPassword"].map(encode).join("-");
    NodeFS.writeFileSync(
      NodePath.join(secrets, "provider-config-" + slot + ".bin"),
      "fixture-password",
    );
    settings.providerInstances.opencode.config.serverPassword = "•".repeat(6);
    settings.providerInstances.opencode.environment = [
      { name: "T3_FIXTURE_PRIVATE_TITLE", value: "opencode private env" },
    ];
    if (build) {
      const piSlot = ["pi", "T3_FIXTURE_PRIVATE_TITLE"].map(encode).join("-");
      NodeFS.writeFileSync(
        NodePath.join(secrets, "provider-env-" + piSlot + ".bin"),
        "pi private env",
      );
      const privateBin = NodePath.join(scratch, "private-bin");
      NodeFS.mkdirSync(privateBin);
      NodeFS.copyFileSync(pi, NodePath.join(privateBin, NodePath.basename(pi)));
      settings.providerInstances.pi.config.binaryPath = "pi";
      settings.providerInstances.pi.config.launchArgs =
        '--theme "fixture theme" --tools=blocked --extension blocked';
      settings.providerInstances.pi.environment = [
        { name: "PATH", value: privateBin + NodePath.delimiter + (process.env.PATH ?? "") },
        { name: "T3_FIXTURE_PRIVATE_TITLE", sensitive: true, valueRedacted: true },
        { name: "T3_MCP_BEARER_TOKEN", value: "blocked" },
      ];
      if (checkPiShim) {
        const shimBin = NodePath.join(scratch, "private-shim-bin");
        const entry = NodePath.join(
          shimBin,
          "node_modules",
          "@earendil-works",
          "pi-coding-agent",
          "dist",
        );
        NodeFS.mkdirSync(entry, { recursive: true });
        NodeFS.copyFileSync(process.execPath, NodePath.join(shimBin, "node.exe"));
        NodeFS.writeFileSync(NodePath.join(shimBin, "pi.cmd"), "@exit /b 91\r\n");
        NodeFS.writeFileSync(
          NodePath.join(entry, "cli.js"),
          `const assert = require("node:assert/strict");
const path = require("node:path");
assert.equal(path.basename(path.dirname(process.execPath)), "private-shim-bin");
assert.equal(process.env.T3_FIXTURE_PRIVATE_TITLE, "pi shim env");
assert.equal(process.env.T3_MCP_BEARER_TOKEN, undefined);
assert.deepEqual(process.argv.slice(2), [
  "--mode", "rpc", "--theme", "fixture theme", "--no-session", "--offline",
  "--no-extensions", "--no-tools",
]);
process.argv[2] = "pi-title";
import(${JSON.stringify(NodeURL.pathToFileURL(peer).href)});`,
        );
        settings.providerInstances.fixture_pi_shim = {
          ...settings.providerInstances.pi,
          environment: [
            { name: "PATH", value: shimBin },
            { name: "T3_FIXTURE_PRIVATE_TITLE", value: "pi shim env" },
            { name: "T3_MCP_BEARER_TOKEN", value: "blocked" },
          ],
        };
      }
    }
    settings.providerInstances.fixture_opencode2 = {
      driver: "opencode",
      enabled: true,
      config: { binaryPath: opencode2 },
    };
    settings.providerInstances.muse = {
      driver: "muse",
      enabled: true,
      config: { binaryPath: muse },
    };
    settings.providerInstances.disabled_title_codex = {
      driver: "codex",
      enabled: false,
      config: { binaryPath: provider },
    };
    // Managed Codex: a private runtime and account store, plus an external secret reference.
    const release = NodePath.join(home, "tools", "codex", "0.166.0");
    const exe = NodePath.extname(process.execPath);
    for (const file of [
      `bin/codex${exe}`,
      `bin/codex-code-mode-host${exe}`,
      `codex-path/rg${exe}`,
    ]) {
      NodeFS.mkdirSync(NodePath.dirname(NodePath.join(release, file)), { recursive: true });
      NodeFS.copyFileSync(provider, NodePath.join(release, file));
    }
    // oxlint-disable-next-line t3code/no-global-process-runtime -- This standalone fixture runs without an Effect runtime.
    const [arch, platform] = [NodeOS.arch(), NodeOS.platform()];
    const target = `${{ arm64: "aarch64", x64: "x86_64" }[arch]}-${
      { win32: "pc-windows-msvc", darwin: "apple-darwin", linux: "unknown-linux-musl" }[platform]
    }`;
    NodeFS.writeFileSync(
      NodePath.join(release, ".install-complete.json"),
      JSON.stringify({ version: "0.166.0", target, sha256: "a".repeat(64) }),
    );
    NodeFS.writeFileSync(
      NodePath.join(release, "codex-package.json"),
      JSON.stringify({
        version: "0.166.0",
        target,
        layoutVersion: 1,
        entrypoint: `bin/codex${exe}`,
      }),
    );
    NodeFS.writeFileSync(
      NodePath.join(release, "..", "active.json"),
      JSON.stringify({ version: "0.166.0" }),
    );
    const account = NodeCrypto.createHash("sha256")
      .update("13:codex-chatgptfixture_managed_codex")
      .digest("hex");
    NodeFS.writeFileSync(
      NodePath.join(secrets, `provider-auth-${account}.bin`),
      JSON.stringify({
        activeClientId: "oaiapp_fixture",
        sessions: [
          {
            clientId: "oaiapp_fixture",
            subject: "fixture-user",
            idToken: "fixture-sign-in",
            email: null,
            accessToken: "fixture-access",
            refreshToken: "fixture-refresh",
            expiresAt: 4102444800000,
            earliestRefreshAt: null,
            scopes: ["chatgpt.tokens.use.direct"],
          },
        ],
      }),
    );
    settings.secretProviders = {
      fixture_op: {
        kind: "one_password",
        label: "Fixture",
        config: { account: "fixture.account" },
      },
    };
    settings.providerInstances.fixture_managed_codex = {
      driver: "codex",
      enabled: true,
      config: { setupMode: "managed" },
      environment: [
        { name: "T3_FIXTURE_MANAGED_CODEX", value: "1" },
        { name: "OPENAI_BASE_URL", value: "https://example.invalid" },
        {
          name: "T3_FIXTURE_TITLE_SECRET",
          value: "",
          sensitive: true,
          secret: { provider: "fixture_op", reference: "op://vault/item/field" },
        },
      ],
    };
    if (build) {
      settings.providerInstances.fixture_signed_out_codex = {
        driver: "codex",
        enabled: true,
        config: { setupMode: "managed" },
      };
    }
    for (const [instanceId, model, expected] of [
      ["claudeAgent", "haiku", "Claude fixture title"],
      ["antigravity", "antigravity-default", "Antigravity fixture title"],
      ["pi", "default", "Pi fixture title"],
      ["fixture_managed_codex", "gpt-5.6-luna", "Managed fixture title"],
      ...(build ? [["fixture_signed_out_codex", "gpt-5.6-luna", "Title seed"]] : []),
      ...(checkPiShim ? [["fixture_pi_shim", "default", "Pi fixture title"]] : []),
      ["opencode", "fixture/title", "OpenCode fixture title"],
      ["fixture_opencode2", "fixture/title", "OpenCode 2 fixture title"],
      ["muse", "muse-fixture", "Muse fixture title"],
      ["disabled_title_codex", "gpt-5.6-luna", "Generated fixture title"],
    ]) {
      settings.textGenerationModelSelection = { instanceId, model };
      NodeFS.writeFileSync(settingsPath, JSON.stringify(settings));
      const appliedBy = Date.now() + 20_000;
      for (let attempt = 0; ; attempt++) {
        const exit = await rpc(control, {
          id: `settings-${instanceId}-${attempt}`,
          tag: "server.getSettings",
          payload: {},
        });
        NodeAssert.default.equal(exit._tag, "Success", JSON.stringify(exit));
        const applied = exit.value.textGenerationModelSelection;
        // Node resolves a disabled selection on settings reload; Rust selects at title launch.
        if (!build && instanceId === "disabled_title_codex") {
          if (applied?.instanceId === "codex") break;
        } else if (applied?.instanceId === instanceId && applied?.model === model) {
          break;
        }
        NodeAssert.default.ok(
          Date.now() < appliedBy,
          `Title settings did not reload for ${instanceId}`,
        );
        await NodeTimersPromises.setTimeout(100);
      }
      const threadId = `fixture-${instanceId}-title-thread`;
      await dispatch(
        {
          commandId: `fixture-${instanceId}-title`,
          threadId,
          projectId,
          title: "Title seed",
          generateTitle: true,
          modelSelection: { instanceId: "codex", model: "gpt-6-astra" },
          runtimeMode: "approval-required",
          interactionMode: "default",
          workspaceStrategy: { type: "root" },
          initialMessage: { text: "parity title", attachments: [] },
        },
        "orchestration.launchThread",
      );
      const title = await waitFor(() => {
        observation = titleState.get(threadId);
        return observation &&
          (observation.outcome ||
            (observation.pending === null && observation.title !== "Title seed"))
          ? observation
          : undefined;
      }, `${instanceId} title generation did not settle`);
      NodeAssert.default.equal(title.pending, null);
      if (instanceId === "fixture_signed_out_codex") {
        // An explicit managed selection never borrows another provider's credentials.
        const outcome = JSON.parse(title.outcome);
        NodeAssert.default.equal(outcome.status, "failed");
        NodeAssert.default.equal(outcome.message, "Sign in with ChatGPT to use managed Codex.");
      } else if (build) NodeAssert.default.equal(JSON.parse(title.outcome).status, "renamed");
      else NodeAssert.default.equal(title.outcome, null);
      NodeAssert.default.equal(
        title.title,
        expected,
        JSON.stringify({
          outcome: JSON.parse(title.outcome),
          errors: requests().filter((request) => request.method === "fixture-acp-error"),
        }),
      );
    }
    for (const method of [
      "fixture-opencode-delete",
      "fixture-opencode2-delete",
      "fixture-opencode2-deny",
    ]) {
      NodeAssert.default.ok(
        requests().some((request) => request.method === method),
        method,
      );
    }
    console.log("Dedicated title transports and cleanup checks passed");
  } finally {
    control.close();
  }
  if (build) {
    const mcpSend = (runId, args) => {
      const output = NodeChildProcess.execFileSync(
        executable,
        ["__agent-mcp", NodePath.join(home, "userdata"), runId],
        {
          env,
          cwd,
          encoding: "utf8",
          timeout: 45_000,
          windowsHide: true,
          input:
            JSON.stringify({
              jsonrpc: "2.0",
              id: 1,
              method: "tools/call",
              params: { name: "t3_thread_send", arguments: { threadId: fresh.threadId, ...args } },
            }) + "\n",
        },
      );
      const { result } = JSON.parse(output);
      NodeAssert.default.ok(result && !result.isError, output);
      return result.structuredContent;
    };
    for (const [entry, mode] of [
      ["mcp", undefined],
      ["mcp", "auto"],
      ["mcp", "steer"],
      ["mcp", "restart"],
      ["cli", "auto"],
      ["cli", "steer"],
      ["cli", "restart"],
    ]) {
      const target = cli("thread", "send", fresh.threadId, "parity steer target");
      await waitFor(() => liveTurn.get(target.runId), "Native control target did not start");
      const queued =
        mode === undefined ? cli("thread", "send", fresh.threadId, "parity resumed") : null;
      if (queued) {
        NodeAssert.default.equal(queued.delivery, "queued");
        NodeAssert.default.notEqual(queued.runId, target.runId);
      }
      const before = requests().length;
      const restart = mode === "restart";
      const message = restart ? "parity replacement" : "parity steering input";
      const sent =
        entry === "mcp"
          ? mcpSend(target.runId, { message, ...(mode === undefined ? {} : { mode }) })
          : cli("thread", "send", fresh.threadId, message, "--mode", mode);
      NodeAssert.default.equal(sent.runId, target.runId);
      NodeAssert.default.equal(sent.delivery, restart ? "restarted" : "steered");
      await waitFor(
        () => status(target.runId) === "completed",
        "Native active delivery did not settle",
      );
      const trace = requests().slice(before);
      if (restart) {
        NodeAssert.default.ok(trace.some(({ method }) => method === "turn/interrupt"));
        NodeAssert.default.ok(
          trace.some(
            ({ prompt, threadId }) => prompt === message && threadId === native[0].threadId,
          ),
        );
      } else {
        NodeAssert.default.ok(
          trace.some(({ method, input }) => method === "turn/steer" && input[0].text === message),
        );
        NodeAssert.default.ok(!trace.some(({ prompt }) => prompt === message));
      }
      if (queued)
        await waitFor(() => status(queued.runId) === "completed", "Queued CLI send did not run");
    }
    for (const mode of ["steer", "restart"]) {
      const refused = NodeChildProcess.spawnSync(
        executable,
        [...prefix, "thread", "send", fresh.threadId, "parity resumed", "--mode", mode],
        { env, cwd, encoding: "utf8", timeout: 45_000, windowsHide: true },
      );
      NodeAssert.default.equal(refused.status, 1);
      NodeAssert.default.match(
        refused.stderr,
        new RegExp(`No active provider turn available for ${mode}`),
      );
    }
    console.log("Native CLI and MCP active delivery checks passed");
  }
  const previous = requests().length;
  const caller = cli(
    "thread",
    "start",
    cwd,
    "parity output caller",
    "--provider",
    "codex",
    "--model",
    "gpt-5.6-luna",
  );
  await waitFor(
    () =>
      db
        .prepare(
          "SELECT 1 FROM orchestration_v2_projection_run_attempts WHERE run_id=? AND status='running'",
        )
        .get(caller.runId),
    "MCP caller did not become active",
  );
  NodeFS.writeFileSync(outputThread, caller.threadId);
  const sent = (
    await waitFor(
      () => requests().find(({ method }) => method === "output-send"),
      "Fresh structured send did not answer",
    )
  ).sent;
  NodeAssert.default.ok(!sent.isError, JSON.stringify(sent));
  const outputRun = sent.structuredContent.runId;
  NodeAssert.default.notEqual(outputRun, caller.runId);
  NodeAssert.default.equal(sent.structuredContent.delivery, "queued");
  const submission = await waitFor(() => {
    const trace = requests().slice(previous);
    observation = { status: status(outputRun), trace };
    return trace.find(({ method }) => method === "output-submit");
  }, "Structured output was not submitted");
  await waitFor(() => status(outputRun) === "completed", "Structured run did not finish");
  NodeAssert.default.equal(submission.rejected.isError, true);
  NodeAssert.default.deepEqual(submission.accepted.structuredContent, { runId: outputRun });
  NodeAssert.default.deepEqual(submission.waited.structuredContent.output, { count: 2 });
  const projected = db
    .prepare("SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id=?")
    .get(outputRun);
  const payload = JSON.parse(projected.payload_json);
  NodeAssert.default.equal(payload.freshContext, true);
  NodeAssert.default.deepEqual(payload.output.value, { count: 2 });
  const outputTrace = requests().slice(previous);
  const started = outputTrace.findIndex(({ prompt }) =>
    prompt?.startsWith("parity structured output"),
  );
  NodeAssert.default.ok(started >= 0);
  NodeAssert.default.equal(
    outputTrace
      .slice(0, started)
      .findLast(({ method }) => method === "thread/start" || method === "thread/resume").method,
    "thread/start",
  );
  console.log("MCP fresh context and structured output checks passed");
  console.log(JSON.stringify(outcome, null, 2));
}

async function rpcOnce(tag, payload, scope = "orchestration:operate") {
  const pair = NodeChildProcess.execFileSync(executable, [...prefix, "pair", "--scope", scope], {
    env,
    cwd,
    encoding: "utf8",
    timeout: 30_000,
  });
  const credential = /^Token: (.+)$/m.exec(pair)?.[1];
  NodeAssert.default.ok(credential);
  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.default.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();
  const ticket = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.default.equal(ticket.status, 200);
  const { ticket: wsTicket } = await ticket.json();
  const socket = rpcSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(wsTicket)}`,
  );
  try {
    await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5000) });
    return await rpc(socket, { id: "request", tag, payload });
  } finally {
    socket.close();
  }
}

// A force stop ends the provider session, so an approval given for that session must be asked again.
async function checkForceStopApprovals(db, status, waitFor) {
  const assert = NodeAssert.default;
  const pending = (runId) =>
    db
      .prepare(
        `SELECT q.runtime_request_id AS id FROM orchestration_v2_projection_runtime_requests q
         JOIN orchestration_v2_projection_nodes n USING(node_id)
         WHERE n.run_id=? AND q.status='pending'`,
      )
      .get(runId)?.id;
  const approve = async (threadId, requestId, commandId) => {
    const exit = await rpcOnce("orchestration.dispatchCommand", {
      type: "runtime-request.respond",
      commandId,
      threadId,
      requestId,
      decision: "acceptForSession",
    });
    assert.equal(exit._tag, "Success", JSON.stringify(exit));
  };
  const asking = cli(
    "thread",
    "start",
    cwd,
    "parity legacy session",
    "--provider",
    "codex",
    "--model",
    "gpt-5.6-luna",
  );
  const send = (prompt) => cli("thread", "send", asking.threadId, prompt);
  const first = await waitFor(() => pending(asking.runId), "Approval was not requested");
  await approve(asking.threadId, first, "force-stop-approve");
  await waitFor(() => status(asking.runId) === "completed", "Approved turn did not finish");
  const reused = send("parity legacy reused");
  await waitFor(() => status(reused.runId) === "completed", "Session approval was not reused");
  const held = send("parity cancel");
  await waitFor(
    () =>
      db
        .prepare(
          `SELECT 1 FROM orchestration_v2_projection_runs r
           JOIN orchestration_v2_projection_provider_turns t
             ON t.run_attempt_id=json_extract(r.payload_json,'$.activeAttemptId')
           WHERE r.run_id=? AND t.status='running'`,
        )
        .get(held.runId),
    "Held turn did not start",
  );
  const stopped = await rpcOnce("orchestration.forceStopThread", {
    threadId: asking.threadId,
    runId: held.runId,
  });
  assert.equal(stopped._tag, "Success", JSON.stringify(stopped));
  await waitFor(() => status(held.runId) === "interrupted", "Force-stop did not settle");
  const again = send("parity legacy reused");
  const second = await waitFor(() => pending(again.runId), "Force stop kept the session approval");
  await approve(asking.threadId, second, "force-stop-approve-again");
  await waitFor(() => status(again.runId) === "completed", "Re-approved turn did not finish");
  console.log("Force-stop discards the session's approvals");
}

async function checkForceStop(db, status, waitFor) {
  const assert = NodeAssert.default;
  const descriptor = await (await fetch(origin + "/.well-known/t3/environment")).json();
  assert.equal(descriptor.capabilities.threadForceStop, true);
  const active = cli(
    "thread",
    "start",
    cwd,
    "parity cancel",
    "--provider",
    "codex",
    "--model",
    "gpt-5.6-luna",
  );
  const requests = () =>
    NodeFS.readFileSync(trace, "utf8").trim().split("\n").filter(Boolean).map(JSON.parse);
  const started = await waitFor(
    () => requests().find(({ prompt }) => prompt === "parity cancel"),
    "Force-stop target did not start",
  );
  await waitFor(
    () =>
      db
        .prepare(
          `SELECT 1 FROM orchestration_v2_projection_provider_turns
       WHERE thread_id=? AND status='running'`,
        )
        .get(active.threadId),
    "Force-stop target has no running provider turn",
  );

  const sibling = cli(
    "thread",
    "start",
    cwd,
    "parity sibling",
    "--provider",
    "codex-sibling",
    "--model",
    "gpt-5.6-luna",
  );
  const other = await waitFor(
    () => requests().find(({ prompt }) => prompt === "parity sibling"),
    "Sibling turn did not start",
  );
  assert.notEqual(other.pid, started.pid);
  const followup = cli("thread", "send", active.threadId, "parity resumed");
  await waitFor(() => status(followup.runId) === "queued", "Follow-up was not queued");
  const force = (runId, scope) =>
    rpcOnce("orchestration.forceStopThread", { threadId: active.threadId, runId }, scope);
  const denied = await force(active.runId, "orchestration:read");
  assert.equal(
    denied.cause?.[0]?.error?._tag,
    "EnvironmentAuthorizationError",
    JSON.stringify(denied),
  );
  const queued = await force(followup.runId);
  assert.deepEqual(queued, {
    _tag: "Failure",
    cause: [
      {
        _tag: "Fail",
        error: {
          _tag: "OrchestrationV2ForceStopThreadError",
          threadId: active.threadId,
          reason: "superseded",
        },
      },
    ],
  });
  assert.equal(status(active.runId), "running");
  assert.equal(status(followup.runId), "queued");

  const stopped = await force(active.runId);
  assert.equal(stopped._tag, "Success", JSON.stringify(stopped));
  assert.ok(
    ["killed", "released", "releasing"].includes(stopped.value.outcome),
    JSON.stringify(stopped),
  );
  assert.deepEqual(stopped.value.sharedWithThreadIds, []);
  await waitFor(
    () => status(active.runId) === "interrupted",
    "Force-stop did not settle the active run",
  );
  await waitFor(
    () => status(followup.runId) === "completed",
    "Queued follow-up did not complete after force-stop",
  );
  await waitFor(() => {
    try {
      process.kill(started.pid, 0);
      return false;
    } catch (error) {
      if (error.code === "ESRCH") return true;
      throw error;
    }
  }, "Force-stop did not reap the owned fixture process");
  assert.ok(
    !requests().some(({ method }) => method === "turn/interrupt"),
    "Force-stop sent a cooperative interrupt",
  );
  const stale = await force(active.runId);
  assert.deepEqual(stale, queued);
  assert.equal(status(followup.runId), "completed");
  assert.equal(status(sibling.runId), "running");
  assert.doesNotThrow(() => process.kill(other.pid, 0));
  const siblingStop = await rpcOnce("orchestration.forceStopThread", {
    threadId: sibling.threadId,
    runId: sibling.runId,
  });
  assert.equal(siblingStop._tag, "Success", JSON.stringify(siblingStop));
  await waitFor(
    () => status(sibling.runId) === "interrupted",
    "Sibling did not settle during fixture cleanup",
  );
  console.log(
    "Force-stop reaps the owned provider process and preserves queued, newer, and sibling runs",
  );
}
