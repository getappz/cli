import { AuthOrchestrationReadScope, PeerLinkName } from "@t3tools/contracts";
import { readOnly } from "@t3tools/shared/nodeSqliteClient";
import * as DateTime from "effect/DateTime";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Schema from "effect/Schema";
import type * as SqlClient from "effect/sql/SqlClient";
import type { AuthenticatedSession } from "../auth/EnvironmentAuth.ts";
import { rpcAuthorizationError } from "../auth/RpcAuthorization.ts";
import { failStorage, type PeerLinks } from "./PeerLinks.ts";

const decodeResult = Schema.decodeUnknownEffect(
  Schema.Union([
    Schema.Struct({
      outcome: Schema.Literal("ok"),
      result: Schema.Struct({ links: Schema.Array(PeerLinkName) }),
    }),
    Schema.Struct({ outcome: Schema.Literal("denied") }),
    Schema.Struct({ outcome: Schema.Literal("legacyExpiry"), expiry: Schema.String }),
    Schema.Struct({ outcome: Schema.Literal("legacyLinks") }),
  ]),
);

export function namesRpc(
  sql: SqlClient.SqlClient,
  session: AuthenticatedSession,
  peerLinks: PeerLinks["Service"],
) {
  const original = peerLinks.names.pipe(Effect.map((links) => ({ links })));
  if (sql.driver !== "rusqlite") return original;
  const denied = rpcAuthorizationError(AuthOrchestrationReadScope);
  if (!session.scopes.includes(AuthOrchestrationReadScope)) return Effect.fail(denied);
  return Effect.gen(function* () {
    // Beyond its original deadline, a bound socket's watcher may have validated a successor.
    // The original RPC path retains that connection-scoped authority and its revocation chain.
    if (session.proofKeyThumbprint || session.method === "dpop-access-token") {
      const now = yield* DateTime.now;
      if (!session.expiresAt || session.expiresAt.epochMilliseconds <= now.epochMilliseconds) {
        return yield* original;
      }
    }
    const rows = yield* sql.unsafe("T3 RPC peerLinks.names", [session.sessionId]);
    const row = yield* decodeResult(rows[0]);
    if (row.outcome === "denied") return yield* denied;
    if (row.outcome === "ok") return row.result;
    if (row.outcome === "legacyExpiry") {
      const expiry = DateTime.make(row.expiry);
      if (
        Option.isNone(expiry) ||
        expiry.value.epochMilliseconds <= (yield* DateTime.now).epochMilliseconds
      )
        return yield* denied;
    }
    return yield* original;
  }).pipe(
    sql.withTransaction,
    readOnly,
    Effect.catchTags({ SqlError: failStorage, SchemaError: failStorage }),
  );
}
