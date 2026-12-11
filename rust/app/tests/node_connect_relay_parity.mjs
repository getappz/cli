import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodeHttps from "node:https";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeEvents from "node:events";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const native = NodePath.resolve(process.argv[2]);
const supervisorOnly = process.argv.includes("--supervisor");
// Retries wait out Node's two-minute recovery cooldown, so they run only on request.
const recoveryRetry = process.argv.includes("--runtime-recovery-retry");
const recoveryOnly = recoveryRetry || process.argv.includes("--runtime-recovery");
const upgradeOnly = process.argv.includes("--managed-upgrade");
const reachabilityOnly = process.argv.includes("--reachability-only");
// Startup registration of a stored tunnel while the relay is briefly unavailable.
const registrationRetry = process.argv.includes("--startup-registration-retry");
const exerciseManaged =
  supervisorOnly ||
  recoveryOnly ||
  upgradeOnly ||
  reachabilityOnly ||
  process.argv.includes("--managed");
const node = NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
using scratch = NodeFS.mkdtempDisposableSync(NodePath.join(NodeOS.tmpdir(), "t3-relay-parity-"));
const ca = NodePath.join(scratch.path, "ca.pem");
const opensslConfig = NodePath.join(scratch.path, "openssl.cnf");
NodeFS.writeFileSync(
  opensslConfig,
  "[req]\ndistinguished_name=dn\n[dn]\n[ca_ext]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n",
);
function openssl(...args) {
  NodeChildProcess.execFileSync("openssl", args, {
    cwd: scratch.path,
    env: { ...process.env, OPENSSL_CONF: opensslConfig },
    stdio: "pipe",
    windowsHide: true,
  });
}
openssl(
  "req",
  "-x509",
  "-newkey",
  "rsa:2048",
  "-nodes",
  "-days",
  "1",
  "-subj",
  "/CN=T3 local fixture CA",
  "-extensions",
  "ca_ext",
  "-keyout",
  "ca.key",
  "-out",
  "ca.pem",
);
openssl(
  "req",
  "-new",
  "-newkey",
  "rsa:2048",
  "-nodes",
  "-subj",
  "/CN=localhost",
  "-keyout",
  "relay.key",
  "-out",
  "relay.csr",
);
NodeFS.writeFileSync(NodePath.join(scratch.path, "relay.ext"), "subjectAltName=IP:127.0.0.1\n");
openssl(
  "x509",
  "-req",
  "-in",
  "relay.csr",
  "-CA",
  "ca.pem",
  "-CAkey",
  "ca.key",
  "-CAcreateserial",
  "-days",
  "1",
  "-extfile",
  "relay.ext",
  "-out",
  "relay.pem",
);

const connectorPath = NodePath.join(
  scratch.path,
  process.execPath.endsWith(".exe") ? "cloudflared.exe" : "cloudflared",
);
if (exerciseManaged) {
  const fixture = NodePath.join(scratch.path, "cloudflared.rs");
  NodeFS.writeFileSync(
    fixture,
    `
fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let upgrade = std::env::var_os("CONNECT_FIXTURE_UPGRADE").map(std::path::PathBuf::from);
    let old = std::env::current_exe().unwrap().components().any(|part| part.as_os_str() == "2026.10.3");
    if args == ["version"] {
        if let Some(root) = &upgrade {
            if !old && std::fs::OpenOptions::new().write(true).create_new(true)
                .open(root.join("pin-probed")).is_ok()
            {
                return;
            }
        }
        println!("cloudflared version {}", if old { "2026.10.3" } else { "2026.10.4" });
        return;
    }
    assert_eq!(args.first().map(String::as_str), Some("tunnel"));
    assert_eq!(args.last().map(String::as_str), Some("run"));
    let token = std::env::var("TUNNEL_TOKEN").unwrap();
    assert!(["fixture-connector-token", "fixture-replacement-token"].contains(&token.as_str()));
    assert_eq!(std::env::var("TUNNEL_POST_QUANTUM").unwrap(), "true");
    let metrics = std::env::var("CONNECT_FIXTURE_METRICS").unwrap();
    eprintln!("INF Starting metrics server on {metrics}/metrics");
    let marker = std::env::var_os("CONNECT_FIXTURE_MARKER").unwrap();
    if let Some(root) = &upgrade && !old {
        while !std::path::Path::new(&marker).exists() {
            if root.join("stop-connectors").exists() { return; }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    if let Some(journal) = std::env::var_os("CONNECT_FIXTURE_JOURNAL") {
        use std::io::Write;
        let mut journal = std::fs::OpenOptions::new().create(true).append(true).open(journal).unwrap();
        writeln!(journal, "{}", std::process::id()).unwrap();
    }
    if let Some(root) = &upgrade && !old {
        while !root.join("register-candidate").exists() {
            if root.join("stop-connectors").exists() { return; }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    let folder = std::path::Path::new(&marker).parent().unwrap();
    if token == "fixture-connector-token" && folder.join("invalidate-token").exists() { return; }
    eprintln!("INF Registered tunnel connection protocol=quic");
    std::fs::write(&marker, std::process::id().to_string()).unwrap();
    if token == "fixture-replacement-token" {
        std::fs::write(folder.join("replacement-active"), std::process::id().to_string()).unwrap();
    }
    while std::path::Path::new(&marker).exists() {
        if folder.join("stop-recovery-fixture").exists() { return; }
        if token == "fixture-connector-token" && folder.join("reject-registration").exists() {
            if std::fs::remove_file(folder.join("reject-registration")).is_ok() {
                for _ in 0..4 {
                    eprintln!(r#"ERR Register tunnel error from server side error="Unauthorized: Invalid tunnel secret""#);
                }
            }
        }
        if upgrade.as_ref().is_some_and(|root| root.join("stop-connectors").exists()) { return; }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
`,
  );
  NodeChildProcess.execFileSync("rustc", ["--edition", "2024", fixture, "-o", connectorPath], {
    windowsHide: true,
  });
}
const tunnelConfig = {
  providerKind: "cloudflare_tunnel",
  connectorToken: "fixture-connector-token",
  tunnelId: "fixture-tunnel",
};
const replacementTunnel = { ...tunnelConfig, connectorToken: "fixture-replacement-token" };
let onRuntimeRecovery;
let failRecoveries = 0;
let failRegistrations = 0;
// How the relay fails those registrations: "unavailable" (503), "unreachable" or "revoked" (401).
let registrationFailure = "unavailable";
let recoveryAttempts = [];
let onProvision;
let managed = false;
let recoverStoredTunnel = false;
let recovered = false;
let storedLink;
const relayKeys = NodeCrypto.generateKeyPairSync("ed25519");
const relayPublicKey = relayKeys.publicKey.export({ type: "spki", format: "pem" });
const encode = (value) => Buffer.from(JSON.stringify(value)).toString("base64url");
function jwt(typ, claims) {
  const input = `${encode({ alg: "EdDSA", typ })}.${encode(claims)}`;
  return `${input}.${NodeCrypto.sign(null, Buffer.from(input), relayKeys.privateKey).toString("base64url")}`;
}
function claims(proof, typ, publicKey) {
  const [header, payload, signature] = proof.split(".");
  NodeAssert.default.deepEqual(JSON.parse(Buffer.from(header, "base64url")), { alg: "EdDSA", typ });
  const value = JSON.parse(Buffer.from(payload, "base64url"));
  NodeAssert.default.ok(
    NodeCrypto.verify(
      null,
      Buffer.from(`${header}.${payload}`),
      publicKey ?? value.environmentPublicKey,
      Buffer.from(signature, "base64url"),
    ),
  );
  return value;
}
const user = "user_mock_connect";
const requests = [];
let provisioned;
let failure;
let challenge;
let probeStatus = 200;
let readinessStatus = 200;
let readinessChecks = 0;
const activities = [];
const metrics = NodeHttp.createServer((request, response) => {
  response.setHeader("content-type", "application/json");
  if (request.url === "/ready") {
    readinessChecks += 1;
    response
      .writeHead(readinessStatus)
      .end(JSON.stringify({ readyConnections: Number(readinessStatus === 200) }));
  } else if (request.url === "/config") {
    response.end(JSON.stringify({ config: { ingress: [{ hostname: new URL(relayUrl).host }] } }));
  } else {
    response.writeHead(404).end();
  }
});
const relay = NodeHttps.createServer(
  {
    cert: NodeFS.readFileSync(NodePath.join(scratch.path, "relay.pem")),
    key: NodeFS.readFileSync(NodePath.join(scratch.path, "relay.key")),
  },
  async (request, response) => {
    try {
      if (request.url === "/.well-known/t3/environment") {
        response.writeHead(probeStatus).end(probeStatus === 530 ? "error code: 1033" : "{}");
        return;
      }
      if (request.method === "DELETE") {
        NodeAssert.default.ok(managed);
        NodeAssert.default.equal(request.headers.authorization, "Bearer fixture-oauth");
        const unlink = `/v1/client/environment-links/${provisioned.environmentId}`;
        NodeAssert.default.equal(
          request.url,
          (supervisorOnly || recoveryOnly) && request.url === unlink ? unlink : `${unlink}/tunnel`,
        );
        requests.push(request.url === unlink ? "unlink" : "release");
        response.setHeader("content-type", "application/json");
        response.end(JSON.stringify({ ok: true }));
        return;
      }
      const body = [];
      for await (const chunk of request) body.push(chunk);
      const payload = JSON.parse(Buffer.concat(body));
      if (request.url?.endsWith("/agent-activity")) {
        NodeAssert.default.equal(request.method, "POST");
        NodeAssert.default.equal(request.headers.authorization, "Bearer fixture-relay-credential");
        NodeAssert.default.equal(
          request.url,
          `/v1/environments/${provisioned.environmentId}/threads/activity-thread/agent-activity`,
        );
        const signed = claims(
          payload.proof,
          "t3-env-activity+jwt",
          provisioned.environmentPublicKey,
        );
        NodeAssert.default.equal(signed.aud, relayUrl);
        NodeAssert.default.equal(signed.iss, `t3-env:${provisioned.environmentId}`);
        NodeAssert.default.equal(signed.sub, provisioned.environmentId);
        NodeAssert.default.equal(signed.environmentId, provisioned.environmentId);
        NodeAssert.default.equal(signed.threadId, "activity-thread");
        NodeAssert.default.equal(signed.exp - signed.iat, 300);
        NodeAssert.default.deepEqual(signed.state, payload.state);
        activities.push(payload.state);
        response.setHeader("content-type", "application/json");
        response.end(JSON.stringify({ ok: true, deliveries: [] }));
        return;
      }
      if (request.url?.includes("/tunnel")) {
        NodeAssert.default.equal(request.method, "POST");
        NodeAssert.default.equal(request.headers.authorization, "Bearer fixture-relay-credential");
        const root = `/v1/environments/${provisioned.environmentId}/tunnel`;
        const registering = request.url === `${root}/recovery`;
        NodeAssert.default.equal(request.url, registering ? `${root}/recovery` : root);
        const signed = claims(
          payload.proof,
          "t3-env-managed-tunnel-recovery+jwt",
          provisioned.environmentPublicKey,
        );
        NodeAssert.default.equal(signed.action, registering ? "register" : "recover");
        NodeAssert.default.equal(signed.aud, relayUrl);
        NodeAssert.default.equal(signed.cloudUserId, user);
        NodeAssert.default.equal(signed.environmentId, provisioned.environmentId);
        NodeAssert.default.deepEqual(signed.origin, payload.origin);
        NodeAssert.default.equal(payload.cloudUserId, user);
        if (registering) {
          NodeAssert.default.equal(signed.tunnelId, tunnelConfig.tunnelId);
          NodeAssert.default.equal(payload.tunnelId, tunnelConfig.tunnelId);
        }
        requests.push(registering ? "register" : "recover");
        if (registering && failRegistrations > 0) {
          failRegistrations -= 1;
          if (registrationFailure === "unreachable") {
            request.socket.destroy();
            return;
          }
          if (registrationFailure === "revoked") {
            provisioned = { ...provisioned, origin: payload.origin };
            response.writeHead(401, { "content-type": "application/json", "retry-after": "1" });
            response.end(JSON.stringify({ _tag: "RelayUnauthorizedError" }));
            return;
          }
          response.writeHead(503, { "content-type": "application/json", "retry-after": "1" });
          response.end("{}");
          return;
        }
        if (!registering && failRecoveries > 0) {
          failRecoveries -= 1;
          recoveryAttempts.push(Date.now());
          response.writeHead(503, { "content-type": "application/json", "retry-after": "1" });
          response.end("{}");
          return;
        }
        if (!registering) recoveryAttempts.push(Date.now());
        provisioned = { ...provisioned, origin: payload.origin };
        recovered = !registering;
        if (recoveryOnly && recovered) await onRuntimeRecovery?.();
        response.setHeader("content-type", "application/json");
        response.end(
          JSON.stringify(
            registering
              ? { status: recoverStoredTunnel ? "recovery_required" : "ready" }
              : {
                  endpoint: provisioned.endpoint,
                  endpointRuntime: recoveryOnly ? replacementTunnel : tunnelConfig,
                },
          ),
        );
        return;
      }
      NodeAssert.default.equal(request.method, "POST");
      NodeAssert.default.equal(request.headers.authorization, "Bearer fixture-oauth");
      NodeAssert.default.equal(payload.managedTunnelsEnabled, managed);
      NodeAssert.default.equal(payload.notificationsEnabled, true);
      NodeAssert.default.equal(payload.liveActivitiesEnabled, true);
      requests.push(request.url);
      if (request.url === "/v1/client/environment-link-challenges") {
        challenge = jwt("fixture-challenge+jwt", { iat: Math.floor(Date.now() / 1_000) });
        response.setHeader("content-type", "application/json");
        response.end(
          JSON.stringify({ challenge, expiresAt: new Date(Date.now() + 60_000).toISOString() }),
        );
      } else {
        NodeAssert.default.equal(request.url, "/v1/client/environment-links");
        provisioned = claims(payload.proof, "t3-env-link+jwt");
        NodeAssert.default.equal(provisioned.challenge, challenge);
        NodeAssert.default.equal(provisioned.aud, relayUrl);
        NodeAssert.default.equal(provisioned.iss, `t3-env:${provisioned.environmentId}`);
        NodeAssert.default.equal(provisioned.sub, provisioned.environmentId);
        NodeAssert.default.equal(provisioned.exp - provisioned.iat, 300);
        NodeAssert.default.equal(provisioned.descriptor.environmentId, provisioned.environmentId);
        NodeAssert.default.equal(
          provisioned.endpoint.providerKind,
          managed ? "cloudflare_tunnel" : "manual",
        );
        NodeAssert.default.equal(provisioned.origin.localHttpHost, "127.0.0.1");
        onProvision?.();
        response.setHeader("content-type", "application/json");
        response.end(
          JSON.stringify({
            ok: true,
            environmentId: provisioned.environmentId,
            cloudUserId: user,
            endpoint: provisioned.endpoint,
            endpointRuntime: managed ? tunnelConfig : null,
            relayIssuer: relayUrl,
            environmentCredential: "fixture-relay-credential",
            cloudMintPublicKey: relayPublicKey,
          }),
        );
      }
    } catch (error) {
      failure = error;
      response.writeHead(500).end();
    }
  },
);
relay.listen(0, "127.0.0.1");
await NodeEvents.once(relay, "listening");
const relayUrl = `https://127.0.0.1:${relay.address().port}`;

async function run(program, prefix, name, useManaged = false, recover = false, approval = false) {
  managed = useManaged;
  requests.length = 0;
  recoverStoredTunnel = recover;
  recovered = false;
  provisioned = recover ? storedLink : undefined;
  failure = undefined;
  const portProbe = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(portProbe, "listening");
  const port = portProbe.address().port;
  await new Promise((resolve) => portProbe.close(resolve));
  const home = NodePath.join(scratch.path, name);
  const secrets = NodePath.join(home, "userdata", "secrets");
  NodeFS.mkdirSync(secrets, { recursive: true });
  if (approval) {
    NodeFS.writeFileSync(
      NodePath.join(home, "userdata", "settings.json"),
      JSON.stringify({ requireConnectDeviceApproval: true }),
    );
  }
  NodeFS.writeFileSync(
    NodePath.join(secrets, "cloud-cli-desired-link.bin"),
    managed ? "managed" : "publish_only",
  );
  NodeFS.writeFileSync(
    NodePath.join(secrets, "cloud-cli-oauth-token.bin"),
    JSON.stringify({
      accessToken: "fixture-oauth",
      refreshToken: "unused",
      expiresAtEpochMs: Date.now() + 3_600_000,
    }),
  );
  if (recover) {
    NodeFS.writeFileSync(
      NodePath.join(secrets, "cloud-endpoint-runtime-config.bin"),
      JSON.stringify(tunnelConfig),
    );
  }
  const env = {
    ...process.env,
    T3CODE_HOME: home,
    T3CODE_TELEMETRY_ENABLED: "false",
    T3CODE_HOST_ID: "connect-relay-parity",
    T3CODE_DEV_AUTH_TOKEN: "fixture-environment-bootstrap-token-v1",
    T3CODE_RELAY_URL: relayUrl,
    T3CODE_CLERK_PUBLISHABLE_KEY: `pk_test_${Buffer.from("clerk.example.invalid$").toString("base64")}`,
    T3CODE_CLERK_CLI_OAUTH_CLIENT_ID: "fixture",
    NODE_EXTRA_CA_CERTS: ca,
    SSL_CERT_FILE: ca,
    NO_PROXY: "127.0.0.1",
  };
  for (const variable of Object.keys(env)) {
    if (/^(?:T3CODE_RUST_|RUST_ANYTHING_|T3CODE_LAUNCHER_PID$)/i.test(variable))
      delete env[variable];
  }
  const marker = NodePath.join(home, "mock-connector.pid");
  const journal = NodePath.join(home, "mock-connector-journal");
  if (supervisorOnly) NodeFS.rmSync(journal, { force: true });
  const launcher =
    managed && !name.startsWith("node")
      ? NodeChildProcess.spawn(process.execPath, ["-e", "process.stdin.resume()"], {
          windowsHide: true,
        })
      : undefined;
  const launcherExited = launcher ? NodeEvents.once(launcher, "exit") : undefined;
  if (managed) {
    if (launcher) env.T3CODE_LAUNCHER_PID = String(launcher.pid);
    const executable = recoveryOnly
      ? NodePath.join(home, NodePath.basename(connectorPath))
      : connectorPath;
    if (recoveryOnly) {
      NodeFS.copyFileSync(connectorPath, executable);
      if (name.endsWith("-spawn")) {
        onProvision = () => NodeFS.rmSync(executable);
        onRuntimeRecovery = () => NodeFS.copyFileSync(connectorPath, executable);
      }
    }
    env.T3CODE_CLOUDFLARED_PATH = executable;
    env.CONNECT_FIXTURE_MARKER = marker;
    if (supervisorOnly || recoveryOnly || upgradeOnly) env.CONNECT_FIXTURE_JOURNAL = journal;
    env.CONNECT_FIXTURE_METRICS = `127.0.0.1:${metrics.address().port}`;
    env.TUNNEL_POST_QUANTUM = "";
    if (upgradeOnly) {
      for (const variable of Object.keys(env)) {
        if (/^(PATH|T3CODE_CLOUDFLARED_PATH)$/i.test(variable)) delete env[variable];
      }
      env.PATH = home;
      env.CONNECT_FIXTURE_UPGRADE = home;
      // oxlint-disable-next-line t3code/no-global-process-runtime -- This standalone fixture runs without an Effect runtime.
      const releaseDirectory = `${NodeOS.platform()}-${NodeOS.arch()}`;
      for (const version of ["2026.10.3", "2026.10.4"]) {
        const install = NodePath.join(home, "tools", "cloudflared", version, releaseDirectory);
        NodeFS.mkdirSync(install, { recursive: true });
        NodeFS.copyFileSync(
          connectorPath,
          NodePath.join(install, NodePath.basename(connectorPath)),
        );
      }
    }
  }
  const child = NodeChildProcess.spawn(
    program,
    [
      ...prefix,
      "serve",
      "--port",
      String(port),
      "--host",
      "127.0.0.1",
      "--base-dir",
      home,
      "--dev-url",
      "http://127.0.0.1:1",
      "--no-browser",
    ],
    {
      cwd: NodeURL.fileURLToPath(new URL("../../../", import.meta.url)),
      env,
      windowsHide: true,
    },
  );
  const exited = NodeEvents.once(child, "exit");
  let output = "";
  for (const stream of [child.stdout, child.stderr])
    stream.on("data", (data) => {
      output += data;
    });
  try {
    const deadline = Date.now() + 150_000;
    let listeningAt;
    while (true) {
      if (failure) throw failure;
      if (child.exitCode !== null || child.signalCode !== null) throw new Error(output);
      if (
        provisioned &&
        readFileIfReady(NodePath.join(secrets, "cloud-linked-user-id.bin")) === user &&
        readFileIfReady(NodePath.join(secrets, "cloud-mint-ed25519-public-key.bin"))?.trim() ===
          relayPublicKey.trim() &&
        (!managed ||
          name.endsWith("-spawn") ||
          registrationFailure === "revoked" ||
          readFileIfReady(marker)) &&
        (!recover ||
          recovered ||
          (registrationFailure === "revoked" &&
            readFileIfReady(NodePath.join(secrets, "cloud-link-revoked.bin")) !== undefined))
      )
        break;
      if (output.includes("Appz Studio listening at") && name.startsWith("rust"))
        listeningAt ??= Date.now();
      if (Date.now() >= deadline || (listeningAt && Date.now() - listeningAt > 15_000))
        throw new Error(`${name} did not install the relay link: ${output}`);
      await NodeTimersPromises.setTimeout(100);
    }
    NodeAssert.default.equal(provisioned.origin.localHttpPort, port);
    if (recoveryOnly) {
      const scenario = name.split("-").at(-1);
      const original = Number(readFileIfReady(marker));
      const configPath = NodePath.join(secrets, "cloud-endpoint-runtime-config.bin");
      const readConfig = () => JSON.parse(readFileIfReady(configPath) ?? "null");
      let allowRecovery;
      try {
        if (scenario === "logout" || scenario === "shutdown") {
          onRuntimeRecovery = () =>
            new Promise((resolve) => {
              allowRecovery = resolve;
            });
        }
        recoveryAttempts = [];
        failRecoveries = scenario === "retry" ? 1 : 0;
        if (scenario === "reject") {
          NodeFS.writeFileSync(NodePath.join(home, "reject-registration"), "");
        } else if (scenario !== "spawn") {
          NodeFS.writeFileSync(NodePath.join(home, "invalidate-token"), "");
          NodeFS.rmSync(marker);
        }
        try {
          await waitFor(
            () => requests.includes("recover") || failure,
            12_000,
            name + " did not request signed recovery",
          );
        } catch (error) {
          const log = readFileIfReady(
            NodePath.join(home, "userdata", "logs", "relay-client.ndjson"),
          );
          throw new Error([error.message, output, log?.slice(-6_000)].filter(Boolean).join("\n"), {
            cause: error,
          });
        }
        if (failure) throw failure;
        if (scenario === "logout") {
          const logout = NodeChildProcess.spawn(
            program,
            ["connect", "logout", "--base-dir", home],
            {
              env,
              windowsHide: true,
            },
          );
          NodeAssert.default.deepEqual(await NodeEvents.once(logout, "close"), [0, null]);
        } else if (scenario === "shutdown") {
          launcher.stdin.end();
          await exited;
          NodeAssert.default.equal(child.exitCode, 0, output);
        }
        if (allowRecovery) {
          const starts = connectorStarts(journal);
          allowRecovery();
          await waitFor(
            () => starts.every((pid) => !pidAlive(pid)),
            5_000,
            "connector survived cancellation",
          );
          await NodeTimersPromises.setTimeout(1_250);
          NodeAssert.default.equal(readConfig(), null);
          NodeAssert.default.deepEqual(connectorStarts(journal), starts);
          NodeAssert.default.equal(requests.at(-1), scenario === "logout" ? "unlink" : "release");
        } else {
          await waitFor(
            () =>
              readFileIfReady(NodePath.join(home, "replacement-active")) &&
              readConfig()?.connectorToken === replacementTunnel.connectorToken,
            scenario === "retry" ? 150_000 : 12_000,
            "recovered connector token was never activated",
          );
          if (original) {
            await waitFor(
              () => !pidAlive(original),
              5_000,
              "superseded connector is still running",
            );
          }
          if (scenario === "spawn")
            NodeAssert.default.match(output, /could not start cloudflared/u);
          if (launcher) {
            launcher.stdin.end();
            await exited;
            NodeAssert.default.equal(child.exitCode, 0, output);
            NodeAssert.default.equal(requests.at(-1), "release");
          }
        }
        if (failure) throw failure;
        if (scenario === "retry") {
          NodeAssert.default.equal(recoveryAttempts.length, 2, String(requests));
          const wait = recoveryAttempts[1] - recoveryAttempts[0];
          NodeAssert.default.ok(wait >= 119_000 && wait <= 140_000, `retried after ${wait} ms`);
          console.log(`${name} retried the unavailable relay after ${wait} ms`);
        }
        NodeAssert.default.equal(
          requests.filter((request) => request === "recover").length,
          scenario === "retry" ? 2 : 1,
        );
        return;
      } finally {
        allowRecovery?.();
        onRuntimeRecovery = undefined;
        onProvision = undefined;
      }
    }
    const call = (route, proof) =>
      fetch(`http://127.0.0.1:${port}/api/t3-connect/${route}`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ proof }),
        signal: AbortSignal.timeout(10_000),
      });
    const environmentId = provisioned.environmentId;
    function proof(typ, scope, extra = {}) {
      const iat = Math.floor(Date.now() / 1_000);
      return jwt(typ, {
        iss: relayUrl,
        sub: user,
        aud: `t3-env:${environmentId}`,
        iat,
        exp: iat + 60,
        jti: NodeCrypto.randomUUID(),
        nonce: NodeCrypto.randomUUID(),
        environmentId,
        scope: [scope],
        ...extra,
      });
    }
    const health = proof("t3-cloud-health+jwt", "environment:status");
    const healthRes = await call("health", health);
    NodeAssert.default.equal(healthRes.status, 200, await healthRes.clone().text());
    const online = await healthRes.json();
    const signedHealth = claims(
      online.proof,
      "t3-env-health+jwt",
      provisioned.environmentPublicKey,
    );
    NodeAssert.default.equal(
      signedHealth.requestNonce,
      claims(health, "t3-cloud-health+jwt", relayPublicKey).nonce,
    );
    NodeAssert.default.deepEqual(signedHealth.descriptor, online.descriptor);
    NodeAssert.default.equal(signedHealth.iss, `t3-env:${environmentId}`);
    NodeAssert.default.equal(signedHealth.aud, relayUrl);
    NodeAssert.default.equal(signedHealth.status, "online");
    NodeAssert.default.equal(signedHealth.checkedAt, online.checkedAt);
    const replay = await call("health", health);
    const foreignUser = await call(
      "health",
      proof("t3-cloud-health+jwt", "environment:status", { sub: "wrong-user" }),
    );
    const { publicKey, privateKey } = NodeCrypto.generateKeyPairSync("ec", { namedCurve: "P-256" });
    const { crv, kty, x, y } = publicKey.export({ format: "jwk" });
    const jwk = { crv, kty, x, y };
    const key = NodeCrypto.createHash("sha256").update(JSON.stringify(jwk)).digest("base64url");
    const mint = proof("t3-cloud-mint+jwt", "environment:connect", {
      clientProofKeyThumbprint: key,
      cnf: { jkt: key },
    });
    const mintRes = await call("mint-credential", mint);
    NodeAssert.default.equal(mintRes.status, 200, await mintRes.clone().text());
    const minted = await mintRes.json();
    const signedMint = claims(minted.proof, "t3-env-mint+jwt", provisioned.environmentPublicKey);
    NodeAssert.default.equal(signedMint.credential, minted.credential);
    NodeAssert.default.equal(signedMint.clientProofKeyThumbprint, key);
    NodeAssert.default.equal(
      signedMint.requestNonce,
      claims(mint, "t3-cloud-mint+jwt", relayPublicKey).nonce,
    );
    NodeAssert.default.equal(signedMint.exp, Math.floor(Date.parse(minted.expiresAt) / 1_000));
    const wrongKey = await call(
      "mint-credential",
      proof("t3-cloud-mint+jwt", "environment:connect", {
        clientProofKeyThumbprint: key,
        cnf: { jkt: "wrong-key" },
      }),
    );
    const replayMint = await call("mint-credential", mint);
    const redemption = await redeemMinted({
      program,
      prefix,
      env,
      name,
      approval,
      home,
      port,
      jwk,
      privateKey,
      key,
      credential: minted.credential,
      mint: async () => {
        const response = await call(
          "mint-credential",
          proof("t3-cloud-mint+jwt", "environment:connect", {
            clientProofKeyThumbprint: key,
            cnf: { jkt: key },
          }),
        );
        NodeAssert.default.equal(response.status, 200);
        return (await response.json()).credential;
      },
    });
    if (upgradeOnly) {
      try {
        await waitFor(
          () => connectorStarts(journal).length === 2,
          10_000,
          "older managed connector ran without starting the pinned candidate",
        );
        const [old, candidate] = connectorStarts(journal);
        NodeAssert.default.ok(pidAlive(old), "old connector exited before replacement registered");
        NodeAssert.default.ok(pidAlive(candidate));
        NodeFS.writeFileSync(NodePath.join(home, "register-candidate"), "");
        await waitFor(
          () => !pidAlive(old),
          10_000,
          "old connector survived replacement registration",
        );
        NodeAssert.default.ok(pidAlive(candidate));
        launcher.stdin.end();
        await exited;
        NodeAssert.default.equal(child.exitCode, 0, output);
        await waitFor(() => !pidAlive(candidate), 2_000, "pinned connector survived shutdown");
        NodeAssert.default.equal(requests.at(-1), "release");
        NodeAssert.default.deepEqual(connectorStarts(journal), [old, candidate]);
        return;
      } finally {
        NodeFS.writeFileSync(NodePath.join(home, "register-candidate"), "");
      }
    }
    if (supervisorOnly) {
      await checkSupervisor(
        marker,
        journal,
        async () => {
          if (!recover) {
            storedLink = provisioned;
            launcher.stdin.end();
            await exited;
            NodeAssert.default.equal(child.exitCode, 0, output);
            NodeAssert.default.equal(requests.at(-1), "release");
          } else {
            const logout = NodeChildProcess.spawn(
              program,
              ["connect", "logout", "--base-dir", home],
              {
                env,
                windowsHide: true,
              },
            );
            const [code] = await NodeEvents.once(logout, "close");
            NodeAssert.default.equal(code, 0);
            NodeAssert.default.equal(requests.at(-1), "unlink");
          }
        },
        recover,
      );
      if (failure) throw failure;
      return;
    }
    const reachability =
      managed && !recover ? await checkReachability(program, prefix, env, home) : undefined;
    if (managed && !recover && !reachabilityOnly && !name.startsWith("node")) {
      await checkActivity(home, secrets, environmentId, port);
    }
    if (launcher) {
      storedLink = provisioned;
      launcher.stdin.end();
      await exited;
      NodeAssert.default.equal(child.exitCode, 0, output);
      if (failure) throw failure;
      // A revoked link has no tunnel to release.
      if (registrationFailure !== "revoked") {
        NodeAssert.default.equal(requests.at(-1), "release");
        NodeAssert.default.equal(
          readFileIfReady(NodePath.join(secrets, "cloud-endpoint-runtime-config.bin")),
          undefined,
        );
      }
    }
    return {
      requests: [...requests],
      scopes: provisioned.scopes,
      health: healthRes.status,
      replay: replay.status,
      foreignUser: foreignUser.status,
      mint: mintRes.status,
      wrongKey: wrongKey.status,
      replayMint: replayMint.status,
      redemption,
      reachability,
    };
  } finally {
    if (upgradeOnly) NodeFS.writeFileSync(NodePath.join(home, "stop-connectors"), "");
    if (launcher && launcher.exitCode === null && launcher.signalCode === null) launcher.kill();
    await launcherExited;
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await exited;
    if (recoveryOnly) NodeFS.writeFileSync(NodePath.join(home, "stop-recovery-fixture"), "");
    const connectorPid = Number(readFileIfReady(marker));
    NodeFS.rmSync(marker, { force: true });
    const owned =
      upgradeOnly || supervisorOnly || recoveryOnly ? connectorStarts(journal) : [connectorPid];
    await waitFor(
      () => owned.every((pid) => !(pid > 0 && pidAlive(pid))),
      5_000,
      "a fixture connector survived cleanup",
    );
  }
}

function connectorStarts(journal) {
  return (readFileIfReady(journal) ?? "").trim().split(/\s+/).filter(Boolean).map(Number);
}

function pidAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    if (error.code !== "ESRCH") throw error;
    return false;
  }
}

async function waitFor(condition, timeout, message) {
  const deadline = Date.now() + timeout;
  while (!condition()) {
    NodeAssert.default.ok(Date.now() < deadline, message);
    await NodeTimersPromises.setTimeout(50);
  }
}

async function checkSupervisor(marker, journal, stop, logout) {
  const starts = () => connectorStarts(journal);
  const restart = async (minimumDelay) => {
    const previous = starts();
    const began = Date.now();
    NodeFS.rmSync(marker);
    await waitFor(
      () => starts().length > previous.length && readFileIfReady(marker),
      8_000,
      "cloudflared exited without a replacement",
    );
    NodeAssert.default.ok(
      Date.now() - began >= minimumDelay,
      "cloudflared restarted without backoff",
    );
    NodeAssert.default.ok(!pidAlive(previous.at(-1)), "previous cloudflared is still alive");
  };
  await restart(0);
  await restart(950);
  await restart(1_950);
  if (logout) {
    const previous = starts();
    NodeFS.rmSync(marker);
    await waitFor(() => !pidAlive(previous.at(-1)), 2_000, "cloudflared did not exit");
    await stop();
    await NodeTimersPromises.setTimeout(4_500);
    NodeAssert.default.deepEqual(starts(), previous, "cloudflared restarted after logout");
    return;
  }
  const previous = starts();
  const before = readinessChecks;
  readinessStatus = 503;
  try {
    await waitFor(
      () => starts().length > previous.length,
      200_000,
      "unready cloudflared was never replaced",
    );
    NodeAssert.default.equal(readinessChecks - before, 6);
    NodeAssert.default.ok(!pidAlive(previous.at(-1)), "unready cloudflared is still alive");
  } finally {
    readinessStatus = 200;
  }
  const active = starts();
  await stop();
  await waitFor(() => !pidAlive(active.at(-1)), 2_000, "cloudflared survived server shutdown");
  NodeAssert.default.deepEqual(starts(), active, "cloudflared restarted during shutdown");
  NodeAssert.default.equal(new Set(active).size, active.length);
}

async function checkActivity(home, secrets, environmentId, port) {
  using db = new NodeSqlite.DatabaseSync(NodePath.join(home, "userdata", "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout = 5000");
  const at = new Date().toISOString();
  db.prepare(
    `INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at)
     VALUES ('activity-project','Fixture project',?,'[]',?,?)`,
  ).run(home, at, at);
  db.prepare(
    `INSERT INTO orchestration_v2_projection_threads
       (thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,payload_json)
     VALUES ('activity-thread','activity-project','Fixture task','codex','full-access','default',?,?,?)`,
  ).run(at, at, JSON.stringify({ modelSelection: { model: "fixture-model" } }));
  db.prepare(
    `INSERT INTO orchestration_v2_projection_runs
       (run_id,thread_id,ordinal,provider,status,requested_at,payload_json)
     VALUES ('activity-run','activity-thread',1,'codex','running',?,'{}')`,
  ).run(at);
  const preference = NodePath.join(secrets, "cloud-publish-agent-activity.bin");
  const publishing = async () => {
    const response = await fetch(`http://127.0.0.1:${port}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(10_000),
    });
    return (await response.json()).capabilities.agentActivityPublishing;
  };
  NodeAssert.default.deepEqual(activities, []);
  NodeAssert.default.equal(await publishing(), false);
  NodeFS.writeFileSync(preference, "true");
  async function next(count) {
    const deadline = Date.now() + 30_000;
    while (activities.length < count) {
      if (failure) throw failure;
      NodeAssert.default.ok(Date.now() < deadline, "No signed agent activity arrived");
      await NodeTimersPromises.setTimeout(100);
    }
    NodeAssert.default.equal(activities.length, count);
    return activities[count - 1];
  }
  try {
    NodeAssert.default.equal(await publishing(), true);
    NodeAssert.default.deepEqual(await next(1), {
      environmentId,
      threadId: "activity-thread",
      projectTitle: "Fixture project",
      threadTitle: "Fixture task",
      phase: "running",
      headline: "Agent is working",
      modelTitle: "fixture-model",
      updatedAt: at,
      deepLink: `/threads/${environmentId}/activity-thread`,
    });
    const childAt = new Date().toISOString();
    db.prepare(
      `INSERT INTO orchestration_v2_projection_threads
        (thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,payload_json)
       VALUES ('activity-child','activity-project','Private child title','codex','full-access','default',?,?,?)`,
    ).run(
      childAt,
      childAt,
      JSON.stringify({
        creationSource: "mcp",
        lineage: { relationshipToParent: "subagent", parentThreadId: "activity-thread" },
        modelSelection: { model: "private-child-model" },
      }),
    );
    db.prepare(
      `INSERT INTO orchestration_v2_projection_runs
        (run_id,thread_id,ordinal,provider,status,requested_at,payload_json)
       VALUES ('activity-child-run','activity-child',1,'codex','waiting',?,'{}')`,
    ).run(childAt);
    const addApproval = db.prepare(
      `INSERT INTO orchestration_v2_projection_runtime_requests
        (runtime_request_id,thread_id,node_id,kind,status,created_at,payload_json)
       VALUES (?,'activity-child','fixture-node','command_approval','pending',?,'{}')`,
    );
    addApproval.run("private-request-1", childAt);
    const firstWait = await next(2);
    NodeAssert.default.equal(firstWait.phase, "waiting_for_approval");
    NodeAssert.default.equal(firstWait.threadTitle, "Fixture task");
    NodeAssert.default.equal(firstWait.updatedAt, childAt);
    NodeAssert.default.doesNotMatch(JSON.stringify(firstWait), /private/i);
    const newer = new Date().toISOString();
    db.exec("BEGIN");
    db.exec(
      "DELETE FROM orchestration_v2_projection_runtime_requests WHERE thread_id='activity-child'",
    );
    addApproval.run("private-request-2", newer);
    db.prepare(
      "UPDATE orchestration_v2_projection_threads SET updated_at=? WHERE thread_id='activity-child'",
    ).run(newer);
    db.exec("COMMIT");
    NodeAssert.default.deepEqual(await next(3), { ...firstWait, updatedAt: newer });
    db.exec(
      "DELETE FROM orchestration_v2_projection_runtime_requests WHERE thread_id='activity-child'",
    );
    NodeAssert.default.equal((await next(4)).phase, "running");
    const secretAt = new Date().toISOString();
    db.exec("BEGIN");
    db.prepare(
      `INSERT INTO orchestration_v2_projection_turn_items
        (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
       VALUES ('private-secret','activity-child','activity-child-run','fixture-node',1,'secret_request','waiting',?,'{}')`,
    ).run(secretAt);
    db.prepare(
      "UPDATE orchestration_v2_projection_threads SET updated_at=? WHERE thread_id='activity-child'",
    ).run(secretAt);
    db.exec("COMMIT");
    const input = await next(5);
    NodeAssert.default.equal(input.phase, "waiting_for_input");
    NodeAssert.default.equal(input.updatedAt, secretAt);
    NodeAssert.default.doesNotMatch(JSON.stringify(input), /private/i);
    db.exec("DELETE FROM orchestration_v2_projection_turn_items WHERE thread_id='activity-child'");
    NodeAssert.default.equal((await next(6)).phase, "running");
    const done = new Date().toISOString();
    db.exec("BEGIN");
    db.prepare(
      `INSERT INTO orchestration_v2_projection_provider_threads
        (provider_thread_id,thread_id,provider,status,updated_at,payload_json)
       VALUES ('activity-provider','activity-thread','codex','idle',?,?)`,
    ).run(
      done,
      JSON.stringify({
        pendingBackgroundTasks: [{ taskId: "private-task", kind: "background_task" }],
      }),
    );
    db.prepare(
      "UPDATE orchestration_v2_projection_runs SET status='completed',completed_at=? WHERE run_id='activity-run'",
    ).run(done);
    db.prepare(
      "UPDATE orchestration_v2_projection_threads SET updated_at=? WHERE thread_id='activity-thread'",
    ).run(done);
    db.exec("COMMIT");
    await NodeTimersPromises.setTimeout(7_000);
    NodeAssert.default.equal(
      activities.length,
      6,
      "completion was published with background work pending",
    );
    // Node infers background work from live turn items too, not only provider task lists.
    db.exec("BEGIN");
    db.exec(
      "UPDATE orchestration_v2_projection_provider_threads SET payload_json='{}' WHERE provider_thread_id='activity-provider'",
    );
    db.prepare(
      `INSERT INTO orchestration_v2_projection_turn_items
        (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
       VALUES ('private-tool','activity-thread','activity-run','fixture-node',1,'dynamic_tool','running',?,'{}')`,
    ).run(done);
    db.exec("COMMIT");
    await NodeTimersPromises.setTimeout(7_000);
    NodeAssert.default.equal(
      activities.length,
      6,
      "completion was published with a background turn item running",
    );
    db.exec("DELETE FROM orchestration_v2_projection_turn_items WHERE thread_id='activity-thread'");
    NodeAssert.default.equal((await next(7)).phase, "completed");

    const addRun = db.prepare(
      `INSERT INTO orchestration_v2_projection_runs
        (run_id,thread_id,ordinal,provider,status,requested_at,payload_json)
       VALUES (?,'activity-thread',?,'codex','running',?,?)`,
    );
    const completeRun = db.prepare(
      "UPDATE orchestration_v2_projection_runs SET status='completed',completed_at=? WHERE run_id=?",
    );
    const setSettled = db.prepare(
      `UPDATE orchestration_v2_projection_threads SET updated_at=?,
         payload_json=CASE WHEN ? THEN json_set(payload_json,'$.settledOverride','settled')
                           ELSE json_remove(payload_json,'$.settledOverride') END
       WHERE thread_id='activity-thread'`,
    );
    // A completion that settles during its confirmation window still alerts, then clears.
    addRun.run("activity-run-2", 2, new Date().toISOString(), "{}");
    NodeAssert.default.equal((await next(8)).phase, "running");
    completeRun.run(new Date().toISOString(), "activity-run-2");
    await NodeTimersPromises.setTimeout(1_500);
    NodeAssert.default.equal(activities.length, 8, "completion was not held for confirmation");
    setSettled.run(new Date().toISOString(), 1);
    NodeAssert.default.equal((await next(9)).phase, "completed");
    NodeAssert.default.equal(await next(10), null);

    // A monitor's progress wake run holds completion until the monitor ends. Unsettling and
    // starting the wake run land together, so the settled completion is not alerted again.
    db.exec("BEGIN");
    setSettled.run(new Date().toISOString(), 0);
    db.prepare(
      `INSERT INTO orchestration_v2_projection_messages
        (message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json)
       VALUES ('wake-message','activity-thread',NULL,NULL,'user',0,?,?,?)`,
    ).run(
      done,
      done,
      JSON.stringify({ notification: { source: { kind: "monitor" }, outcome: "updated" } }),
    );
    addRun.run(
      "activity-run-3",
      3,
      new Date().toISOString(),
      JSON.stringify({ userMessageId: "wake-message" }),
    );
    db.exec("COMMIT");
    NodeAssert.default.equal((await next(11)).phase, "running");
    db.exec("BEGIN");
    db.exec(
      `UPDATE orchestration_v2_projection_provider_threads
       SET payload_json='{"pendingBackgroundTasks":[{"taskId":"private-monitor","kind":"monitor"}]}'
       WHERE provider_thread_id='activity-provider'`,
    );
    completeRun.run(new Date().toISOString(), "activity-run-3");
    db.exec("COMMIT");
    await NodeTimersPromises.setTimeout(7_000);
    NodeAssert.default.equal(
      activities.length,
      11,
      "a monitor wake completion was published while the monitor ran",
    );
    db.exec(
      "UPDATE orchestration_v2_projection_provider_threads SET payload_json='{}' WHERE provider_thread_id='activity-provider'",
    );
    NodeAssert.default.equal((await next(12)).phase, "completed");
    db.prepare(
      "UPDATE orchestration_v2_projection_threads SET archived_at=? WHERE thread_id='activity-thread'",
    ).run(done);
    NodeAssert.default.equal(await next(13), null);
    console.log(
      "Rust signed activity",
      activities.map((state) => state?.phase ?? null),
    );
  } finally {
    NodeFS.rmSync(preference, { force: true });
  }
  NodeAssert.default.equal(await publishing(), false);
}

async function redeemMinted({
  program,
  prefix,
  env,
  name,
  approval,
  home,
  port,
  jwk,
  privateKey,
  key,
  credential,
  mint,
}) {
  const endpoint = `http://127.0.0.1:${port}/oauth/token`;
  const publicEndpoint = endpoint.replace("http:", "https:");
  const emptyRequest = await requestStatus(port, "/oauth/token", { method: "POST" });
  const malformed = [emptyRequest];
  for (const body of [new URLSearchParams(), new URLSearchParams({ grant_type: "invalid" })]) {
    const response = await fetch(endpoint, {
      method: "POST",
      body,
      signal: AbortSignal.timeout(10_000),
    });
    malformed.push(response.status);
    await response.body?.cancel();
  }
  const accessTokenType = "urn:ietf:params:oauth:token-type:access_token";
  function sign(htu = publicEndpoint, extra = {}, keys = { jwk, privateKey }) {
    const input = `${encode({ alg: "ES256", typ: "dpop+jwt", jwk: keys.jwk })}.${encode({
      htm: "POST",
      htu,
      iat: Math.floor(Date.now() / 1_000),
      jti: NodeCrypto.randomUUID(),
      ...extra,
    })}`;
    const signature = NodeCrypto.sign("sha256", Buffer.from(input), {
      key: keys.privateKey,
      dsaEncoding: "ieee-p1363",
    });
    return `${input}.${signature.toString("base64url")}`;
  }
  async function redeem(token, dpop) {
    const response = await fetch(endpoint, {
      method: "POST",
      headers: { "x-forwarded-proto": "https", ...(dpop ? { dpop } : {}) },
      body: new URLSearchParams({
        grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
        subject_token_type: "urn:t3:params:oauth:token-type:environment-bootstrap",
        requested_token_type: accessTokenType,
        subject_token: token,
        scope: "orchestration:read relay:configure",
        client_label: "Fixture phone",
        client_device_type: "mobile",
      }),
      signal: AbortSignal.timeout(10_000),
    });
    NodeAssert.default.match(
      response.headers.get("content-type") ?? "",
      /^application\/json\b/,
      `${name}: token endpoint returned ${response.status}`,
    );
    return { status: response.status, headers: response.headers, body: await response.json() };
  }
  const deviceProof = sign();
  const wrongKeys = NodeCrypto.generateKeyPairSync("ec", { namedCurve: "P-256" });
  const otherDevice = {
    jwk: wrongKeys.publicKey.export({ format: "jwk" }),
    privateKey: wrongKeys.privateKey,
  };
  const input = `${encode({ alg: "ES256", typ: "dpop+jwt", jwk: wrongKeys.publicKey.export({ format: "jwk" }) })}.${deviceProof.split(".")[1]}`;
  const wrongSignature = NodeCrypto.sign("sha256", Buffer.from(input), {
    key: wrongKeys.privateKey,
    dsaEncoding: "ieee-p1363",
  });
  const unsigned = await redeem(credential);
  const wrongDevice = await redeem(credential, `${input}.${wrongSignature.toString("base64url")}`);
  const badSignature = await redeem(
    credential,
    `${deviceProof.split(".").slice(0, 2).join(".")}.${wrongSignature.toString("base64url")}`,
  );
  const staleProof = await redeem(credential, sign(publicEndpoint, { iat: 1 }));
  const wrongUrl = await redeem(credential, sign(endpoint));
  for (const denied of [unsigned, wrongDevice, badSignature, staleProof, wrongUrl]) {
    NodeAssert.default.equal(denied.status, 401, JSON.stringify(denied.body));
    NodeAssert.default.equal(denied.body.code, "auth_invalid");
  }
  NodeAssert.default.equal(staleProof.headers.get("www-authenticate"), "DPoP");
  NodeAssert.default.equal(badSignature.body.dpopFailureReason, "invalid_proof");
  NodeAssert.default.equal(staleProof.body.dpopFailureReason, "time_window");
  NodeAssert.default.equal(wrongUrl.body.dpopFailureReason, "request_mismatch");

  let pending;
  if (approval) {
    pending = await redeem(credential, deviceProof);
    NodeAssert.default.equal(pending.status, 403, `${name}: minted grant must require approval`);
    NodeAssert.default.equal(pending.body.code, "connect_approval_pending");
    NodeAssert.default.equal((await redeem(credential, deviceProof)).status, 403);
    const source = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    const target = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    const code = Array.from(key.slice(0, 8), (char) => target[source.indexOf(char) % 32]).join("");
    const approved = await new Promise((resolve, reject) => {
      NodeChildProcess.execFile(
        program,
        [
          ...prefix,
          "auth",
          "connect-device",
          "approve",
          "--base-dir",
          home,
          `${code.slice(0, 4)}-${code.slice(4)}`,
        ],
        { cwd: process.cwd(), env, windowsHide: true, timeout: 30_000 },
        (error, stdout) => (error ? reject(error) : resolve(stdout)),
      );
    });
    NodeAssert.default.match(approved, /Approved .*device connects/);
  }
  const attempts = await Promise.all([
    redeem(credential, deviceProof),
    redeem(credential, deviceProof),
  ]);
  const [success, concurrentReplay] = attempts.sort((left, right) => left.status - right.status);
  NodeAssert.default.equal(success.status, 200, success.body.code);
  NodeAssert.default.equal(success.body.issued_token_type, accessTokenType);
  NodeAssert.default.equal(success.body.token_type, "DPoP");
  NodeAssert.default.equal(success.body.scope, "orchestration:read");
  const sessionClaims = JSON.parse(
    Buffer.from(success.body.access_token.split(".")[0], "base64url").toString("utf8"),
  );
  NodeAssert.default.equal(sessionClaims.jkt, key);
  NodeAssert.default.deepEqual(sessionClaims.scopes, ["orchestration:read"]);
  NodeAssert.default.ok(success.body.expires_in >= 3590 && success.body.expires_in <= 3600);
  NodeAssert.default.equal(success.headers.get("cache-control"), "no-store");
  NodeAssert.default.equal(concurrentReplay.status, 401);
  const replay = await redeem(credential, deviceProof);
  const freshProofReplay = await redeem(credential, sign());
  NodeAssert.default.equal(replay.status, 401);
  NodeAssert.default.equal(freshProofReplay.status, 401);
  const bearer = await fetch(`http://127.0.0.1:${port}/api/auth/session`, {
    headers: { authorization: `Bearer ${success.body.access_token}` },
    signal: AbortSignal.timeout(10_000),
  });
  NodeAssert.default.equal((await bearer.json()).authenticated === true, false);
  const authorization = await exerciseAccess(port, success.body.access_token, sign, otherDevice);

  const expiredCredential = await mint();
  {
    using db = new NodeSqlite.DatabaseSync(NodePath.join(home, "userdata", "statev2.sqlite"));
    NodeAssert.default.equal(
      db
        .prepare(
          "SELECT count(*) AS count FROM auth_sessions WHERE proof_key_thumbprint=? AND method='dpop-access-token' AND subject='cloud-connect'",
        )
        .get(key).count,
      1,
    );
    NodeAssert.default.equal(
      db
        .prepare(
          "UPDATE auth_pairing_links SET expires_at='2000-01-01T00:00:00.000Z' WHERE credential=?",
        )
        .run(expiredCredential).changes,
      1,
    );
  }
  const expired = await redeem(expiredCredential, sign());
  NodeAssert.default.equal(expired.status, 401);
  return {
    malformed,
    authorization,
    unsigned: unsigned.status,
    wrongDevice: wrongDevice.status,
    badSignature: badSignature.status,
    staleProof: staleProof.status,
    wrongUrl: wrongUrl.status,
    pending: pending?.status,
    success: success.status,
    concurrentReplay: concurrentReplay.status,
    replay: replay.status,
    freshProofReplay: freshProofReplay.status,
    expired: expired.status,
  };
}

function requestStatus(port, path, options) {
  return new Promise((resolve, reject) => {
    const request = NodeHttp.request({ host: "127.0.0.1", port, path, ...options }, (response) => {
      response.resume();
      resolve(response.statusCode);
    });
    request.on("upgrade", (response, socket) => {
      socket.destroy();
      resolve(response.statusCode);
    });
    request.on("error", (error) =>
      reject(new Error(`Fixture ${path.split("?")[0]} request failed`, { cause: error })),
    );
    request.setTimeout(10_000, () => request.destroy(new Error("Fixture request timed out")));
    request.end();
  });
}

async function exerciseAccess(port, accessToken, sign, otherDevice) {
  const origin = `http://127.0.0.1:${port}`;
  const ath = (token) => NodeCrypto.createHash("sha256").update(token).digest("base64url");
  const proof = (path, method, token, keys, extra) =>
    sign(
      origin.replace("http:", "https:") + path,
      { htm: method, ath: ath(token), ...extra },
      keys,
    );
  async function auth(path, dpop, method = "GET") {
    const response = await fetch(origin + path, {
      method,
      headers: {
        "x-forwarded-proto": "https",
        "x-t3-orchestration-protocol": "2",
        authorization: `DPoP ${accessToken}`,
        ...(dpop ? { dpop } : {}),
      },
      signal: AbortSignal.timeout(10_000),
    });
    const text = await response.text();
    NodeAssert.default.ok(text, `${path} returned ${response.status} without a response body`);
    return {
      status: response.status,
      challenge: response.headers.get("www-authenticate"),
      body: JSON.parse(text),
    };
  }
  const sessionPath = "/api/auth/session";
  if (managed) {
    const route = "/api/connect/reachability";
    NodeAssert.default.equal(await requestStatus(port, route, { method: "POST" }), 401);
    const denied = await auth(route, proof(route, "POST", accessToken), "POST");
    NodeAssert.default.equal(denied.status, 403);
    NodeAssert.default.equal(denied.body.requiredScope, "relay:read");
  }
  const sessionProof = proof(sessionPath, "GET", accessToken);
  const { body: session } = await auth(sessionPath, sessionProof);
  NodeAssert.default.equal(session.authenticated, true);
  NodeAssert.default.equal(session.sessionMethod, "dpop-access-token");
  NodeAssert.default.deepEqual(session.permissions, ["orchestration:read"]);
  NodeAssert.default.equal((await auth(sessionPath, sessionProof)).body.authenticated, false);
  const shell = "/api/orchestration/shell";
  NodeAssert.default.equal((await auth(shell, proof(shell, "GET", accessToken))).status, 200);

  const ticketPath = "/api/auth/websocket-ticket/rpc";
  for (const [dpop, reason] of [
    [undefined, "invalid_proof"],
    [proof(ticketPath, "POST", accessToken, otherDevice), "key_mismatch"],
    [proof(ticketPath, "POST", "another-token"), "token_mismatch"],
    [proof(ticketPath, "GET", accessToken), "request_mismatch"],
    // Two faults: both servers report the earlier check.
    [proof(ticketPath, "GET", accessToken, otherDevice), "key_mismatch"],
    [proof(ticketPath, "GET", "another-token"), "request_mismatch"],
    [proof(ticketPath, "POST", "another-token", otherDevice), "key_mismatch"],
    [proof(ticketPath, "POST", "another-token", undefined, { iat: 1 }), "token_mismatch"],
    [proof(ticketPath, "POST", accessToken, otherDevice, { iat: 1 }), "key_mismatch"],
    [proof(ticketPath, "POST", accessToken, undefined, { htu: undefined }), "invalid_proof"],
  ]) {
    const denied = await auth(ticketPath, dpop, "POST");
    NodeAssert.default.equal(denied.status, 401, JSON.stringify(denied.body));
    NodeAssert.default.equal(denied.challenge, "DPoP");
    NodeAssert.default.equal(denied.body.dpopFailureReason, reason);
  }
  const ticketProof = proof(ticketPath, "POST", accessToken);
  const attempts = await Promise.all([
    auth(ticketPath, ticketProof, "POST"),
    auth(ticketPath, ticketProof, "POST"),
  ]);
  attempts.sort((left, right) => left.status - right.status);
  const [issued, replay] = attempts;
  NodeAssert.default.equal(issued.status, 200);
  NodeAssert.default.equal(replay.status, 401);
  NodeAssert.default.equal(replay.body.dpopFailureReason, "replay");
  const { ticket } = issued.body;
  function upgrade(dpop, headerProof, handshake = false) {
    const query = new URLSearchParams({
      orchestrationProtocol: "2",
      wsTicket: ticket,
      ...(dpop ? { dpop } : {}),
    });
    return requestStatus(port, `/ws?${query}`, {
      headers: {
        ...(handshake
          ? {
              connection: "Upgrade",
              upgrade: "websocket",
              "sec-websocket-key": NodeCrypto.randomBytes(16).toString("base64"),
              "sec-websocket-version": "13",
            }
          : {}),
        "x-forwarded-proto": "https",
        ...(headerProof ? { dpop: headerProof } : {}),
      },
    });
  }
  const wsProof = proof("/ws", "GET", ticket);
  const statuses = [
    await upgrade(),
    await upgrade(proof("/ws", "GET", ticket, otherDevice)),
    await upgrade(proof("/ws", "GET", accessToken)),
    await upgrade(wsProof, undefined, true),
    await upgrade(wsProof),
    await upgrade(undefined, proof("/ws", "GET", ticket), true),
  ];
  NodeAssert.default.deepEqual(statuses, [401, 401, 401, 101, 401, 101]);
  return {
    session: session.authenticated,
    ticket: issued.status,
    replay: replay.status,
    upgrades: statuses,
  };
}

function readFileIfReady(file) {
  try {
    return NodeFS.readFileSync(file, "utf8");
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
    return undefined;
  }
}

async function checkReachability(program, prefix, env, home) {
  const status = async (...args) => {
    const child = NodeChildProcess.spawn(
      program,
      [...prefix, "connect", "status", "--base-dir", home, ...args],
      { env, windowsHide: true },
    );
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (data) => {
      stdout += data;
    });
    child.stderr.on("data", (data) => {
      stderr += data;
    });
    const [exit] = await NodeEvents.once(child, "close");
    NodeAssert.default.equal(exit, 0, stderr);
    return stdout;
  };
  const results = [];
  try {
    for (const [httpStatus, expected] of [
      [200, "reachable"],
      [502, "origin_unreachable"],
      [530, "no_connector"],
    ]) {
      probeStatus = httpStatus;
      const [json, text] = await Promise.all([status("--json"), status()]);
      const { reachability } = JSON.parse(json);
      NodeAssert.default.ok(reachability, "Running server returned no reachability result");
      const { checkedAt, ...result } = reachability;
      NodeAssert.default.ok(Number.isFinite(Date.parse(checkedAt)));
      NodeAssert.default.equal(result.cause ?? result.status, expected);
      const lines = text.split(/\r?\n/);
      const start = lines.findIndex(
        (line) =>
          line.includes("Other devices can reach") || line.includes("T3 Connect is NOT reachable"),
      );
      NodeAssert.default.notEqual(start, -1, lines.join("\n"));
      const end = lines.indexOf("", start);
      results.push({ result, text: lines.slice(start, end === -1 ? undefined : end) });
    }
  } finally {
    probeStatus = 200;
  }
  return results;
}

try {
  if (supervisorOnly || recoveryOnly || upgradeOnly) {
    metrics.listen(0, "127.0.0.1");
    await NodeEvents.once(metrics, "listening");
    if (recoveryOnly) {
      const only = process.env.CONNECT_FIXTURE_ONLY;
      const implementations = only === "node" ? "Node" : only === "rust" ? "Rust" : "Node and Rust";
      for (const scenario of recoveryRetry ? ["retry"] : ["exit", "reject"]) {
        if (only !== "node") await run(native, [], "rust-recovery-" + scenario, true);
        if (only !== "rust") await run(process.execPath, [node], "node-recovery-" + scenario, true);
        console.log(
          `${implementations} replaced invalidated connector credentials after ${scenario}`,
        );
      }
      if (only !== "node" && !recoveryRetry) {
        for (const scenario of ["spawn", "logout", "shutdown"]) {
          await run(native, [], "rust-recovery-" + scenario, true);
        }
        console.log(
          "Rust recovered from spawn failure and discarded late replies after logout and shutdown",
        );
      }
    } else if (upgradeOnly) {
      await run(native, [], "rust-upgrade", true);
      console.log("Rust older managed connector handed over to the pinned connector");
    } else {
      await run(native, [], "rust-supervisor", true);
      await run(native, [], "rust-supervisor", true, true);
      console.log("Rust connector crash backoff, readiness recovery, shutdown, and logout passed");
    }
  } else if (!reachabilityOnly) {
    const expected = await run(process.execPath, [node], "node");
    console.log("Node", expected);
    const pending = await run(process.execPath, [node], "node-approval", false, false, true);
    console.log("Node approval", pending.redemption);
    const actual = await run(native, [], "rust");
    NodeAssert.default.deepEqual(actual, expected);
    console.log("Rust", actual);
    const actualPending = await run(native, [], "rust-approval", false, false, true);
    NodeAssert.default.deepEqual(actualPending, pending);
    console.log("Rust approval", actualPending.redemption);
  }
  if (exerciseManaged && !supervisorOnly && !recoveryOnly && !upgradeOnly) {
    metrics.listen(0, "127.0.0.1");
    await NodeEvents.once(metrics, "listening");
    const expectedManaged = await run(process.execPath, [node], "node-managed", true);
    const nodeLink = provisioned;
    console.log("Node reachability", expectedManaged.reachability);
    const result = await run(native, [], "rust-managed", true);
    NodeAssert.default.deepEqual(result.reachability, expectedManaged.reachability);
    NodeAssert.default.deepEqual(result.requests, [
      "/v1/client/environment-link-challenges",
      "/v1/client/environment-links",
      "release",
    ]);
    NodeAssert.default.deepEqual(result.scopes, [
      "agent_activity_notifications",
      "managed_tunnels",
    ]);
    console.log("Rust managed", result);
    if (!reachabilityOnly) {
      const recovered = await run(native, [], "rust-managed", true, true);
      NodeAssert.default.deepEqual(recovered.requests, ["register", "recover", "release"]);
      console.log("Rust managed recovery", recovered);
      if (registrationRetry) {
        // Both servers retry registration on the relay schedule while the relay is unavailable or
        // unreachable, then recover the stored tunnel. A 401 revokes the link without retrying.
        const links = { node: nodeLink, rust: storedLink };
        const expected = {
          unavailable: ["register", "register", "register", "recover"],
          unreachable: ["register", "register", "register", "recover"],
          revoked: ["register"],
        };
        try {
          for (const failureMode of ["unavailable", "unreachable", "revoked"]) {
            registrationFailure = failureMode;
            const sequences = {};
            for (const [label, program, prefix] of [
              ["node", process.execPath, [node]],
              ["rust", native, []],
            ]) {
              storedLink = links[label];
              failRegistrations = 2;
              const started = Date.now();
              const result = await run(program, prefix, `${label}-managed`, true, true);
              links[label] = storedLink;
              sequences[label] = result.requests.filter((request) => request !== "release");
              console.log(
                `${label} startup registration ${failureMode}`,
                sequences[label],
                Date.now() - started,
              );
            }
            NodeAssert.default.deepEqual(sequences.rust, expected[failureMode]);
            NodeAssert.default.deepEqual(sequences.rust, sequences.node);
          }
        } finally {
          registrationFailure = "unavailable";
          failRegistrations = 0;
        }
      }
    }
  }
} finally {
  metrics.close();
  relay.close();
}
