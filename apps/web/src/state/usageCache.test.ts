import {
  EnvironmentId,
  ProviderDriverKind,
  ProviderInstanceId,
  USAGE_CONTRACT_VERSION,
  UsageSummary,
  type UsageSummaryInput,
} from "@t3tools/contracts";
import { Schema } from "effect";
import { afterEach, beforeEach, describe, expect, it, vi } from "vite-plus/test";

import {
  readCachedUsageSummary,
  readUsageLimitsCache,
  writeCachedUsageLimits,
  writeCachedUsageSummaries,
} from "./usageCache";

let values: Map<string, string>;

beforeEach(() => {
  values = new Map();
  const storage: Pick<Storage, "getItem" | "setItem"> = {
    getItem: (key) => values.get(key) ?? null,
    setItem: (key, value) => {
      values.set(key, value);
    },
  };
  vi.stubGlobal("window", { localStorage: storage });
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const decodeSummary = Schema.decodeSync(UsageSummary);
const envId = EnvironmentId.make("local");

const makeWindow = (sinceDay: string, untilDay: string): UsageSummaryInput => ({
  sinceDay: sinceDay as UsageSummaryInput["sinceDay"],
  untilDay: untilDay as UsageSummaryInput["untilDay"],
  timeZone: "UTC",
  resolution: "day",
});

const makeSummary = (sinceDay: string, untilDay: string, readAt: string) =>
  decodeSummary({
    contractVersion: USAGE_CONTRACT_VERSION,
    readAt,
    timeZone: "UTC",
    sinceDay,
    untilDay,
    buckets: [],
    sources: [],
    pricing: { status: "fresh", source: "test", fetchedAt: null, knownModels: 0 },
    scanDurationMs: 12,
  });

describe("usageCache", () => {
  it("persists and reads usage summaries across day shifts for the same window span", () => {
    const yesterdayWindow = makeWindow("2026-11-01", "2026-11-30");
    const summary = makeSummary("2026-11-01", "2026-11-30", "2026-11-30T10:00:00.000Z");

    writeCachedUsageSummaries([{ environmentId: envId, window: yesterdayWindow, summary }]);

    const todayWindow = makeWindow("2026-11-02", "2026-12-01");
    const cached = readCachedUsageSummary(envId, todayWindow);
    expect(cached?.summary.readAt).toBe("2026-11-30T10:00:00.000Z");
    expect(cached?.window.sinceDay).toBe("2026-11-01");
  });

  it("persists and reads usage limits per environment", () => {
    writeCachedUsageLimits([
      {
        environmentId: envId,
        entry: {
          updatedAt: "2026-12-11T08:30:00.000Z",
          providers: [
            {
              instanceId: ProviderInstanceId.make("codex-main"),
              driver: ProviderDriverKind.make("codex"),
              enabled: true,
              installed: true,
              version: null,
              status: "ready",
              auth: {
                status: "authenticated",
              },
              checkedAt: "2026-12-11T08:30:00.000Z",
              models: [],
              slashCommands: [],
              skills: [],
              usageLimits: {
                checkedAt: "2026-12-11T08:30:00.000Z",
                windows: [
                  {
                    id: "session",
                    kind: "session",
                    label: "5h",
                    usedPercent: 25,
                  },
                ],
              },
            },
          ],
        },
      },
    ]);

    const cache = readUsageLimitsCache();
    expect(cache[envId]?.updatedAt).toBe("2026-12-11T08:30:00.000Z");
    expect(cache[envId]?.providers[0]?.usageLimits?.windows[0]?.usedPercent).toBe(25);
  });

  it("returns empty defaults when stored JSON is invalid", () => {
    values.set("t3code:usage-summary-cache:v1", "not-json");
    values.set("t3code:usage-limits-cache:v1", "{bad");

    expect(readCachedUsageSummary(envId, makeWindow("2026-11-01", "2026-11-30"))).toBeNull();
    expect(readUsageLimitsCache()).toEqual({});
  });
});
