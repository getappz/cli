import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeHttps from "node:https";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeEvents from "node:events";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const native = NodePath.resolve(process.argv[2]);
const exerciseManaged = process.argv.includes("--managed");
const node = NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
using scratch = NodeFS.mkdtempDisposableSync(NodePath.join(NodeOS.tmpdir(), "t3-relay-parity-"));
const ca = NodePath.join(scratch.path, "ca.pem");
function openssl(...args) {
  NodeChildProcess.execFileSync("openssl", args, {
    cwd: scratch.path,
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
    if args == ["version"] {
        println!("cloudflared version 2026.10.4");
        return;
    }
    assert_eq!(args.first().map(String::as_str), Some("tunnel"));
    assert_eq!(args.last().map(String::as_str), Some("run"));
    assert_eq!(std::env::var("TUNNEL_TOKEN").unwrap(), "fixture-connector-token");
    assert_eq!(std::env::var("TUNNEL_POST_QUANTUM").unwrap(), "true");
    let marker = std::env::var_os("CONNECT_FIXTURE_MARKER").unwrap();
    std::fs::write(&marker, std::process::id().to_string()).unwrap();
    while std::path::Path::new(&marker).exists() {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
`,
  );
  NodeChildProcess.execFileSync("rustc", [fixture, "-o", connectorPath], { windowsHide: true });
}
const tunnelConfig = {
  providerKind: "cloudflare_tunnel",
  connectorToken: "fixture-connector-token",
  tunnelId: "fixture-tunnel",
};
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
const relay = NodeHttps.createServer(
  {
    cert: NodeFS.readFileSync(NodePath.join(scratch.path, "relay.pem")),
    key: NodeFS.readFileSync(NodePath.join(scratch.path, "relay.key")),
  },
  async (request, response) => {
    try {
      if (request.method === "DELETE") {
        NodeAssert.default.ok(managed);
        NodeAssert.default.equal(request.headers.authorization, "Bearer fixture-oauth");
        NodeAssert.default.equal(
          request.url,
          `/v1/client/environment-links/${provisioned.environmentId}/tunnel`,
        );
        requests.push("release");
        response.setHeader("content-type", "application/json");
        response.end(JSON.stringify({ ok: true }));
        return;
      }
      const body = [];
      for await (const chunk of request) body.push(chunk);
      const payload = JSON.parse(Buffer.concat(body));
      if (recoverStoredTunnel) {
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
        provisioned = { ...provisioned, origin: payload.origin };
        recovered = !registering;
        response.setHeader("content-type", "application/json");
        response.end(
          JSON.stringify(
            registering
              ? { status: "recovery_required" }
              : { endpoint: provisioned.endpoint, endpointRuntime: tunnelConfig },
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

async function run(program, prefix, name, useManaged = false, recover = false) {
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
    if (/^(?:T3CODE_RUST_|RUST_ANYTHING_)/i.test(variable)) delete env[variable];
  }
  const marker = NodePath.join(home, "mock-connector.pid");
  const launcher = managed
    ? NodeChildProcess.spawn(process.execPath, ["-e", "process.stdin.resume()"], {
        windowsHide: true,
      })
    : undefined;
  const launcherExited = launcher ? NodeEvents.once(launcher, "exit") : undefined;
  if (launcher) {
    env.T3CODE_LAUNCHER_PID = String(launcher.pid);
    env.T3CODE_CLOUDFLARED_PATH = connectorPath;
    env.CONNECT_FIXTURE_MARKER = marker;
    env.TUNNEL_POST_QUANTUM = "";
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
        (!managed || readFileIfReady(marker)) &&
        (!recover || recovered)
      )
        break;
      if (output.includes("T3 Code listening at") && name === "rust") listeningAt ??= Date.now();
      if (Date.now() >= deadline || (listeningAt && Date.now() - listeningAt > 15_000))
        throw new Error(`${name} did not install the relay link: ${output}`);
      await NodeTimersPromises.setTimeout(100);
    }
    NodeAssert.default.equal(provisioned.origin.localHttpPort, port);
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
    const key = "fixture-client-proof-key";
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
    if (launcher) {
      storedLink = provisioned;
      launcher.stdin.end();
      await exited;
      NodeAssert.default.equal(child.exitCode, 0, output);
      if (failure) throw failure;
      NodeAssert.default.equal(requests.at(-1), "release");
      NodeAssert.default.equal(
        readFileIfReady(NodePath.join(secrets, "cloud-endpoint-runtime-config.bin")),
        undefined,
      );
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
    };
  } finally {
    if (launcher && launcher.exitCode === null && launcher.signalCode === null) launcher.kill();
    await launcherExited;
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await exited;
    NodeFS.rmSync(marker, { force: true });
  }
}

function readFileIfReady(file) {
  try {
    return NodeFS.readFileSync(file, "utf8");
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
    return undefined;
  }
}

try {
  const expected = await run(process.execPath, [node], "node");
  console.log("Node", expected);
  const actual = await run(native, [], "rust");
  NodeAssert.default.deepEqual(actual, expected);
  console.log("Rust", actual);
  if (exerciseManaged) {
    const result = await run(native, [], "rust-managed", true);
    NodeAssert.default.deepEqual(result.requests, [...expected.requests, "release"]);
    NodeAssert.default.deepEqual(result.scopes, [
      "agent_activity_notifications",
      "managed_tunnels",
    ]);
    console.log("Rust managed", result);
    const recovered = await run(native, [], "rust-managed", true, true);
    NodeAssert.default.deepEqual(recovered.requests, ["register", "recover", "release"]);
    console.log("Rust managed recovery", recovered);
  }
} finally {
  relay.close();
}
