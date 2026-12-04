import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { composerDraftScope, existingConnection } from "./connection.mjs";

NodeTest.test("draft identities require confirmed remote sessions or a managed profile", () => {
  const session = { authenticated: true, sessionId: "account-session" };
  const scope = (origin, s = session, home) => composerDraftScope(origin, s, home);
  const first = scope("https://EXAMPLE.org:443/");
  NodeAssert.match(first, /^[a-f0-9]{64}$/);
  NodeAssert.equal(first, scope("https://example.org"));
  NodeAssert.notEqual(first, scope("https://other.org"));
  NodeAssert.notEqual(first, scope("https://example.org", { ...session, sessionId: "another" }));
  NodeAssert.equal(scope("https://example.org", { authenticated: true }), null);
  NodeAssert.equal(scope("https://example.org", null), null);
  NodeAssert.equal(
    scope("http://localhost:1", session, "/home/me"),
    scope("http://localhost:2", { authenticated: true }, "/home/me"),
  );
  NodeAssert.notEqual(
    scope("http://localhost:1", session, "/home/me"),
    scope("http://localhost:1", session, "/home/other"),
  );
});

NodeTest.test(
  "an unconfigured remote allows local launch, and incomplete credentials are rejected",
  () => {
    NodeAssert.equal(existingConnection({}), null);
    for (const env of [
      { T3_NATIVE_SERVER_URL: "https://example.org" },
      { T3_NATIVE_SESSION_TOKEN: "x" },
    ]) {
      NodeAssert.throws(() => existingConnection(env));
    }
  },
);

NodeTest.test("bearer requests require an HTTPS origin or HTTP loopback", () => {
  for (const url of [
    "http://example.org",
    "https://user:pass@example.org",
    "https://example.org/path",
    "https://example.org/?token=x",
    "https://example.org/#token",
    "ftp://localhost",
  ]) {
    NodeAssert.throws(() =>
      existingConnection({ T3_NATIVE_SERVER_URL: url, T3_NATIVE_SESSION_TOKEN: "x" }),
    );
  }
  for (const url of [
    "https://example.org",
    "http://127.0.0.1:5555",
    "http://[::1]",
    "http://localhost",
  ]) {
    NodeAssert.deepEqual(
      existingConnection({ T3_NATIVE_SERVER_URL: url, T3_NATIVE_SESSION_TOKEN: "x" }),
      { origin: url, headers: { authorization: "Bearer x" } },
    );
  }
});

NodeTest.test("rejects malformed bearer tokens with a credential-free validation message", () => {
  for (const token of [
    "private\r\nsecret",
    "private secret",
    "private\u0000secret",
    "private🐈secret",
  ]) {
    NodeAssert.throws(
      () =>
        existingConnection({
          T3_NATIVE_SERVER_URL: "https://example.org",
          T3_NATIVE_SESSION_TOKEN: token,
        }),
      { message: "Invalid session token format" },
    );
  }
});
