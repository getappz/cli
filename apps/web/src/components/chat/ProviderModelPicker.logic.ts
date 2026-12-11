import type { ProviderDriverKind, ServerProvider } from "@t3tools/contracts";
import { exhaustedUsageWindow } from "@t3tools/shared/usageLimits";

import type { ModelEsque } from "./providerIconUtils";

/** Returns `{ resetLabel }` if a model's provider usage window is exhausted, else `null`. */
export function getModelUsageLimitReset(
  provider: ServerProvider | undefined,
  modelSlug: string,
  now = Date.now(),
): { readonly resetLabel: string | null } | null {
  if (!provider || modelSlug === "auto") return null;
  const window = exhaustedUsageWindow(provider, now, modelSlug);
  if (!window) return null;
  const resetMs = window.resetsAt ? Date.parse(window.resetsAt) : Number.NaN;
  if (Number.isFinite(resetMs) && resetMs > now) {
    const resetLabel = new Intl.DateTimeFormat(undefined, {
      month: "short",
      day: "numeric",
      hour: "numeric",
      minute: "2-digit",
    }).format(resetMs);
    return { resetLabel };
  }
  return { resetLabel: null };
}

/** Keeps a hidden model visible while its provider is locked or turned off. */
export function retainedModelWhileProviderLocked(
  entry: {
    readonly driverKind: ProviderDriverKind;
    readonly enabled: boolean;
    readonly isAvailable: boolean;
    readonly models: ReadonlyArray<Pick<ModelEsque, "slug" | "name" | "shortName" | "subProvider">>;
  } | null,
  model: string,
): ModelEsque | undefined {
  if (!entry || (entry.enabled && entry.isAvailable) || !model) return undefined;
  if (entry.driverKind === "opencode" || entry.driverKind === "antigravity") return undefined;
  return entry.models.find((candidate) => candidate.slug === model) ?? { slug: model, name: model };
}
