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
const exerciseManaged = process.argv.includes("--managed");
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
      redemption,
    };
  } finally {
    if (launcher && launcher.exitCode === null && launcher.signalCode === null) launcher.kill();
    await launcherExited;
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await exited;
    NodeFS.rmSync(marker, { force: true });
  }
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
  const proof = (path, method, token, keys) =>
    sign(origin.replace("http:", "https:") + path, { htm: method, ath: ath(token) }, keys);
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

try {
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
