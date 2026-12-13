// Records what the TypeScript Tailscale code returns, as rust/app/tests/fixtures/tailscale_parity.json,
// which the Rust port is compared against. Every `tailscale` command goes to an in-memory stand-in,
// so nothing is ever spawned.
//
// Usage: node rust/app/scripts/gen_tailscale_fixtures.mjs [--check]   (dependencies installed)
import * as NodeFS from "node:fs";
import * as NodeModule from "node:module";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

const root = NodePath.resolve(import.meta.dirname, "../../..");
const load = (file) => import(NodeURL.pathToFileURL(NodePath.join(root, file)).href);
const requireFrom = NodeModule.createRequire(NodePath.join(root, "apps/server/package.json"));
const dependency = (name) => import(NodeURL.pathToFileURL(requireFrom.resolve(name)).href);

const Effect = await dependency("effect/Effect");
const Exit = await dependency("effect/Exit");
const Cause = await dependency("effect/Cause");
const Layer = await dependency("effect/Layer");
const Sink = await dependency("effect/Sink");
const Stream = await dependency("effect/Stream");
const PlatformError = await dependency("effect/PlatformError");
const { ChildProcessSpawner } = await dependency("effect/process");
const HostProcess = await load("packages/shared/src/HostProcess.ts");
const NetService = await load("packages/shared/src/Net.ts");
const Tailscale = await load("packages/tailscale/src/tailscale.ts");
const Pair = await load("apps/server/src/cli/pair.ts");
const ManagedLimits = await load("apps/server/src/policy/managedLimits.ts");

const encoder = new TextEncoder();
const handle = ({ stdout = "", stderr = "", code = 0 }) =>
  ChildProcessSpawner.makeHandle({
    pid: ChildProcessSpawner.ProcessId(1),
    exitCode: Effect.succeed(ChildProcessSpawner.ExitCode(code)),
    isRunning: Effect.succeed(false),
    kill: () => Effect.void,
    unref: Effect.succeed(Effect.void),
    stdin: Sink.drain,
    stdout: Stream.make(encoder.encode(stdout)),
    stderr: Stream.make(encoder.encode(stderr)),
    all: Stream.empty,
    getInputFd: () => Sink.drain,
    getOutputFd: () => Stream.empty,
  });

/** Answers each command with the next reply for its first two words, and records the commands. */
const layerCli = (replies, calls) => {
  const left = Object.fromEntries(Object.entries(replies).map(([key, list]) => [key, [...list]]));
  return Layer.mergeAll(
    Layer.succeed(
      ChildProcessSpawner.ChildProcessSpawner,
      ChildProcessSpawner.make((command) => {
        calls.push(command.args.join(" "));
        const key =
          command.args[0] === "serve"
            ? command.args.includes("status")
              ? "serve status"
              : "serve"
            : command.args[0];
        const queue = left[key] ?? [];
        const reply = queue.length > 1 ? queue.shift() : (queue[0] ?? {});
        return reply.missing
          ? Effect.fail(
              PlatformError.systemError({
                _tag: "NotFound",
                module: "ChildProcess",
                method: "spawn",
              }),
            )
          : Effect.succeed(handle(reply));
      }),
    ),
    Layer.succeed(HostProcess.Platform, "linux"),
  );
};

const run = async (effect) => {
  const exit = await Effect.runPromiseExit(effect);
  if (Exit.isSuccess(exit)) return { value: exit.value ?? null };
  const error = Cause.squash(exit.cause);
  return { error: error.message, tag: error._tag };
};
const sync = async (effect) => {
  const result = await run(effect);
  return "value" in result ? result.value : { error: result.tag };
};
const each = (inputs, record) => Promise.all(inputs.map(async (input) => record(input)));

const statusInputs = [
  `{"Self":{"DNSName":"desktop.tail.ts.net.","TailscaleIPs":["100.100.100.100","fd7a:115c:a1e0::1","192.168.1.20"]}}`,
  `{"BackendState":"Running","Self":{"DNSName":" box.tail.ts.net. ","CapMap":{"https":null}}}`,
  `{"BackendState":"Stopped","Self":{"DNSName":"box.tail.ts.net","CapMap":{}}}`,
  `{"BackendState":"NeedsLogin","Self":{"DNSName":"","TailscaleIPs":null,"CapMap":[]}}`,
  `{"BackendState":null,"Self":{"DNSName":".","CapMap":"https"}}`,
  `{"Self":{"DNSName":7,"TailscaleIPs":[1,"100.64.0.1","100.128.0.1","100.127.255.255"]}}`,
  `{"Self":{"DNSName":"box..","TailscaleIPs":"100.64.0.1"}}`,
  `{}`,
  `{"Self":null}`,
  `{"Self":"box"}`,
  `[]`,
  `null`,
  `not json`,
  ``,
];
const exitNodeInputs = [
  `{}`,
  `{"ExitNodeStatus":{"Online":true},"Peer":{"a":{"ExitNode":false,"DNSName":"no.ts.net."},"b":{"ExitNode":true,"DNSName":"Exit.tail.ts.net.","HostName":"os-name"}}}`,
  `{"ExitNodeStatus":{"Online":"yes"},"Peer":{"b":{"ExitNode":true,"DNSName":"","HostName":"  os-name  "}}}`,
  `{"ExitNodeStatus":{},"Peer":{"b":{"ExitNode":"true","HostName":"x"}}}`,
  `{"ExitNodeStatus":{"Online":false}}`,
  `{"ExitNodeStatus":null}`,
  `{"ExitNodeStatus":{"Online":true},"Peer":null}`,
  `{"Peer":{"b":1}}`,
  `not json`,
];
const prefsInputs = [
  `{"RunSSH":true,"WantRunning":true}`,
  `{"RunSSH":true}`,
  `{"RunSSH":true,"WantRunning":false}`,
  `{"RunSSH":"true"}`,
  `{}`,
  `null`,
  `[]`,
  `not json`,
];
const ipv4Inputs = [
  "100.64.0.0",
  "100.127.255.255",
  "100.63.0.1",
  "100.128.0.1",
  "192.168.1.1",
  "100.64.0",
  "100.64.0.1.2",
  "100.64.0.1abc",
  " 100. 64.0.1",
  "100.64.-1.1",
  "100.64.256.1",
  "fd7a:115c:a1e0::1",
  "",
];
const baseUrlInputs = [
  { magicDnsName: "desktop.tail.ts.net" },
  { magicDnsName: "Desktop.Tail.ts.net", servePort: 443 },
  { magicDnsName: "desktop.tail.ts.net", servePort: 8443 },
  { magicDnsName: "desktop.tail.ts.net", servePort: 80 },
];

const site = (proxy) => ({ Handlers: { "/": proxy === undefined ? {} : { Proxy: proxy } } });
const proxies = [
  "http://127.0.0.1:3773",
  "http://localhost:3773",
  "http://[::1]:3773",
  "http://0.0.0.0:3773",
  "http://[::]:3773",
  "http://[::ffff:127.0.0.1]:3773",
  "http://[0:0:0:0:0:ffff:7f00:1]:3773",
  "http://127.1:3773",
  "http://box.1:3773",
  "https+insecure://127.0.0.1:3773/path",
  "https://127.0.0.1",
  "http://user:pw@127.0.0.1:03773/x?y#z",
  "127.0.0.1:3773",
  "3773",
  "unix:/run/t3.sock",
  "http://10.0.0.5:3773",
  "http://127.0.0.1:9999",
  "HTTP://LocalHost.:3773",
];
const serveStatus = JSON.stringify({
  TCP: {
    8443: { TCPForward: "127.0.0.1:3773" },
    443: { HTTPS: true },
    22: { TCPForward: "localhost:3773" },
    9000: { TCPForward: "unix:/x" },
  },
  Web: {
    "box.tail.ts.net:443": {
      Handlers: {
        "/": { Proxy: "http://127.0.0.1:3773" },
        "/other": { Proxy: "http://127.0.0.1:1" },
        "/files": { Path: "/srv" },
        "/dead": { Proxy: "3773" },
      },
    },
    "old.tail.ts.net:10000": site("http://localhost:3773"),
    "box.tail.ts.net:x": site("http://127.0.0.1:3773"),
  },
  Services: { "svc:api": { Web: { "api.tail.ts.net:443": site("3773") } } },
  Foreground: { session: { TCP: { 2222: { TCPForward: "127.0.0.1:3773" } } } },
});
const routeStatuses = [
  serveStatus,
  ...proxies.map((proxy) => JSON.stringify({ Web: { "box.tail.ts.net:443": site(proxy) } })),
  "{}",
  "null",
  "[]",
  `{"TCP":null}`,
  `{"TCP":{"443":{"TCPForward":null}}}`,
  `{"Web":{"box:443":{"Handlers":{"/":{"Proxy":1}}}}}`,
  `{"Web":{"box:443":{}}}`,
  "not json",
];
const targets = [
  { host: "127.0.0.1", port: 3773 },
  { host: "::1", port: 3773 },
  { host: "10.0.0.5", port: 3773 },
];
const routes = routeStatuses.flatMap((status) =>
  targets.map((target) => ({
    status,
    ...target,
    routes: Tailscale.parseTailscaleServeRoutesTo(status, target) ?? null,
  })),
);

const holderStatus = JSON.stringify({
  TCP: { 10001: { TCPForward: "127.0.0.1:1" } },
  Web: {
    "box.tail.ts.net:443": site("http://127.0.0.1:3773"),
    "box.tail.ts.net:8443": site("http://10.0.0.9:3773"),
    "box.tail.ts.net:8444": site("http://LOCALHOST.:5000"),
    "box.tail.ts.net:8445": site("http://[::1]:5000"),
    "box.tail.ts.net:8446": site(undefined),
    "box.tail.ts.net:8447": { Handlers: { "/sub": { Proxy: "3773" } } },
    "box.tail.ts.net:10001": site("http://127.0.0.2:4000"),
  },
  Services: { "svc:api": { Web: { "api.tail.ts.net:9443": site("3773") } } },
});
const holders = [
  ...[443, 8443, 8444, 8445, 8446, 8447, 9443, 10001, 1].map((servePort) => ({
    status: holderStatus,
    servePort,
  })),
  { status: "null", servePort: 443 },
  { status: "not json", servePort: 443 },
].map((input) => ({
  ...input,
  holders:
    Tailscale.parseTailscaleServeRootHolders(input.status, input.servePort, targets[0]) ?? null,
}));

const offArgs = [
  { servePort: 443, mount: "/" },
  { servePort: 8443 },
  { servePort: 443, mount: "/a", owner: "svc:api" },
  { servePort: 22, owner: "svc:api" },
  { servePort: 443, mount: "/", owner: "foreground" },
].map((route) => ({ route, args: Tailscale.tailscaleServeOffArgs(route) ?? null }));

const diagnostics = await each(
  [
    "error: handler does not exist",
    "Logged out. Not logged in",
    "needs login",
    "tailscale is stopped",
    "Tailscale doesn't appear to be running",
    "tailscaled: The system cannot find the file specified.",
    "failed to connect to local tailscaled; dial unix: connect: connection refused",
    "Failed to connect to local Tailscale daemon\ndial: no such file or directory",
    "failed to connect to local tailscale: permission denied",
    "Access denied: serve config denied",
    "must be root",
    "proxy error: this build doesn't support connecting to remote destinations",
    "something else tskey-secret",
    "  \n",
    "",
  ],
  async (stderr) => {
    const exit = await Effect.runPromiseExit(
      Tailscale.readTailscaleStatus.pipe(
        Effect.provide(layerCli({ status: [{ code: 1, stderr }] }, [])),
      ),
    );
    const error = Cause.squash(exit.cause);
    return { stderr, diagnostic: error.stderrDiagnostic ?? null, message: error.message };
  },
);

const commands = async (effect, replies = {}) => {
  const calls = [];
  const result = await run(effect.pipe(Effect.provide(layerCli(replies, calls))));
  return { calls, error: result.error ?? null };
};
const ensure = await each(
  [
    { input: { localPort: 3773 }, status: "{}" },
    { input: { localPort: 3773, servePort: 8443, localHost: "[::1]" }, status: "not json" },
    { input: { localPort: 3773 }, status: `{"Self":{"CapMap":{}}}` },
  ],
  async ({ input, status }) => ({
    input,
    status,
    ...(await commands(Tailscale.ensureTailscaleServe(input), { status: [{ stdout: status }] })),
  }),
);

const localTarget = [
  { port: 3773 },
  { port: 3773, host: "127.0.0.1" },
  { port: 3773, host: "0.0.0.0" },
  { port: 3773, host: "::" },
  { port: 3773, host: "::1" },
  { port: 3773, host: "100.64.0.1" },
  { port: 3773, devUrl: "http://localhost:5733/" },
  { port: 3773, devUrl: "http://127.0.0.1/" },
  { port: 3773, devUrl: "http://[::1]:5733/" },
  { port: 3773, devUrl: "http://10.0.0.5:5733/" },
  { port: 3773, devUrl: "https://dev.example.test/" },
].map((state) => {
  const target = Pair.resolveTailscaleLocalTarget(state);
  return {
    state,
    target:
      "localPort" in target
        ? { localPort: target.localPort, localHost: target.localHost ?? null }
        : { error: target.message },
  };
});

const pairMessages = {
  unavailable: new Pair.TailscaleUnavailableError({ cause: "x" }).message,
  noMagicDns: new Pair.MagicDnsNameMissingError().message,
  serveNotEnabled: new Pair.TailscaleServeNotEnabledError().message,
  otherEnvironment: new Pair.ServesOtherEnvironmentError({ servePort: 8443 }).message,
  serveFailed: new Pair.TailscaleServeFailedError({ servePort: 8443, cause: "x" }).message,
  operatorRequired: new Pair.TailscaleOperatorRequiredError({ cause: "x" }).message,
  targetRefused: new Pair.TailscaleServeTargetRefusedError({ localHost: "100.64.0.1" }).message,
  portOccupied: new Pair.ServePortOccupiedError({ servePort: 8443 }).message,
  notProxiable: new Pair.DevServerNotProxiableError({ devUrl: "https://dev.test/" }).message,
};

const forbidding = { document: { organization: "Acme", limits: { clients: ["local-browser"] } } };
const named = (routesJson) => ({ stdout: routesJson });
const rootRoute = (host, proxy = "http://127.0.0.1:3773") =>
  JSON.stringify({ Web: { [`${host}:443`]: site(proxy) } });
const self = { stdout: `{"Self":{"DNSName":"box.tail.ts.net."}}` };
const scenarios = [
  { name: "allowed", policy: { document: { organization: "Acme", limits: {} } } },
  { name: "unbindable", canListen: false },
  { name: "no routes", replies: { "serve status": [named("{}")] } },
  { name: "no cli", replies: { "serve status": [{ missing: true }] } },
  {
    name: "not running",
    replies: { "serve status": [{ code: 1, stderr: "tailscale is stopped" }] },
  },
  { name: "logged out", replies: { "serve status": [{ code: 1, stderr: "not logged in" }] } },
  { name: "unreadable", replies: { "serve status": [{ code: 1, stderr: "boom" }] } },
  { name: "bad json", replies: { "serve status": [named("nope")] } },
  {
    name: "closes ours",
    replies: {
      "serve status": [
        named(
          JSON.stringify({
            TCP: { 22: { TCPForward: "127.0.0.1:3773" } },
            Web: { "box.tail.ts.net:443": site("http://127.0.0.1:3773") },
          }),
        ),
        named("{}"),
      ],
      status: [self],
    },
  },
  {
    name: "off leaves it",
    replies: { "serve status": [named(rootRoute("box.tail.ts.net"))], status: [self] },
  },
  {
    name: "former name",
    replies: { "serve status": [named(rootRoute("old.tail.ts.net"))], status: [self] },
  },
  {
    name: "name unknown",
    replies: {
      "serve status": [named(rootRoute("box.tail.ts.net"))],
      status: [{ code: 1, stderr: "boom" }],
    },
  },
  {
    name: "ambiguous foreground and service",
    replies: {
      "serve status": [
        named(
          JSON.stringify({
            Web: { "box.tail.ts.net:443": site("http://localhost:3773") },
            Services: { "svc:api": { TCP: { 25: { TCPForward: "127.0.0.1:3773" } } } },
            Foreground: { s: { Web: { "box.tail.ts.net:8443": site("3773") } } },
          }),
        ),
      ],
      status: [self],
    },
  },
];
const close = await each(
  scenarios,
  async ({ name, policy = forbidding, canListen = true, replies = {} }) => {
    const calls = [];
    const result = await run(
      ManagedLimits.closeTailscaleServeTo(policy, targets[0]).pipe(
        Effect.provide(
          Layer.merge(
            layerCli(replies, calls),
            Layer.succeed(NetService.NetService, {
              canListenOnHost: () => Effect.succeed(canListen),
            }),
          ),
        ),
      ),
    );
    return {
      name,
      policy: policy.document,
      canListen,
      replies,
      calls,
      error: result.error ?? null,
    };
  },
);
const refusals = {
  serveFlag: (
    await run(
      ManagedLimits.checkServerReachability(forbidding, {
        authPolicy: "loopback-browser",
        host: "127.0.0.1",
        tailscaleServeEnabled: true,
      }),
    )
  ).error,
  pair: ManagedLimits.refuseRemoteClients(forbidding, "so Tailscale Serve cannot be turned on")
    .message,
};

const fixtures = {
  status: await each(statusInputs, async (input) => ({
    input,
    output: await sync(Tailscale.parseTailscaleStatus(input)),
  })),
  exitNode: await each(exitNodeInputs, async (input) => ({
    input,
    output: await sync(Tailscale.parseTailscaleExitNode(input)),
  })),
  sshEnabled: await each(prefsInputs, async (input) => ({
    input,
    output: await sync(Tailscale.parseTailscaleSshEnabled(input)),
  })),
  ipv4: ipv4Inputs.map((input) => ({ input, output: Tailscale.isTailscaleIpv4Address(input) })),
  baseUrl: baseUrlInputs.map((input) => ({
    input,
    output: Tailscale.buildTailscaleHttpsBaseUrl(input),
  })),
  routes,
  holders,
  offArgs,
  diagnostics,
  ensure,
  disable: [
    await commands(Tailscale.disableTailscaleServe({ servePort: 8443 })),
    await commands(Tailscale.disableTailscaleServeTcp(22)),
  ],
  localTarget,
  pairMessages,
  close,
  refusals,
};

const file = NodePath.join(root, "rust/app/tests/fixtures/tailscale_parity.json");
const text = `${JSON.stringify(fixtures, null, 1)}\n`;
if (process.argv.includes("--check")) {
  // By content: the commit hook reformats the file.
  if (JSON.stringify(JSON.parse(NodeFS.readFileSync(file, "utf8"))) !== JSON.stringify(fixtures)) {
    console.error(`${file} is stale`);
    process.exit(1);
  }
} else {
  NodeFS.writeFileSync(file, text);
}
