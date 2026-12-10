import { DEFAULT_WORKFLOW_SKIPPED_RUNS_KEPT } from "@t3tools/contracts";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";

import * as ServerSettings from "../serverSettings.ts";
import type { WorkflowDefinition } from "./workflow.ts";
import * as WorkflowEngine from "./WorkflowEngine.ts";
import * as WorkflowStore from "./WorkflowStore.ts";

export const layer = (
  definitions: ReadonlyArray<WorkflowDefinition>,
  store: typeof WorkflowStore.layer = WorkflowStore.layer,
) =>
  Layer.unwrap(
    Effect.map(Effect.serviceOption(ServerSettings.ServerSettingsService), (settings) =>
      WorkflowEngine.layer(
        definitions,
        store,
        Option.match(settings, {
          onNone: () => Effect.succeed(DEFAULT_WORKFLOW_SKIPPED_RUNS_KEPT),
          onSome: (service) =>
            service.getSettings.pipe(
              Effect.map((current) => current.workflowSkippedRunsKept),
              Effect.orElseSucceed(() => DEFAULT_WORKFLOW_SKIPPED_RUNS_KEPT),
            ),
        }),
      ),
    ),
  );
