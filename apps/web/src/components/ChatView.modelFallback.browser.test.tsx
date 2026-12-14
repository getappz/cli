import { scopeProjectRef } from "@t3tools/client-runtime/environment";
import { createMemoryHistory } from "@tanstack/react-router";
import { ORCHESTRATION_V2_WS_METHODS, ThreadId, ProviderInstanceId } from "@t3tools/contracts";
import { DEFAULT_CLIENT_SETTINGS } from "@t3tools/contracts/settings";
import type * as Context from "effect/Context";
import { expect, it, vi } from "vite-plus/test";
import { page, userEvent } from "vite-plus/test/browser";

import { AppRoot } from "~/AppRoot";
// The route loads ChatView lazily, and its first transform (React Compiler over ~4k lines)
// takes 6-11s; importing it here keeps that out of the test's timeout.
import "~/components/ChatView";
import { __setClientSettingsForTests } from "~/hooks/useSettings";
import { getRouter } from "~/router";
import {
  ENVIRONMENT_ID,
  installFakeEnvironment,
  CODEX_PROVIDER,
  PROJECT_ID,
  answerRpc,
  type FakeDriver,
} from "../../test/fakeEnvironment";
import * as Effect from "effect/Effect";
import { DraftId, useComposerDraftStore } from "~/composerDraftStore";
import { render } from "../../test/render";

// The socket is the only fake layer.
vi.mock("../../../../packages/client-runtime/src/connection/driver.ts", async (importOriginal) => {
  const [actual, { fakeDriver }, Layer] = await Promise.all([
    importOriginal<{ readonly ConnectionDriver: Context.Key<unknown, FakeDriver> }>(),
    import("../../test/fakeEnvironment"),
    import("effect/Layer"),
  ]);
  return { ...actual, layer: Layer.succeed(actual.ConnectionDriver, fakeDriver) };
});

vi.mock(import("~/rpc/requestLatencyState"), async (original) => ({
  ...(await original()),
  trackRpcRequestSent: () => {},
}));

it("launches an exhausted default through auto but preserves an explicit browser model pick", async () => {
  const selection = {
    instanceId: ProviderInstanceId.make("codex"),
    model: "gpt-5.4",
    options: [{ id: "reasoningEffort", value: "high" }],
  };
  using _environment = installFakeEnvironment([], {
    providers: [
      {
        ...CODEX_PROVIDER,
        usageLimits: {
          checkedAt: "2026-12-14T00:00:00.000Z",
          windows: [{ id: "primary", kind: "session", label: "Session", usedPercent: 100 }],
        },
      },
    ],
    settings: { defaultModelSelection: selection, fallbackModelSelection: null },
  });
  __setClientSettingsForTests({
    ...DEFAULT_CLIENT_SETTINGS,
    onboardingCompletedAt: "2026-01-01T00:00:00.000Z",
  });
  const calls: unknown[] = [];
  using _launch = answerRpc(ORCHESTRATION_V2_WS_METHODS.launchThread, (input: unknown) => {
    calls.push(input);
    return Effect.never;
  });
  const draftId = DraftId.make("draft-quota-auto");
  useComposerDraftStore
    .getState()
    .setProjectDraftThreadId(scopeProjectRef(ENVIRONMENT_ID, PROJECT_ID), draftId, {
      threadId: ThreadId.make("thread-quota-auto"),
    });
  const router = getRouter(createMemoryHistory({ initialEntries: [`/draft/${draftId}`] }));
  await router.load();
  await using _app = await render(<AppRoot router={router} />, { router: false });
  const editor = page.getByTestId("composer-editor");
  await expect.element(editor).toBeVisible();
  await expect.element(page.getByText("render", { exact: true }).first()).toBeVisible();
  await editor.click();
  await userEvent.keyboard("offline default launch{Enter}");
  await vi.waitFor(() => expect(calls).toHaveLength(1));
  expect(calls[0]).toEqual(
    expect.objectContaining({ modelSelection: { instanceId: "codex", model: "auto" } }),
  );

  const explicitId = DraftId.make("draft-quota-explicit");
  useComposerDraftStore
    .getState()
    .setProjectDraftThreadId(scopeProjectRef(ENVIRONMENT_ID, PROJECT_ID), explicitId, {
      threadId: ThreadId.make("thread-quota-explicit"),
    });
  await router.navigate({ href: `/draft/${explicitId}` });
  await expect.element(editor).toBeVisible();
  useComposerDraftStore.getState().setModelSelection(explicitId, selection, { explicit: true });
  await editor.click();
  await userEvent.keyboard("offline explicit launch{Enter}");
  await vi.waitFor(() => expect(calls).toHaveLength(2));
  expect(calls[1]).toEqual(
    expect.objectContaining({ modelSelection: { instanceId: "codex", model: "gpt-5.4" } }),
  );
});
