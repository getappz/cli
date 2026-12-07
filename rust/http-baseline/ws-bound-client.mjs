import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeModule from "node:module";
import * as NodeURL from "node:url";

export async function verifyWireFrames(url) {
  const serverRequire = NodeModule.createRequire(
    new URL("../../apps/server/package.json", import.meta.url),
  );
  const { WebSocket } = await import(
    NodeURL.pathToFileURL(serverRequire.resolve("@effect/platform-node/NodeWS")).href
  );
  for (const perMessageDeflate of [false, true]) {
    const socket = new WebSocket(url, { perMessageDeflate });
    try {
      await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5_000) });
      NodeAssert.default.equal(socket.extensions.includes("permessage-deflate"), perMessageDeflate);
      const rpcPong = NodeEvents.once(socket, "message", { signal: AbortSignal.timeout(5_000) });
      socket.send('{"_tag"', { fin: false, compress: perMessageDeflate });
      const wirePong = NodeEvents.once(socket, "pong", { signal: AbortSignal.timeout(5_000) });
      socket.ping("opaque-control");
      NodeAssert.default.equal((await wirePong)[0].toString(), "opaque-control");
      socket.send(':"Ping"}', { fin: true, compress: perMessageDeflate });
      NodeAssert.default.equal(JSON.parse((await rpcPong)[0].toString())._tag, "Pong");
    } finally {
      socket.close();
    }
  }
}

export async function verifyBoundClient(http, adminCookie, post, rejectUpgrade) {
  const { privateKey, publicKey } = NodeCrypto.generateKeyPairSync("ec", { namedCurve: "P-256" });
  const encode = (value) => Buffer.from(JSON.stringify(value)).toString("base64url");
  const header = encode({
    typ: "dpop+jwt",
    alg: "ES256",
    jwk: publicKey.export({ format: "jwk" }),
  });
  const proof = (method, path, token, age = 0) => {
    const payload = encode({
      htm: method,
      htu: http + path,
      iat: Math.floor(Date.now() / 1000) - age,
      jti: NodeCrypto.randomUUID(),
      ...(token && { ath: NodeCrypto.createHash("sha256").update(token).digest("base64url") }),
    });
    const input = header + "." + payload;
    return (
      input +
      "." +
      NodeCrypto.sign("sha256", Buffer.from(input), {
        key: privateKey,
        dsaEncoding: "ieee-p1363",
      }).toString("base64url")
    );
  };
  const grant = await post("/api/auth/pairing-token", adminCookie, {
    scopes: ["orchestration:read"],
  });
  NodeAssert.default.equal(grant.status, 200);
  const token = await fetch(http + "/oauth/token", {
    method: "POST",
    headers: { dpop: proof("POST", "/oauth/token") },
    body: new URLSearchParams({
      grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
      subject_token_type: "urn:t3:params:oauth:token-type:environment-bootstrap",
      requested_token_type: "urn:ietf:params:oauth:token-type:access_token",
      subject_token: (await grant.json()).credential,
      scope: "orchestration:read",
    }),
  });
  NodeAssert.default.equal(token.status, 200);
  const { access_token: accessToken, token_type: tokenType } = await token.json();
  NodeAssert.default.equal(tokenType, "DPoP");
  const path = "/api/auth/websocket-ticket/rpc";
  const response = await fetch(http + path, {
    method: "POST",
    headers: {
      authorization: "DPoP " + accessToken,
      dpop: proof("POST", path, accessToken),
    },
  });
  NodeAssert.default.equal(response.status, 200);
  const { ticket } = await response.json();
  NodeAssert.default.equal(await rejectUpgrade(ticket, undefined, "missing proof"), 401);
  NodeAssert.default.equal(
    await rejectUpgrade(ticket, proof("GET", "/ws", ticket, 600), "expired proof"),
    401,
  );
  const dpop = proof("GET", "/ws", ticket);
  const url = new URL("/ws", http);
  url.protocol = "ws:";
  url.search = new URLSearchParams({
    orchestrationProtocol: "2",
    wsTicket: ticket,
    dpop,
  }).toString();
  const socket = new WebSocket(url);
  try {
    await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5_000) });
    const reply = NodeEvents.once(socket, "message", { signal: AbortSignal.timeout(5_000) });
    socket.send(
      JSON.stringify({
        _tag: "Request",
        id: "41",
        tag: "peerLinks.names",
        payload: {},
        headers: [],
      }),
    );
    const result = JSON.parse((await reply)[0].data);
    NodeAssert.default.equal(result.requestId, "41");
    NodeAssert.default.equal(result.exit._tag, "Success");
    NodeAssert.default.ok(Array.isArray(result.exit.value.links));
    NodeAssert.default.equal(await rejectUpgrade(ticket, dpop, "replayed proof"), 401);
  } finally {
    socket.close();
  }
}
