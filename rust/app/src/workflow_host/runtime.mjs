import * as ConfigProvider from "effect/ConfigProvider";
import * as Clock from "effect/Clock";
import * as Duration from "effect/Duration";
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

const hostAgent = globalThis.workflowHostAgent;
delete globalThis.workflowHostAgent;
const agent = (action, input) =>
  Effect.try({
    try: () => JSON.parse(hostAgent(action, JSON.stringify(input))),
    catch: (error) => new WorkflowAgentError({ reason: String(error.message ?? error) }),
  });

const agents = WorkflowAgents.of({
  start: (input) => agent("start", input),
  interrupt: (target) => agent("interrupt", target),
  result: Effect.fnUntraced(function* (turn, options) {
    const quiet = options?.quiet;
    let quietSince;
    let lastOrdinal;
    while (true) {
      const result = yield* agent("result", { ...turn, waitForOutput: quiet !== undefined });
      if (result !== null) {
        const { pendingOutput, ...settled } = result;
        if (pendingOutput === undefined) return settled;
        const now = yield* Clock.currentTimeMillis;
        if (pendingOutput.active) {
          quietSince = undefined;
        } else {
          if (quietSince === undefined || pendingOutput.ordinal !== lastOrdinal) quietSince = now;
          if (now - quietSince >= Duration.toMillis(quiet)) return settled;
        }
        lastOrdinal = pendingOutput.ordinal;
      }
      yield* Effect.sleep(250);
    }
  }),
});

function install() {
  const { Effect, Schema, Option, Duration, Schedule, ...t3 } = api;
  const state = { registered: new Set(), owner: new Map(), file: undefined, loading: true };
  globalThis.T3 = Object.freeze({
    ...t3,
    workflow(...args) {
      if (!state.loading) throw new Error("T3.workflow must be called while loading a definition");
      const definition = t3.workflow(...args);
      state.registered.add(definition);
      state.owner.set(definition, state.file);
      return definition;
    },
  });
  Object.assign(globalThis, { Effect, Schema, Option, Duration, Schedule });
  return state;
}

async function importFile(state, file) {
  state.file = file;
  const { default: exported } = await import(/* @vite-ignore */ file);
  const listed = exported === undefined ? [] : Array.isArray(exported) ? exported : [exported];
  if (listed.some((definition) => !state.registered.has(definition))) {
    throw new Error(file + " exports a value that T3.workflow did not register");
  }
}

// Schedules and hooks run in the engine. Issues and pull requests need a forge it lacks here.
function refuseForgeTrigger(definition) {
  const opened = definition.triggers.find(
    (trigger) => trigger.kind === "issues" || trigger.kind === "pullRequests",
  );
  if (opened !== undefined) {
    throw new Error(
      engineTag(definition) +
        " declares a " +
        opened.kind +
        " trigger, which needs the T3 server's forge",
    );
  }
}

/** Loads each file on its own, without an engine: what it defines, or why it does not load. */
async function check(files) {
  const state = install();
  const checked = {};
  for (const file of files) {
    try {
      await importFile(state, file);
      const mine = [...state.registered].filter(
        (definition) => state.owner.get(definition) === file,
      );
      mine.forEach(refuseForgeTrigger);
      checked[file] = { workflows: mine.map(engineTag) };
    } catch (error) {
      checked[file] = {
        problem: String(error?.message ?? error),
        stack: String(error?.stack ?? ""),
      };
    }
  }
  state.loading = false;
  return JSON.stringify(checked);
}

async function boot(files) {
  const state = install();
  try {
    for (const file of files) await importFile(state, file);
  } finally {
    state.loading = false;
  }
  const definitions = [...state.registered];
  const tags = new Set();
  for (const definition of definitions) {
    const tag = engineTag(definition);
    if (tags.has(tag)) throw new Error(tag + " is defined twice");
    refuseForgeTrigger(definition);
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
      Layer.provide(Layer.succeed(WorkflowAgents, agents)),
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
          case "answer":
            yield* workflows.answer(request.runId, request.name, request.value, request.answeredBy);
            return {};
          case "hooks":
            return { hooks: yield* workflows.hooks };
          case "deliver":
            return yield* workflows
              .deliver({ hookId: request.hookId, token: request.token, request: request.request })
              .pipe(
                Effect.map((started) =>
                  Option.isSome(started) ? { runId: started.value.runId } : { notFound: true },
                ),
                Effect.catch((error) =>
                  error._tag === "WorkflowInputError"
                    ? Effect.succeed({ invalid: error.problem })
                    : error._tag === "WorkflowHookBusyError"
                      ? Effect.succeed({ busy: true })
                      : Effect.fail(error),
                ),
              );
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
        WHERE s.thread_id IS NOT NULL AND s.status = 'running'
          AND (r.ended_at IS NULL OR r.status = 'cancelled')
          AND (s.environment_id IS NOT NULL OR NOT EXISTS(
            SELECT 1 FROM native_provider_jobs j JOIN orchestration_v2_projection_runs p
              USING (thread_id, run_id)
            WHERE j.thread_id = s.thread_id AND j.run_id = s.turn_id
          ))
      ) AS present
    `;
      if (active.present)
        throw new Error(
          "Workflow journal contains active agent turns outside the native provider queue",
        );
    }).pipe(Effect.provide(database)),
  );
}

const files = JSON.parse(globalThis.workflowHostFiles);
delete globalThis.workflowHostFiles;
globalThis.workflowHostReady = globalThis.workflowHostCheck === true ? check(files) : boot(files);
