import {
  ProviderSessionId,
  ProviderThreadId,
  ThreadId,
  TurnItemId,
  type OrchestrationV2ProviderThread,
  type OrchestrationV2TurnItem,
} from "@t3tools/contracts";
import { assert, it } from "@effect/vitest";
import * as IdAllocator from "@t3tools/provider-core/server/IdAllocator";
import type * as ProviderAdapter from "@t3tools/provider-core/server/ProviderAdapter";
import * as DateTime from "effect/DateTime";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";

import * as EventSink from "../orchestration-v2/EventSink.ts";
import * as ProviderSessionManager from "../orchestration-v2/ProviderSessionManager.ts";
import * as ThreadManagementService from "../orchestration-v2/ThreadManagementService.ts";
import * as McpSignIn from "./McpSignIn.ts";

it.effect(
  "records successful sign-in on existing notices for the same provider thread and server",
  () =>
    Effect.gen(function* () {
      const now = yield* DateTime.now;
      const threadId = ThreadId.make("thread");
      const providerThreadId = ProviderThreadId.make("provider-thread");
      const providerSessionId = ProviderSessionId.make("session");
      const input = { threadId, providerThreadId, server: "notion" };
      const item: Extract<OrchestrationV2TurnItem, { type: "system_notice" }> = {
        id: TurnItemId.make("notice"),
        threadId,
        runId: null,
        nodeId: null,
        providerThreadId,
        providerTurnId: null,
        nativeItemRef: null,
        parentItemId: null,
        ordinal: 0,
        status: "completed",
        title: null,
        startedAt: null,
        completedAt: null,
        updatedAt: now,
        type: "system_notice",
        message: "The MCP server needs a sign-in.",
        mcpSignIn: { server: "notion" },
      };
      const items: OrchestrationV2TurnItem[] = [
        item,
        { ...item, id: TurnItemId.make("other-server"), mcpSignIn: { server: "other" } },
        {
          ...item,
          id: TurnItemId.make("other-provider"),
          providerThreadId: ProviderThreadId.make("other-provider"),
        },
        { ...item, id: TurnItemId.make("later"), updatedAt: DateTime.addDuration(now, 1) },
      ];
      const updated: OrchestrationV2TurnItem[] = [];
      let authorizationUrl: string | null = "https://example.test/authorize";
      const layer = McpSignIn.layer.pipe(
        Layer.provide(
          Layer.mergeAll(
            IdAllocator.layer,
            Layer.mock(EventSink.EventSinkV2)({
              write: ({ events }) =>
                Effect.sync(() => {
                  for (const event of events) {
                    if (event.type === "turn-item.updated") {
                      updated.push(event.payload);
                      const index = items.findIndex((item) => item.id === event.payload.id);
                      items[index] = event.payload;
                    }
                  }
                  return [];
                }),
            }),
            Layer.mock(ThreadManagementService.ThreadManagementService)({
              getThreadRecords: () =>
                Effect.succeed({
                  providerThreads: [
                    { id: providerThreadId, providerSessionId } as OrchestrationV2ProviderThread,
                  ],
                  turnItems: items,
                } as never),
            }),
            Layer.mock(ProviderSessionManager.ProviderSessionManagerV2)({
              get: () =>
                Effect.succeedSome({
                  mcpSignIn: {
                    start: () => Effect.sync(() => ({ authorizationUrl })),
                    complete: () => Effect.void,
                  },
                } as unknown as ProviderAdapter.ProviderAdapterV2SessionRuntime),
            }),
          ),
        ),
      );

      yield* Effect.gen(function* () {
        const signIn = yield* McpSignIn.McpSignIn;
        yield* signIn.start(input);
        assert.deepEqual(updated, []);
        yield* signIn.complete({ ...input, callbackUrl: "http://localhost/callback" });
        assert.deepEqual(
          updated.map((item) => item.id),
          [item.id],
        );
        assert.deepInclude(updated[0], { mcpSignIn: { server: "notion", signedIn: true } });

        // Checking the restored connection also resolves a notice, without an OAuth flow.
        authorizationUrl = null;
        items[0] = item;
        updated.length = 0;
        yield* signIn.start(input);
        assert.deepEqual(
          updated.map((item) => item.id),
          [item.id],
        );
        assert.deepInclude(updated[0], { mcpSignIn: { server: "notion", signedIn: true } });
        yield* signIn.start(input);
        assert.lengthOf(updated, 1);
      }).pipe(Effect.provide(layer));
    }),
);
