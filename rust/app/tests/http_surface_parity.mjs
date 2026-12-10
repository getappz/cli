import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTest from "node:test";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";
import { authenticatedCases, reviewedRpcCases } from "./authenticated_surface_cases.mjs";
import { anonymousHttpCases } from "./http_surface_cases.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node rust/app/tests/http_surface_parity.mjs <Rust binary> [case]");
const root = NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const original = NodePath.join(root, "apps", "server", "src", "bin.ts");

async function capture(native, casesToRun) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-http-surface-"));
  const fallback = NodePath.join(home, "fallback.log");
  // Start with only process-launch necessities so a user's auth, cloud, or
  // Rust frontend settings cannot change which server or profile is tested.
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([key]) =>
      /^(PATH|SYSTEMROOT|WINDIR|SYSTEMDRIVE|COMSPEC|PATHEXT|TEMP|TMP|TMPDIR)$/i.test(key),
    ),
  );
  const devCredential = "authenticated-surface-fixture-credential-0000";
  Object.assign(env, {
    HOME: home,
    ...(casesToRun.length === 0 && !native ? { T3CODE_DEV_AUTH_TOKEN: devCredential } : {}),
    USERPROFILE: home,
    T3CODE_HOME: home,
    CI: "1",
    NO_COLOR: "1",
    T3CODE_TELEMETRY_ENABLED: "false",
    ...(native ? { RUST_ANYTHING_FALLBACK_LOG: fallback } : {}),
  });
  const argv = [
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
  ];
  const child = NodeChildProcess.spawn(
    native ?? process.execPath,
    native ? argv : [original, ...argv],
    {
      cwd: root,
      env,
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    },
  );
  const closed = NodeEvents.once(child, "close");
  void closed.catch(() => {});
  let output = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8").on("data", (chunk) => {
      output = (output + chunk).slice(-8192);
    });
  }
  try {
    const deadline = Date.now() + 300_000;
    for (;;) {
      await Promise.race([
        NodeTimersPromises.setTimeout(100),
        closed.then(([code]) => {
          throw new Error(`${native ? "Rust" : "Node"} server exited ${code}\n${output}`);
        }),
      ]);
      try {
        const response = await fetch(origin + "/.well-known/t3/environment", {
          signal: AbortSignal.timeout(1000),
        });
        await response.body?.cancel();
        if (response.ok) break;
        throw new Error("Readiness response: " + response.status);
      } catch (error) {
        if (Date.now() >= deadline) {
          throw new Error(`${native ? "Rust" : "Node"} server did not start\n${output}`, {
            cause: error,
          });
        }
      }
    }

    const results = [];
    for (const { method, path, body, headers, metadataUrls } of casesToRun) {
      const response = await fetch(origin + path, {
        method,
        headers: {
          ...headers,
          ...(body === undefined
            ? {}
            : {
                "Content-Type": "application/json",
                Accept: "application/json, text/event-stream",
              }),
        },
        body: JSON.stringify(body),
        redirect: "manual",
        signal: AbortSignal.timeout(5000),
      });
      const type = response.headers.get("content-type")?.split(";")[0] ?? null;
      const text = await response.text();
      const data = type === "application/json" && text ? JSON.parse(text) : text;
      // The servers mint independent trace IDs for each request.
      if (data && Object.hasOwn(data, "traceId")) {
        NodeAssert.match(data.traceId, /^[a-f0-9]{32}$/);
        data.traceId = "<trace-id>";
      }
      const publicOrigin =
        headers?.["X-Forwarded-Proto"] === "https" ? "https://127.0.0.1:" + port : origin;
      if (metadataUrls && response.ok && type === "application/json") {
        for (const [key, suffix] of Object.entries(metadataUrls)) {
          const atOrigin = (base) =>
            Array.isArray(suffix) ? suffix.map((path) => base + path) : base + suffix;
          NodeAssert.deepEqual(data[key], atOrigin(publicOrigin), key);
          data[key] = atOrigin("<origin>");
        }
      }
      results.push({
        status: response.status,
        type,
        ...(path === "/mcp" ? { cacheControl: response.headers.get("cache-control") } : {}),
        challenge:
          response.headers.get("www-authenticate")?.replaceAll(publicOrigin, "<origin>") ?? null,
        body: data,
      });
    }
    const authenticated =
      casesToRun.length > 0
        ? null
        : await (selected === "reviewed-rpc" ? reviewedRpcCases : authenticatedCases)({
            home,
            native,
            origin,
            pair: (...scopes) => {
              if (!native) return devCredential;
              const flags = [
                "pair",
                "--base-dir",
                home,
                ...scopes.flatMap((scope) => ["--scope", scope]),
              ];
              const output = NodeChildProcess.execFileSync(
                native ?? process.execPath,
                native ? flags : [original, ...flags],
                { cwd: root, env, encoding: "utf8", timeout: 30_000, windowsHide: true },
              );
              const token = /^Token: (.+)$/m.exec(output)?.[1]?.trim();
              NodeAssert.ok(token, "Expected a disposable pairing credential");
              return token;
            },
          });
    if (native) {
      const log = await NodeFSP.readFile(fallback, "utf8").catch((error) => {
        if (error.code !== "ENOENT") throw error;
        return "";
      });
      NodeAssert.equal(log, "", "Rust delegated a request to Node");
    }
    return authenticated ?? results;
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await closed.catch(() => {});
    await NodeFSP.rm(home, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
  }
}

const selectedCases = selected
  ? anonymousHttpCases.filter(({ name }) => name === selected)
  : anonymousHttpCases;
if (selected === "reviewed-rpc") {
  NodeTest.test("reviewed RPC behavior on the paired local servers", async (t) => {
    const [node, rust] = await Promise.all([
      capture(null, []),
      capture(NodePath.resolve(binary), []),
    ]);
    await t.test("force-stop rejects a superseded run", () => {
      NodeAssert.deepEqual(node.staleStop, {
        _tag: "Failure",
        cause: [
          {
            _tag: "Fail",
            error: {
              _tag: "OrchestrationV2ForceStopThreadError",
              threadId: "root",
              reason: "superseded",
            },
          },
        ],
      });
      NodeAssert.deepEqual(rust.staleStop, node.staleStop);
    });
    await t.test("force-stop settles background work after a completed run", () => {
      NodeAssert.deepEqual(node.backgroundRecovery, {
        result: { _tag: "Success", value: { outcome: "released", sharedWithThreadIds: [] } },
        before: [
          { kind: "command", taskId: "fixture-background-task" },
          { kind: "command", taskId: "fixture-background-command", description: "echo fixture" },
        ],
        after: [],
        workStatus: "interrupted",
        runStatus: "completed",
      });
      NodeAssert.deepEqual(rust.backgroundRecovery, node.backgroundRecovery);
    });
    await t.test("family active provider work", () => {
      const common = {
        activeRunId: "fixture-run-2",
        activeProviderThreadId: "fixture-provider-thread",
        activityRunStatus: "running",
        pendingWhileRunning: [],
      };
      NodeAssert.deepEqual(node.activeProvider, {
        ...common,
        goal: { objective: "Fixture active goal", status: "active" },
        providerInstanceHistory: ["codex"],
        pendingAfterRun: [{ kind: "command", taskId: "fixture-background-task" }],
      });
      NodeAssert.deepEqual(rust.activeProvider, node.activeProvider);
    });
    await t.test("family inherited history stops at the forked run", () => {
      const common = {
        forkedFrom: { type: "run", threadId: "root", runId: "fixture-run-1" },
        sourceItemCount: 2,
        localItemCount: 0,
      };
      NodeAssert.deepEqual(node.inheritedHistory, { ...common, visibleItemCount: 2 });
      NodeAssert.deepEqual(rust.inheritedHistory, node.inheritedHistory);
    });
  });
} else if (selected === "authenticated" || selected === "browser-oauth") {
  NodeTest.test("authenticated RPC, MCP, and browser OAuth match Node", async (t) => {
    const [expected, actual] = await Promise.all([
      capture(null, []),
      capture(NodePath.resolve(binary), []),
    ]);
    for (const [name, result] of Object.entries(expected)) {
      if ((name === "oauth") !== (selected === "browser-oauth")) continue;
      await t.test(name, () => NodeAssert.deepEqual(actual[name], result));
    }
  });
} else {
  NodeAssert.ok(selectedCases.length, "Unknown case " + selected);
  NodeTest.test("anonymous HTTP requests match the Node wire contract", async (t) => {
    const expected = await capture(null, selectedCases);
    const actual = await capture(NodePath.resolve(binary), selectedCases);
    for (const [index, { name, metadataUrls }] of selectedCases.entries()) {
      await t.test(name, () => {
        if (metadataUrls) {
          NodeAssert.equal(expected[index].status, 200);
          NodeAssert.equal(expected[index].type, "application/json");
        } else {
          NodeAssert.ok(
            expected[index].status >= 400,
            "Node accepted an anonymous protected request",
          );
        }
        if (name.startsWith("MCP tool list")) {
          NodeAssert.deepEqual(expected[index], {
            status: 401,
            type: "application/json",
            cacheControl: "no-store",
            challenge:
              'Bearer resource_metadata="<origin>/.well-known/oauth-protected-resource/mcp"',
            body: {
              error: "invalid_mcp_credential",
              message: "A valid T3 Code MCP credential is required.",
            },
          });
        }
        NodeAssert.deepEqual(actual[index], expected[index]);
      });
    }
  });
}
