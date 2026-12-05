import assert from "node:assert/strict";
import { createHash, generateKeyPairSync, randomUUID, sign } from "node:crypto";
import { once } from "node:events";
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";

export async function verifyWireFrames(url) {
  const serverRequire = createRequire(new URL("../../apps/server/package.json", import.meta.url));
  const { WebSocket } = await import(
    pathToFileURL(serverRequire.resolve("@effect/platform-node/NodeWS")).href
  );
  for (const perMessageDeflate of [false, true]) {
    const socket = new WebSocket(url, { perMessageDeflate });
    try {
      await once(socket, "open", { signal: AbortSignal.timeout(5_000) });
      assert.equal(socket.extensions.includes("permessage-deflate"), perMessageDeflate);
      const rpcPong = once(socket, "message", { signal: AbortSignal.timeout(5_000) });
      socket.send('{"_tag"', { fin: false, compress: perMessageDeflate });
      const wirePong = once(socket, "pong", { signal: AbortSignal.timeout(5_000) });
      socket.ping("opaque-control");
      assert.equal((await wirePong)[0].toString(), "opaque-control");
      socket.send(':"Ping"}', { fin: true, compress: perMessageDeflate });
      assert.equal(JSON.parse((await rpcPong)[0].toString())._tag, "Pong");
    } finally {
      socket.close();
    }
  }
}

export async function verifyBoundClient(http, adminCookie, post, rejectUpgrade) {
  const { privateKey, publicKey } = generateKeyPairSync("ec", { namedCurve: "P-256" });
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
      jti: randomUUID(),
      ...(token && { ath: createHash("sha256").update(token).digest("base64url") }),
    });
    const input = header + "." + payload;
    return (
      input +
      "." +
      sign("sha256", Buffer.from(input), { key: privateKey, dsaEncoding: "ieee-p1363" }).toString(
        "base64url",
      )
    );
  };
  const grant = await post("/api/auth/pairing-token", adminCookie, {
    scopes: ["orchestration:read"],
  });
  assert.equal(grant.status, 200);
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
  assert.equal(token.status, 200);
  const { access_token: accessToken, token_type: tokenType } = await token.json();
  assert.equal(tokenType, "DPoP");
  const path = "/api/auth/websocket-ticket/rpc";
  const response = await fetch(http + path, {
    method: "POST",
    headers: {
      authorization: "DPoP " + accessToken,
      dpop: proof("POST", path, accessToken),
    },
  });
  assert.equal(response.status, 200);
  const { ticket } = await response.json();
  assert.equal(await rejectUpgrade(ticket, undefined, "missing proof"), 401);
  assert.equal(await rejectUpgrade(ticket, proof("GET", "/ws", ticket, 600), "expired proof"), 401);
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
    await once(socket, "open", { signal: AbortSignal.timeout(5_000) });
    const reply = once(socket, "message", { signal: AbortSignal.timeout(5_000) });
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
    assert.equal(result.requestId, "41");
    assert.equal(result.exit._tag, "Success");
    assert.ok(Array.isArray(result.exit.value.links));
    assert.equal(await rejectUpgrade(ticket, dpop, "replayed proof"), 401);
  } finally {
    socket.close();
  }
}
