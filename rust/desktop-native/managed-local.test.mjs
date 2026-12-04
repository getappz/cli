import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeTest from "node:test";
import {
  bootstrapLocalSession,
  childEnvironment,
  makeBootstrap,
  serverPaths,
} from "./managed-local.mjs";
const assert = NodeAssert;
const { test } = NodeTest;

test("per-launch secrets authenticate the owner before a bearer is requested", async () => {
  const bootstrap = makeBootstrap(5001, "profile");
  const calls = [];
  const fetcher = async (url, opts) => {
    const target = new URL(url);
    calls.push(target.pathname);
    assert.equal(opts.redirect, "error");
    if (target.pathname.includes("readiness")) {
      assert.ok(!target.href.includes(bootstrap.desktopBootstrapSecret));
      return new Response(
        NodeCrypto.createHmac("sha256", bootstrap.desktopReadinessSecret)
          .update("t3-desktop-readiness:" + target.searchParams.get("challenge"))
          .digest("hex"),
      );
    }
    assert.equal(opts.body.get("subject_token"), bootstrap.desktopBootstrapToken);
    assert.equal(opts.body.get("client_device_type"), "desktop");
    assert.equal(
      opts.body.get("subject_token_type"),
      "urn:t3:params:oauth:token-type:environment-bootstrap",
    );
    return Response.json({ access_token: "synthetic", token_type: "Bearer" });
  };
  const headers = await bootstrapLocalSession(
    "http://127.0.0.1:5001",
    bootstrap,
    fetcher,
    () => null,
  );
  assert.deepEqual(headers, { authorization: "Bearer synthetic" });
  assert.deepEqual(calls, ["/.well-known/t3/desktop-readiness", "/oauth/token"]);
  const another = makeBootstrap(5001, "profile");
  assert.notEqual(another.desktopReadinessSecret, bootstrap.desktopReadinessSecret);
  assert.notEqual(another.desktopBootstrapToken, bootstrap.desktopBootstrapToken);
  const broken = async (url, options) =>
    new URL(url).pathname === "/oauth/token"
      ? new Response("malformed response with a private credential")
      : fetcher(url, options);
  await assert.rejects(
    bootstrapLocalSession("http://127.0.0.1:5001", bootstrap, broken, () => null),
    { message: "The local server returned an invalid session." },
  );
});

test("a mismatched readiness proof never receives the bootstrap credential", async () => {
  const seen = [];
  const fetcher = async (url) => {
    seen.push(new URL(url).pathname);
    return new Response("forged");
  };
  await assert.rejects(
    bootstrapLocalSession(
      "http://127.0.0.1:5001",
      makeBootstrap(5001, "test"),
      fetcher,
      () => null,
    ),
    /identity/,
  );
  assert.deepEqual(seen, ["/.well-known/t3/desktop-readiness"]);
});

test("only the explicit profile or desktop default determines the managed home", () => {
  const clean = childEnvironment({
    T3_NATIVE_SESSION_TOKEN: "secret",
    T3_NATIVE_SERVER_URL: "https://remote",
    T3CODE_DEV_AUTH_TOKEN: "fixture",
    T3CODE_PORT: "99",
    T3CODE_HOST: "0.0.0.0",
    PATH: "path",
  });
  assert.equal(clean.T3_NATIVE_SESSION_TOKEN, undefined);
  assert.equal(clean.T3CODE_DEV_AUTH_TOKEN, undefined);
  assert.equal(clean.T3CODE_PORT, undefined);
  assert.equal(clean.T3CODE_HOST, undefined);
  assert.equal(clean.PATH, "path");
  assert.equal(makeBootstrap(8000, "isolated").t3Home, "isolated");
  const paths = serverPaths(new URL("./desktop-runtime/backend.mjs", import.meta.url));
  assert.match(
    paths.packaged,
    /desktop-runtime[\\/]server[\\/]apps[\\/]server[\\/]dist[\\/]bin\.mjs$/,
  );
});
