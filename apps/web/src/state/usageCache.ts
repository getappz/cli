import {
  EnvironmentId,
  ServerProvider,
  UsageLimitSourceSnapshot,
  UsageSummary,
  UsageSummaryInput,
} from "@t3tools/contracts";
import * as Schema from "effect/Schema";

import { getLocalStorageItem, setLocalStorageItem } from "../hooks/useLocalStorage";

const USAGE_SUMMARY_CACHE_KEY = "t3code:usage-summary-cache:v1";
const USAGE_LIMITS_CACHE_KEY = "t3code:usage-limits-cache:v1";

const CachedUsageSummaryEntry = Schema.Struct({
  window: UsageSummaryInput,
  summary: UsageSummary,
});
type CachedUsageSummaryEntry = typeof CachedUsageSummaryEntry.Type;

const UsageSummaryCacheSchema = Schema.Record(Schema.String, CachedUsageSummaryEntry);

const CachedUsageLimitsEntry = Schema.Struct({
  updatedAt: Schema.String,
  providers: Schema.Array(ServerProvider),
  usageLimitSources: Schema.optional(Schema.Array(UsageLimitSourceSnapshot)),
});
export type CachedUsageLimitsEntry = typeof CachedUsageLimitsEntry.Type;

const UsageLimitsCacheSchema = Schema.Record(EnvironmentId, CachedUsageLimitsEntry);

function usageSummaryCacheKey(environmentId: EnvironmentId, input: UsageSummaryInput): string {
  const sinceMs = Date.parse(input.sinceDay);
  const untilMs = Date.parse(input.untilDay);
  const daySpan =
    Number.isFinite(sinceMs) && Number.isFinite(untilMs)
      ? Math.max(0, Math.round((untilMs - sinceMs) / 86_400_000))
      : 0;
  return `${environmentId}:${input.resolution ?? "day"}:${daySpan}`;
}

function readSummaryCache(): Record<string, CachedUsageSummaryEntry> {
  try {
    return getLocalStorageItem(USAGE_SUMMARY_CACHE_KEY, UsageSummaryCacheSchema) ?? {};
  } catch {
    return {};
  }
}

export function readCachedUsageSummary(
  environmentId: EnvironmentId,
  input: UsageSummaryInput,
): CachedUsageSummaryEntry | null {
  return readSummaryCache()[usageSummaryCacheKey(environmentId, input)] ?? null;
}

export function writeCachedUsageSummaries(
  entries: ReadonlyArray<{
    readonly environmentId: EnvironmentId;
    readonly window: UsageSummaryInput;
    readonly summary: UsageSummary;
  }>,
): void {
  if (entries.length === 0) return;
  try {
    const next = { ...readSummaryCache() };
    for (const entry of entries) {
      next[usageSummaryCacheKey(entry.environmentId, entry.window)] = {
        window: entry.window,
        summary: entry.summary,
      };
    }
    setLocalStorageItem(USAGE_SUMMARY_CACHE_KEY, next, UsageSummaryCacheSchema);
  } catch {
    // Ignore storage quota or serialization failures; live data remains unaffected.
  }
}

export function readUsageLimitsCache(): Record<string, CachedUsageLimitsEntry> {
  try {
    return getLocalStorageItem(USAGE_LIMITS_CACHE_KEY, UsageLimitsCacheSchema) ?? {};
  } catch {
    return {};
  }
}

export function writeCachedUsageLimits(
  entries: ReadonlyArray<{
    readonly environmentId: EnvironmentId;
    readonly entry: CachedUsageLimitsEntry;
  }>,
): void {
  if (entries.length === 0) return;
  try {
    const next = { ...readUsageLimitsCache() };
    for (const { environmentId, entry } of entries) {
      next[environmentId] = entry;
    }
    setLocalStorageItem(USAGE_LIMITS_CACHE_KEY, next, UsageLimitsCacheSchema);
  } catch {
    // Ignore storage quota or serialization failures; live data remains unaffected.
  }
}
