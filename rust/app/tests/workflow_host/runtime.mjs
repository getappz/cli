import * as ConfigProvider from "effect/ConfigProvider";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Semaphore from "effect/Semaphore";
import * as Stream from "effect/Stream";
import { ClusterWorkflowEngine, SingleRunner } from "effect/cluster";
import { Digest } from "effect/crypto";
import * as Reactivity from "effect/reactivity/Reactivity";
import * as SqlClient from "effect/sql/SqlClient";
import { SqlError, UnknownError } from "effect/sql/SqlError";
import * as Statement from "effect/sql/Statement";
import * as MilestoneHub from "../../../../apps/server/src/milestones/MilestoneHub.ts";
import workflows from "../../../../apps/server/src/persistence/Migrations/110_Workflows.ts";
import skippedRuns from "../../../../apps/server/src/persistence/Migrations/113_WorkflowSkippedRuns.ts";
import runIndexes from "../../../../apps/server/src/persistence/Migrations/114_WorkflowRunIndexes.ts";
import runTags from "../../../../apps/server/src/persistence/Migrations/115_WorkflowRunTags.ts";
import mailSender from "../../../../apps/server/src/persistence/Migrations/117_WorkflowMailSender.ts";
import pools from "../../../../apps/server/src/persistence/Migrations/118_WorkflowPools.ts";
import runSubject from "../../../../apps/server/src/persistence/Migrations/119_WorkflowRunSubject.ts";
import openedRunReceipts from "../../../../apps/server/src/persistence/Migrations/122_WorkflowOpenedRunReceipts.ts";
import tagIndex from "../../../../apps/server/src/persistence/Migrations/123_WorkflowRunTagIndex.ts";
import * as api from "../../../../apps/server/src/workflows/api.ts";
import {
  layerEngineLink,
  layerKeyValues,
} from "../../../../apps/server/src/workflows/stepServices.ts";
import { engineWorkflow, layerDefinition } from "../../../../apps/server/src/workflows/workflow.ts";
import * as WorkflowStore from "../../../../apps/server/src/workflows/WorkflowStore.ts";

const query = (sql, params, values) =>
  Effect.flatMap(SqlClient.SafeIntegers, (safe) =>
    Effect.try({
      try: () => {
        const [columns, rows] = JSON.parse(
          globalThis.workflowProbeSql(
            sql,
            JSON.stringify(
              params.map((value) => {
                if (typeof value === "bigint") return { integer: String(value) };
                if (value instanceof Uint8Array) return { blob: [...value] };
                if (typeof value === "boolean") return Number(value);
                if (typeof value === "number" && !Number.isFinite(value)) {
                  throw new Error("Non-finite SQLite parameter");
                }
                return value;
              }),
            ),
            safe,
          ),
          (_, value) => {
            if (typeof value?.integer === "string") return BigInt(value.integer);
            if (Array.isArray(value?.blob)) return Uint8Array.from(value.blob);
            return value;
          },
        );
        return values
          ? rows
          : rows.map((row) => Object.fromEntries(columns.map((name, index) => [name, row[index]])));
      },
      catch: (cause) =>
        new SqlError({ reason: new UnknownError({ cause, message: String(cause) }) }),
    }),
  );

const execute = (sql, params, transform) =>
  Effect.map(query(sql, params, false), (rows) => transform?.(rows) ?? rows);
const executeValues = (sql, params) => query(sql, params, true);
const connection = {
  execute,
  executeRaw: (sql, params) => execute(sql, params),
  executeStream: (sql, params, transform) =>
    Stream.flatMap(Stream.fromEffect(execute(sql, params, transform)), Stream.fromIterable),
  executeUnprepared: execute,
  executeValues,
  executeValuesUnprepared: executeValues,
};
const database = Layer.effect(
  SqlClient.SqlClient,
  SqlClient.make({
    ...SqlClient.makeSqliteAcquirers({
      connection: Effect.succeed(connection),
      isTransaction: globalThis.workflowProbeInTransaction,
      semaphore: Semaphore.makeUnsafe(1),
    }),
    compiler: Statement.makeCompilerSqlite(),
    driver: "sqlite",
    spanAttributes: [["db.system.name", "sqlite"]],
    releaseSavepoint: (name) => `RELEASE SAVEPOINT ${name}`,
  }),
).pipe(Layer.provide(Reactivity.layer));

async function run() {
  const { Effect, Schema, Option, Duration, Schedule, ...t3 } = api;
  const registered = new Set();
  let loading = true;
  globalThis.T3 = {
    ...t3,
    workflow(...args) {
      if (!loading) throw new Error("T3.workflow must be called while loading the definition");
      const definition = t3.workflow(...args);
      registered.add(definition);
      return definition;
    },
  };
  Object.assign(globalThis, { Effect, Schema, Option, Duration, Schedule });
  let exported;
  try {
    // The Rust resolver evaluates this URL and its imports at runtime.
    exported = (await import(/* @vite-ignore */ globalThis.workflowDefinitionPath)).default;
  } finally {
    loading = false;
  }
  const listed = exported === undefined ? [] : Array.isArray(exported) ? exported : [exported];
  if (listed.some((definition) => !registered.has(definition))) {
    throw new Error("The default export contains a value that T3.workflow did not register");
  }
  if (registered.size !== 1) throw new Error("The host probe needs one workflow definition");
  const [definition] = registered;
  const engine = engineWorkflow(definition);
  const decodePayload = Schema.decodeEffect(Schema.toCodecJson(definition.payload));
  const cluster = ClusterWorkflowEngine.layer.pipe(
    Layer.provide(SingleRunner.layer({ runnerStorage: "sql" })),
    Layer.provide(Digest.layerWebCrypto),
    Layer.provide(ConfigProvider.layer(ConfigProvider.fromUnknown({}))),
    Layer.provide(Layer.succeed(SqlClient.SafeIntegers, true)),
  );
  const services = layerDefinition(definition, engine).pipe(
    Layer.provide(
      Layer.mergeAll(
        WorkflowStore.layer.pipe(Layer.provide(MilestoneHub.layer)),
        layerKeyValues,
        layerEngineLink,
      ),
    ),
    Layer.provideMerge(cluster),
  );
  return Effect.runPromise(
    Effect.gen(function* () {
      yield* Effect.all(
        [
          workflows,
          skippedRuns,
          runIndexes,
          runTags,
          mailSender,
          pools,
          runSubject,
          openedRunReceipts,
          tagIndex,
        ],
        { discard: true },
      );
      return yield* Effect.gen(function* () {
        const input = { name: "embedded" };
        yield* decodePayload(input);
        const sql = yield* SqlClient.SqlClient;
        const integer = 9_007_199_254_740_993n;
        const [roundTrip] = yield* sql`SELECT ${integer} AS value`.pipe(
          Effect.provideService(SqlClient.SafeIntegers, true),
        );
        if (roundTrip.value !== integer) throw new Error("SQLite lost a signed 64-bit value");
        const outcome = yield* engine.execute({ idempotencyKey: "host-probe", input });
        const [run] = yield* sql`SELECT status, engine_tag, result_json FROM workflow_runs`;
        const steps = yield* sql`SELECT name, status, attempts FROM workflow_steps ORDER BY name`;
        const [cleanup] =
          yield* sql`SELECT value_json FROM workflow_store WHERE key = 'host/cleanup'`;
        const [journal] = yield* sql`SELECT count(*) AS messages FROM cluster_messages`;
        return JSON.stringify({ outcome, run, steps, cleanup, journal });
      }).pipe(Effect.provide(services));
    }).pipe(Effect.provide(database)),
  );
}

globalThis.workflowProbeResult = run();
