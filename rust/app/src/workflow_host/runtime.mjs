import * as ConfigProvider from "effect/ConfigProvider";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as ManagedRuntime from "effect/ManagedRuntime";
import { Digest, SecureRandom } from "effect/crypto";
import * as SqlClient from "effect/sql/SqlClient";
import { DEFAULT_WORKFLOW_SKIPPED_RUNS_KEPT } from "@t3tools/contracts";
import * as MilestoneHub from "../../../../apps/server/src/milestones/MilestoneHub.ts";
import * as api from "../../../../apps/server/src/workflows/api.ts";
import {
  WorkflowAgentError,
  WorkflowAgents,
} from "../../../../apps/server/src/workflows/WorkflowAgents.ts";
import * as WorkflowEngine from "../../../../apps/server/src/workflows/WorkflowEngine.ts";
import { engineTag } from "../../../../apps/server/src/workflows/workflow.ts";
import { Workflows } from "../../../../apps/server/src/workflows/Workflows.ts";
import * as WorkflowStore from "../../../../apps/server/src/workflows/WorkflowStore.ts";
import { database } from "./sqlite.mjs";

const refuseAgent = () =>
  Effect.fail(
    new WorkflowAgentError({
      reason:
        "Agent activities require the T3 workflow agent service, which is unavailable in the standalone host.",
      final: true,
    }),
  );

async function boot(files) {
  const { Effect, Schema, Option, Duration, Schedule, ...t3 } = api;
  const registered = new Set();
  let loading = true;
  globalThis.T3 = Object.freeze({
    ...t3,
    workflow(...args) {
      if (!loading) throw new Error("T3.workflow must be called while loading a definition");
      const definition = t3.workflow(...args);
      registered.add(definition);
      return definition;
    },
  });
  Object.assign(globalThis, { Effect, Schema, Option, Duration, Schedule });
  try {
    for (const file of files) {
      const { default: exported } = await import(/* @vite-ignore */ file);
      const listed = exported === undefined ? [] : Array.isArray(exported) ? exported : [exported];
      if (listed.some((definition) => !registered.has(definition))) {
        throw new Error(file + " exports a value that T3.workflow did not register");
      }
    }
  } finally {
    loading = false;
  }
  const definitions = [...registered];
  const tags = new Set();
  for (const definition of definitions) {
    const tag = engineTag(definition);
    if (tags.has(tag)) throw new Error(tag + " is defined twice");
    if (definition.triggers.length > 0) {
      throw new Error(tag + " declares triggers that require the T3 server trigger service");
    }
    tags.add(tag);
  }

  // Check the run versions and activities before the cluster starts its recovery sweeps.
  await checkJournal(tags);

  const engine = ManagedRuntime.make(
    WorkflowEngine.layer(
      definitions,
      WorkflowStore.layer,
      Effect.succeed(DEFAULT_WORKFLOW_SKIPPED_RUNS_KEPT),
    ).pipe(
      Layer.provide(MilestoneHub.layer),
      Layer.provide(
        Layer.succeed(WorkflowAgents, {
          start: refuseAgent,
          interrupt: refuseAgent,
          result: refuseAgent,
        }),
      ),
      Layer.provide([Digest.layerWebCrypto, SecureRandom.layerWebCrypto]),
      Layer.provide(ConfigProvider.layer(ConfigProvider.fromUnknown({}))),
      Layer.provide(database),
    ),
  );
  await engine.runPromise(Workflows);
  const call = (request) =>
    engine.runPromise(
      Effect.gen(function* () {
        const workflows = yield* Workflows;
        switch (request.action) {
          case "start":
            return yield* workflows.start(request.workflow, request.input, {
              idempotencyKey: request.idempotencyKey,
            });
          case "withdraw":
            return {
              withdrawal: yield* workflows.withdraw(request.runId, request.wait, {
                by: request.by,
                reason: request.reason,
              }),
            };
          case "cancel":
            yield* workflows.cancel(request.runId, request.reason);
            return {};
          case "resume":
            yield* workflows.resume(request.runId);
            return {};
          case "signal": {
            const delivery = yield* workflows.signal(request.address, request.value, {
              id: request.signalId,
            });
            return delivery === "already_delivered"
              ? { delivery: "delivered", alreadyDelivered: true }
              : { delivery };
          }
        }
        throw new Error("Unknown workflow action");
      }),
    );
  globalThis.workflowHostCall = async (input) => JSON.stringify(await call(JSON.parse(input)));
  globalThis.workflowHostClose = async () => {
    await engine.dispose();
    return "";
  };
  return "";
}

function checkJournal(tags) {
  return Effect.runPromise(
    Effect.gen(function* () {
      const sql = yield* SqlClient.SqlClient;
      const rows = yield* sql`
      SELECT DISTINCT engine_tag FROM workflow_runs WHERE ended_at IS NULL
    `;
      for (const { engine_tag } of rows) {
        if (!tags.has(engine_tag)) {
          throw new Error("Workflow journal requires a compatible definition for " + engine_tag);
        }
      }
      const [active] = yield* sql`
      SELECT EXISTS(
        SELECT 1 FROM workflow_steps s JOIN workflow_runs r ON r.run_id = s.run_id
        WHERE (s.kind = 'agent' OR s.thread_id IS NOT NULL) AND s.status = 'running'
          AND (r.ended_at IS NULL OR r.status = 'cancelled')
      ) AS present
    `;
      if (active.present)
        throw new Error(
          "Workflow journal requires an executor that can recover active agent turns",
        );
    }).pipe(Effect.provide(database)),
  );
}

const files = JSON.parse(globalThis.workflowHostFiles);
delete globalThis.workflowHostFiles;
globalThis.workflowHostReady = boot(files);
