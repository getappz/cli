import * as Mac from "effect/crypto/Mac";
import * as Effect from "effect/Effect";
import * as Base64Url from "effect/encoding/Base64Url";
import * as Result from "effect/Result";
import { loadRustAddon } from "../rustAddon.ts";

import * as ServerSecretStore from "./ServerSecretStore.ts";

/** HMAC-SHA256 signatures over UTF-8 payloads, as unpadded base64url. */
export interface PayloadSigner<E = never> {
  readonly sign: (payload: string) => Effect.Effect<string, E>;
  readonly verify: (payload: string, signature: string) => Effect.Effect<boolean, E>;
}

const utf8 = (value: string) => new TextEncoder().encode(value);

type CheckedEnvelope =
  | { readonly status: "Verified"; readonly payload: string }
  | { readonly status: "Malformed" | "InvalidSignature" };

function openToken(signer: PayloadSigner, token: string): Effect.Effect<CheckedEnvelope> {
  const [payload, signature] = token.split(".", 2);
  if (!payload || !signature) return Effect.succeed({ status: "Malformed" });
  return signer
    .verify(payload, signature)
    .pipe(
      Effect.map((valid) =>
        valid ? { status: "Verified", payload } : { status: "InvalidSignature" },
      ),
    );
}

const nativeSession = loadRustAddon<{
  SessionMac?: new (secret: Uint8Array) => {
    sign(payload: Uint8Array): string;
    verify(payload: Uint8Array, tag: Uint8Array): boolean;
    openToken?(token: string): CheckedEnvelope | { readonly status: "Compatibility" };
  };
}>("T3CODE_RUST_SESSION_AUTH", "RUST_ANYTHING_UNIT_SESSION_AUTH", [], "websocket_ticket_rs.node");

const fromKey = <E>(mac: Mac.Mac["Service"], key: Effect.Effect<Mac.Key, E>): PayloadSigner<E> => ({
  sign: (payload) =>
    key.pipe(
      Effect.flatMap((loaded) => mac.sign(loaded, utf8(payload)).pipe(Effect.orDie)),
      Effect.map(Base64Url.encode),
    ),
  verify: (payload, signature) => {
    const tag = Base64Url.decode(signature);
    return Result.isFailure(tag)
      ? Effect.succeed(false)
      : key.pipe(
          Effect.flatMap((loaded) =>
            mac.verify(loaded, tag.success, utf8(payload)).pipe(Effect.orDie),
          ),
        );
  },
});

/** A signer for secret bytes the caller already holds. */
export const fromSecret = Effect.fn("PayloadSigner.fromSecret")(function* (secret: Uint8Array) {
  const mac = yield* Mac.Mac;
  const key = yield* Mac.key(Mac.hmacSha256, secret).pipe(Effect.orDie);
  return fromKey(mac, Effect.succeed(key));
});

/** Only the session authority imports its key into the bundled in-process signer. */
export const fromSessionSecret = Effect.fn("PayloadSigner.fromSessionSecret")(function* (
  secret: Uint8Array,
) {
  if (typeof nativeSession?.SessionMac !== "function") {
    const signer = yield* fromSecret(secret);
    return { ...signer, openToken: (token: string) => openToken(signer, token) };
  }
  const mac = new nativeSession.SessionMac(secret);
  const signer = {
    sign: (payload) => Effect.sync(() => mac.sign(utf8(payload))),
    verify: (payload, signature) =>
      Effect.sync(() => {
        const tag = Base64Url.decode(signature);
        return Result.isSuccess(tag) && mac.verify(utf8(payload), tag.success);
      }),
  } satisfies PayloadSigner;
  return {
    ...signer,
    openToken: (token: string) =>
      Effect.suspend(() => {
        const result = mac.openToken?.(token);
        return result && result.status !== "Compatibility"
          ? Effect.succeed(result)
          : openToken(signer, token);
      }),
  };
});

/** A signer keyed by a named server secret, loaded on first use so store failures reach callers. */
export const make = Effect.fn("PayloadSigner.make")(function* (secretName: string) {
  const secrets = yield* ServerSecretStore.ServerSecretStore;
  const mac = yield* Mac.Mac;
  let key: Mac.Key | undefined;
  const loadKey = Effect.suspend(() =>
    key !== undefined
      ? Effect.succeed(key)
      : secrets.getOrCreateRandom(secretName, 32).pipe(
          Effect.flatMap((bytes) => Mac.key(Mac.hmacSha256, bytes).pipe(Effect.orDie)),
          Effect.tap((loaded) =>
            Effect.sync(() => {
              key = loaded;
            }),
          ),
        ),
  );
  return fromKey(mac, loadKey);
});
