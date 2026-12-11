import { ProviderDriverKind, ProviderInstanceId, type ServerProvider } from "@t3tools/contracts";
import { describe, expect, it } from "vite-plus/test";

import {
  getModelUsageLimitReset,
  retainedModelWhileProviderLocked,
} from "./ProviderModelPicker.logic";

const claude = ProviderDriverKind.make("claudeAgent");
const opus = { slug: "claude-opus-5-5", name: "Claude Opus 5.5", shortName: "Opus 5.5" };
const sonnet = { slug: "claude-sonnet-5-5", name: "Claude Sonnet 5.5", shortName: "Sonnet 5.5" };
const retained = (enabled: boolean, isAvailable: boolean, models = [sonnet, opus]) =>
  retainedModelWhileProviderLocked({ driverKind: claude, enabled, isAvailable, models }, opus.slug);

describe("retainedModelWhileProviderLocked", () => {
  it("shows a hidden saved model while its provider cannot run", () => {
    expect(retained(false, true)).toBe(opus);
    expect(retained(true, false)).toBe(opus);
    expect(retained(false, true, [sonnet])).toEqual({ slug: opus.slug, name: opus.slug });
    expect(retained(true, true)).toBeUndefined();
    expect(retainedModelWhileProviderLocked(null, opus.slug)).toBeUndefined();
  });
});

describe("getModelUsageLimitReset", () => {
  const baseProvider = (usedPercent: number, resetsAt?: string): ServerProvider =>
    ({
      instanceId: ProviderInstanceId.make("claude"),
      driver: claude,
      displayName: "Claude",
      status: "ready",
      enabled: true,
      isAvailable: true,
      models: [],
      usageLimits: {
        checkedAt: "2026-12-10T10:00:00.000Z",
        windows: [{ id: "session", label: "5h", usedPercent, ...(resetsAt ? { resetsAt } : {}) }],
      },
    }) as unknown as ServerProvider;

  it("returns null when usage is below 100% or for auto", () => {
    const now = Date.parse("2026-12-10T10:00:00.000Z");
    expect(getModelUsageLimitReset(baseProvider(85), "claude-sonnet-5-5", now)).toBeNull();
    expect(getModelUsageLimitReset(baseProvider(100), "auto", now)).toBeNull();
  });

  it("returns limit reset info when exhausted", () => {
    const now = Date.parse("2026-12-10T10:00:00.000Z");
    expect(getModelUsageLimitReset(baseProvider(100), "claude-sonnet-5-5", now)).toEqual({
      resetLabel: null,
    });
    const withReset = getModelUsageLimitReset(
      baseProvider(100, "2026-12-10T15:00:00.000Z"),
      "claude-sonnet-5-5",
      now,
    );
    expect(withReset?.resetLabel).toBeTruthy();
  });
});
