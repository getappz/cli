// Signs in as a linked environment does, on a disposable store.
import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";

const REDIRECT = "http://127.0.0.1/t3code-peer-link";
const SCOPES = {
  "read-only": ["orchestration:read"],
  "auto-accept-edits": ["orchestration:read", "orchestration:operate"],
  "full-access": [
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "source-control:write",
  ],
};

/** Signs in as a linked environment does, spending a link code for `access`. */
export async function linkSignIn(origin, db, access) {
  // The code a user makes under Sharing & access, written straight to the store.
  const code = "LINK" + NodeCrypto.randomBytes(8).toString("hex").toUpperCase();
  db.prepare(
    `INSERT INTO auth_pairing_links
       (id, credential, method, scopes, subject, label, requires_connect_approval, created_at, expires_at)
     VALUES (?, ?, 'one-time-token', ?, ?, 'Link', 0, ?, ?)`,
  ).run(
    NodeCrypto.randomUUID(),
    code,
    JSON.stringify(SCOPES[access]),
    "mcp-approval:peer-link:" + access,
    new Date().toISOString(),
    new Date(Date.now() + 300_000).toISOString(),
  );
  const post = async (path, body, form) => {
    const response = await fetch(origin + path, {
      method: "POST",
      headers: {
        "content-type": form ? "application/x-www-form-urlencoded" : "application/json",
      },
      body: form ? new URLSearchParams(body).toString() : JSON.stringify(body),
      signal: AbortSignal.timeout(30_000),
    });
    const text = await response.text();
    NodeAssert.ok(response.ok, path + " " + response.status + " " + text);
    return JSON.parse(text);
  };
  const { client_id } = await post("/oauth/mcp/register", {
    client_name: "T3 Code · Laptop",
    redirect_uris: [REDIRECT],
    software_id: "t3code-peer-link",
  });
  const verifier = NodeCrypto.randomBytes(32).toString("base64url");
  const resource = origin + "/mcp";
  const { redirectTo } = await post("/oauth/mcp/decision", {
    authorization: {
      response_type: "code",
      client_id,
      redirect_uri: REDIRECT,
      code_challenge: NodeCrypto.createHash("sha256").update(verifier).digest("base64url"),
      code_challenge_method: "S256",
      state: "state",
      resource,
    },
    decision: { _tag: "pairing-code", access, code },
  });
  const token = await post(
    "/oauth/mcp/token",
    {
      grant_type: "authorization_code",
      code: new URL(redirectTo).searchParams.get("code"),
      redirect_uri: REDIRECT,
      client_id,
      code_verifier: verifier,
      resource,
    },
    true,
  );
  return token.access_token;
}
