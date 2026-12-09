import { RegistryContext } from "@effect/atom-react";
import {
  AuthDiagnosticsReadScope,
  USAGE_CONTRACT_VERSION,
  UsageSummary,
  type UsageSummaryInput,
} from "@t3tools/contracts";
import { Schema } from "effect";
import { AsyncResult, Atom, AtomRegistry } from "effect/reactivity";
import { describe, expect, it, vi } from "vite-plus/test";

import { render } from "../../test/render";
import { USAGE_BACKGROUND_REFRESH_MS, useUsage } from "./usage";

const state = vi.hoisted(() => ({
  summaries: new Map<string, Atom.Writable<AsyncResult.AsyncResult<UsageSummary, Error>>>(),
  refreshCalls: 0,
}));

vi.mock("./presentation", async () => ({
  environmentPresentations: {
    presentationsAtom: (await import("effect/reactivity")).Atom.make(
      new Map([
        ["local", { connection: { phase: "connected" }, entry: { target: { label: "Local" } } }],
      ]),
    ),
  },
}));
vi.mock("./session", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./session")>()),
  environmentSession: {
    sessionStateAtom: () =>
      Atom.make(AsyncResult.success({ authenticated: true, scopes: [AuthDiagnosticsReadScope] })),
  },
  readEnvironmentScope: () => true,
}));
vi.mock("./server", () => ({
  serverEnvironment: {
    usageSummary: ({ input }: { readonly input: UsageSummaryInput }) =>
      state.summaries.get(input.sinceDay),
    usageModelFilterAtom: () => Atom.make(undefined),
    configValueAtom: () => Atom.make(null),
  },
}));
vi.mock("@t3tools/client-runtime/state/usage", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@t3tools/client-runtime/state/usage")>()),
  refreshUsage: vi.fn(async () => {
    state.refreshCalls += 1;
  }),
}));

const decodeSummary = Schema.decodeSync(UsageSummary);
const makeSummary = (sinceDay: string, costUsd: number) =>
  decodeSummary({
    contractVersion: USAGE_CONTRACT_VERSION,
    readAt: "2026-11-30T00:00:00.000Z",
    timeZone: "UTC",
    sinceDay,
    untilDay: "2026-11-30",
    buckets: [
      {
        day: "2026-11-25",
        provider: "claude",
        model: "claude-fable-5",
        totals: {
          uncachedInputTokens: 1000,
          cachedInputTokens: 0,
          cacheCreationTokens: 0,
          outputTokens: 0,
          reasoningTokens: 0,
        },
        costUsd,
        cacheSavingsUsd: 0,
        costSource: "modelPriced",
        records: 1,
        unpricedRecords: 0,
        sessions: 1,
      },
    ],
    sources: [
      {
        fingerprint: {
          hostId: "host",
          provider: "claude",
          resolvedHomePath: "/home",
          volumeId: "",
        },
        status: "ok",
        scannedFiles: 1,
        skippedFiles: 0,
        malformedRecords: 0,
        distinctSessions: 1,
        message: null,
      },
    ],
    pricing: { status: "fresh", source: "test", fetchedAt: null, knownModels: 1 },
    scanDurationMs: 0,
  });

const makeWindow = (sinceDay: string) =>
  ({ sinceDay, untilDay: "2026-11-30", timeZone: "UTC" }) as UsageSummaryInput;

function UsageProbe({
  input,
  backgroundRefresh = false,
}: {
  readonly input: UsageSummaryInput;
  readonly backgroundRefresh?: boolean;
}) {
  const { shown, isPending } = useUsage(input, null, undefined, { backgroundRefresh });
  return (
    <div>
      <span data-testid="pending">{String(isPending)}</span>
      <span data-testid="cost">{shown ? String(shown.merged.costUsd) : "none"}</span>
    </div>
  );
}

describe("useUsage Effect-atom optimization", () => {
  it("retains last answered usage across remounts and window transitions", async () => {
    state.summaries.clear();
    const weekAtom = Atom.make<AsyncResult.AsyncResult<UsageSummary, Error>>(
      AsyncResult.success(makeSummary("2026-11-24", 12)),
    ).pipe(Atom.keepAlive);
    const monthAtom = Atom.make<AsyncResult.AsyncResult<UsageSummary, Error>>(
      AsyncResult.initial(true),
    ).pipe(Atom.keepAlive);
    state.summaries.set("2026-11-24", weekAtom);
    state.summaries.set("2026-11-01", monthAtom);

    const registry = AtomRegistry.make();
    const wrap = (input: UsageSummaryInput) => (
      <RegistryContext.Provider value={registry}>
        <UsageProbe input={input} />
      </RegistryContext.Provider>
    );

    await using screen = await render(wrap(makeWindow("2026-11-24")));
    await expect.element(screen.getByTestId("cost")).toHaveTextContent("12");

    // Switching to loading month keeps week cost (12) instead of flashing "none"
    await screen.rerender(wrap(makeWindow("2026-11-01")));
    await expect.element(screen.getByTestId("cost")).toHaveTextContent("12");
    await expect.element(screen.getByTestId("pending")).toHaveTextContent("true");

    // Unmount and remount while month is still pending -> retained 12 is still shown immediately
    await screen.unmount();
    await using reopened = await render(wrap(makeWindow("2026-11-01")));
    await expect.element(reopened.getByTestId("cost")).toHaveTextContent("12");

    // Resolve month -> updates to 45
    registry.set(monthAtom, AsyncResult.success(makeSummary("2026-11-01", 45)));
    await expect.element(reopened.getByTestId("cost")).toHaveTextContent("45");
    await expect.element(reopened.getByTestId("pending")).toHaveTextContent("false");
  });

  it("refreshes in the background every 5s only while mounted", async () => {
    vi.useFakeTimers();
    try {
      state.summaries.clear();
      state.refreshCalls = 0;
      const weekAtom = Atom.make<AsyncResult.AsyncResult<UsageSummary, Error>>(
        AsyncResult.success(makeSummary("2026-11-24", 10)),
      ).pipe(Atom.keepAlive);
      state.summaries.set("2026-11-24", weekAtom);

      const registry = AtomRegistry.make();
      await using screen = await render(
        <RegistryContext.Provider value={registry}>
          <UsageProbe input={makeWindow("2026-11-24")} backgroundRefresh />
        </RegistryContext.Provider>,
      );

      await expect.element(screen.getByTestId("cost")).toHaveTextContent("10");
      expect(state.refreshCalls).toBe(0);

      await vi.advanceTimersByTimeAsync(USAGE_BACKGROUND_REFRESH_MS + 100);
      expect(state.refreshCalls).toBe(1);

      // Unmount (usage screen closed) -> no more background refreshes
      await screen.unmount();
      await vi.advanceTimersByTimeAsync(USAGE_BACKGROUND_REFRESH_MS * 3);
      expect(state.refreshCalls).toBe(1);
    } finally {
      vi.useRealTimers();
    }
  });
});
