import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { existingConnection } from "./connection.mjs";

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
