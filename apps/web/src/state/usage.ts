import { RegistryContext, useAtomValue } from "@effect/atom-react";
import {
  AuthProvidersManageScope,
  AuthDiagnosticsReadScope,
  USAGE_CONTRACT_VERSION,
  type EnvironmentId,
  type UsageBucket,
  type UsageAccessRequest,
  type UsageSummary,
  type UsageProviderKind,
  type UsageSummaryInput,
} from "@t3tools/contracts";
import { refreshUsage, usageSummaryInput } from "@t3tools/client-runtime/state/usage";
import {
  resolveUsageAccess,
  unansweredUsageAccessRequests,
} from "@t3tools/client-runtime/state/usage-access";
import { AsyncResult, Atom } from "effect/reactivity";
import { msg } from "gt-react";
import { use, useEffect, useEffectEvent, useRef, useState } from "react";

import { mergeUsage, type EnvironmentUsage, type MergedUsage } from "@t3tools/shared/usageMerge";
import { appAtomRegistry } from "../rpc/atomRegistry";
import { environmentPresentations } from "./presentation";
import { serverEnvironment } from "./server";
import { environmentSession, readEnvironmentScope, sessionHasScope } from "./session";
import { readCachedUsageSummary, writeCachedUsageSummaries } from "./usageCache";
import { m } from "../i18n/messages";

export const USAGE_BACKGROUND_REFRESH_MS = 5_000;

export interface EnvironmentUsageStatus {
  readonly environmentId: EnvironmentId;
  readonly label: string;
  readonly isPending: boolean;
  readonly canReadDiagnostics: boolean;
  /** Agents still waiting for a usage access answer that this session may save. */
  readonly accessRequests: readonly UsageAccessRequest[];
  readonly isConnected: boolean;
  readonly error: string | null;
  readonly summary: UsageSummary | null;
}

const usageByWindowAtom = Atom.family((windowKey: string) => {
  const input = JSON.parse(windowKey) as UsageSummaryInput;
  return Atom.make((get): readonly EnvironmentUsageStatus[] => {
    const presentations = get(environmentPresentations.presentationsAtom);

    const statuses: EnvironmentUsageStatus[] = [];
    for (const [environmentId, presentation] of presentations) {
      const isConnected = presentation.connection.phase === "connected";
      const sessionResult = get(environmentSession.sessionStateAtom(environmentId));
      const access = resolveUsageAccess(
        {
          connectionPhase: presentation.connection.phase,
          session: AsyncResult.getOrElse(sessionResult, () => null),
          hasSessionError: sessionResult._tag === "Failure",
        },
        m,
      );
      if (!access.canReadDiagnostics) {
        statuses.push({
          environmentId,
          label: presentation.entry.target.label,
          isConnected,
          ...access,
          accessRequests: [],
          summary: null,
        });
        continue;
      }
      const result = get(
        serverEnvironment.usageSummary({
          environmentId,
          input: usageSummaryInput(
            input,
            get(serverEnvironment.usageModelFilterAtom(environmentId)),
          ),
        }),
      );
      const summary = AsyncResult.getOrElse(result, () => null);
      statuses.push({
        environmentId,
        label: presentation.entry.target.label,
        isPending: result.waiting,
        canReadDiagnostics: true,
        accessRequests: unansweredUsageAccessRequests({
          canAnswer: sessionHasScope(sessionResult, AuthProvidersManageScope),
          summary,
          config: get(serverEnvironment.configValueAtom(environmentId)),
        }),
        isConnected,
        error:
          result._tag === "Failure" ? m(msg("This environment could not report usage.")) : null,
        summary,
      });
    }
    return statuses;
  }).pipe(Atom.withLabel(`web-usage:window:${windowKey}`));
});

type RetainedUsage = NonNullable<UsageView["shown"]> & {
  readonly selection: ReadonlySet<EnvironmentId> | null;
  readonly hidden: ReadonlySet<UsageProviderKind>;
};

const lastAnsweredUsageAtom = Atom.make<RetainedUsage | null>(null).pipe(
  Atom.keepAlive,
  Atom.withLabel("web-usage:last-answered"),
);

export interface UsageView {
  readonly merged: MergedUsage;
  readonly environments: readonly EnvironmentUsageStatus[];
  readonly selectedEnvironments: readonly EnvironmentUsageStatus[];
  readonly isPending: boolean;
  readonly shown: {
    readonly window: UsageSummaryInput;
    readonly merged: MergedUsage;
    readonly environments: readonly EnvironmentUsageStatus[];
  } | null;
  readonly isPartial: boolean;
  readonly refresh: (input?: UsageSummaryInput) => Promise<void>;
}

export function mergeAnsweredUsage(
  environments: readonly EnvironmentUsageStatus[],
  keepBucket?: (bucket: UsageBucket) => boolean,
): MergedUsage {
  const answered: EnvironmentUsage[] = environments.flatMap(({ environmentId, label, summary }) =>
    summary === null
      ? []
      : [
          {
            environmentId,
            label,
            summary:
              keepBucket === undefined
                ? summary
                : { ...summary, buckets: summary.buckets.filter(keepBucket) },
          },
        ],
  );
  return mergeUsage(answered, USAGE_CONTRACT_VERSION);
}

const NO_HIDDEN_PROVIDERS: ReadonlySet<UsageProviderKind> = new Set();

function withoutProviders(
  environments: readonly EnvironmentUsageStatus[],
  hiddenProviders: ReadonlySet<UsageProviderKind>,
): readonly EnvironmentUsageStatus[] {
  if (hiddenProviders.size === 0) return environments;
  return environments.map((environment) =>
    environment.summary === null
      ? environment
      : {
          ...environment,
          summary: {
            ...environment.summary,
            buckets: environment.summary.buckets.filter(
              (bucket) => !hiddenProviders.has(bucket.provider),
            ),
            sources: environment.summary.sources.filter(
              (source) => !hiddenProviders.has(source.fingerprint.provider),
            ),
          },
        },
  );
}

function deriveSelection(
  environments: readonly EnvironmentUsageStatus[],
  selectedEnvironmentIds: ReadonlySet<EnvironmentId> | null,
  hiddenProviders: ReadonlySet<UsageProviderKind>,
) {
  const selectedEnvironments =
    selectedEnvironmentIds === null
      ? environments
      : environments.filter((environment) => selectedEnvironmentIds.has(environment.environmentId));
  return {
    environments,
    selectedEnvironmentIds,
    hiddenProviders,
    selectedEnvironments,
    merged: mergeAnsweredUsage(withoutProviders(selectedEnvironments, hiddenProviders)),
  };
}

function hydrateCachedUsage(
  selectedEnvironments: readonly EnvironmentUsageStatus[],
  input: UsageSummaryInput,
  selectedEnvironmentIds: ReadonlySet<EnvironmentId> | null,
  hiddenProviders: ReadonlySet<UsageProviderKind>,
): RetainedUsage | null {
  if (selectedEnvironments.length === 0) return null;
  let cachedWindow: UsageSummaryInput | null = null;
  const cachedEnvironments = selectedEnvironments.map((environment) => {
    const cached = readCachedUsageSummary(environment.environmentId, input);
    if (!cached) return environment;
    if (cachedWindow === null) cachedWindow = cached.window;
    return {
      ...environment,
      summary: cached.summary,
    };
  });
  if (cachedWindow === null) return null;
  return {
    window: cachedWindow,
    merged: mergeAnsweredUsage(withoutProviders(cachedEnvironments, hiddenProviders)),
    environments: cachedEnvironments,
    selection: selectedEnvironmentIds,
    hidden: hiddenProviders,
  };
}

export function useUsage(
  input: UsageSummaryInput,
  selectedEnvironmentIds: ReadonlySet<EnvironmentId> | null = null,
  hiddenProviders: ReadonlySet<UsageProviderKind> = NO_HIDDEN_PROVIDERS,
  options?: { readonly backgroundRefresh?: boolean },
): UsageView {
  const registry = use(RegistryContext) ?? appAtomRegistry;
  const windowKey = JSON.stringify({
    sinceDay: input.sinceDay,
    untilDay: input.untilDay,
    timeZone: input.timeZone,
    resolution: input.resolution,
    sinceTime: input.sinceTime,
    untilTime: input.untilTime,
  });
  const atom = usageByWindowAtom(windowKey);
  const rawEnvironments = useAtomValue(atom);
  const [isBackgroundRefreshing, setIsBackgroundRefreshing] = useState(false);
  const backgroundRefreshingRef = useRef(false);

  const environments =
    isBackgroundRefreshing &&
    rawEnvironments.some((environment) => environment.summary !== null && environment.isPending)
      ? rawEnvironments.map((environment) =>
          environment.summary !== null && environment.isPending
            ? { ...environment, isPending: false }
            : environment,
        )
      : rawEnvironments;

  // Identity-based render sync needs a derivation retained by inputs across renders.
  const [derived, setDerived] = useState(() =>
    deriveSelection(environments, selectedEnvironmentIds, hiddenProviders),
  );
  let current = derived;
  if (
    derived.environments !== environments ||
    derived.selectedEnvironmentIds !== selectedEnvironmentIds ||
    derived.hiddenProviders !== hiddenProviders
  ) {
    current = deriveSelection(environments, selectedEnvironmentIds, hiddenProviders);
    setDerived(current);
  }
  const { selectedEnvironments, merged } = current;

  const refresh = (nextInput?: UsageSummaryInput, refreshRates = true) =>
    refreshUsage({
      registry,
      server: serverEnvironment,
      presentations: environmentPresentations,
      environmentIds: selectedEnvironments
        .filter(
          (environment) =>
            environment.canReadDiagnostics &&
            readEnvironmentScope(environment.environmentId, AuthDiagnosticsReadScope),
        )
        .map(({ environmentId }) => environmentId),
      input: nextInput ?? (JSON.parse(windowKey) as UsageSummaryInput),
      refreshRates,
    });

  const backgroundRefreshEnabled = options?.backgroundRefresh ?? false;
  const runBackgroundRefresh = useEffectEvent(() => {
    if (backgroundRefreshingRef.current || globalThis.document?.visibilityState === "hidden") {
      return;
    }
    backgroundRefreshingRef.current = true;
    setIsBackgroundRefreshing(true);
    void refresh(undefined, false).finally(() => {
      backgroundRefreshingRef.current = false;
      setIsBackgroundRefreshing(false);
    });
  });

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- polls usage in the background only while the usage screen is open and visible
  useEffect(() => {
    if (!backgroundRefreshEnabled) return;
    const interval = globalThis.setInterval(() => {
      runBackgroundRefresh();
    }, USAGE_BACKGROUND_REFRESH_MS);
    return () => globalThis.clearInterval(interval);
  }, [backgroundRefreshEnabled]);

  const answeredCount = selectedEnvironments.filter(
    (environment) => environment.summary !== null,
  ).length;
  const stillReporting = selectedEnvironments.filter(
    (environment) => environment.summary === null && environment.error === null,
  ).length;
  const isPending = answeredCount === 0 && stillReporting > 0;

  const [lastAnswered, setLastAnswered] = useState<RetainedUsage | null>(
    () =>
      registry.get(lastAnsweredUsageAtom) ??
      hydrateCachedUsage(selectedEnvironments, input, selectedEnvironmentIds, hiddenProviders),
  );
  if (
    answeredCount > 0 &&
    (lastAnswered?.merged !== merged ||
      lastAnswered.window !== input ||
      lastAnswered.selection !== selectedEnvironmentIds ||
      lastAnswered.hidden !== hiddenProviders)
  ) {
    setLastAnswered({
      window: input,
      merged,
      environments: selectedEnvironments,
      selection: selectedEnvironmentIds,
      hidden: hiddenProviders,
    });
  }
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- persists last answered usage to the keepAlive atom and localStorage outside render
  useEffect(() => {
    if (lastAnswered !== null) {
      registry.set(lastAnsweredUsageAtom, lastAnswered);
    }
  }, [registry, lastAnswered]);
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- persists fresh server usage summaries to localStorage outside render
  useEffect(() => {
    const freshEntries = rawEnvironments.flatMap((environment) =>
      environment.summary === null
        ? []
        : [
            {
              environmentId: environment.environmentId,
              window: input,
              summary: environment.summary,
            },
          ],
    );
    if (freshEntries.length > 0) {
      writeCachedUsageSummaries(freshEntries);
    }
  }, [rawEnvironments, input]);
  const cachedFallback =
    lastAnswered === null && isPending
      ? hydrateCachedUsage(selectedEnvironments, input, selectedEnvironmentIds, hiddenProviders)
      : null;
  const kept =
    lastAnswered?.selection === selectedEnvironmentIds && lastAnswered.hidden === hiddenProviders
      ? lastAnswered
      : cachedFallback;
  const fresh = { window: input, merged, environments: selectedEnvironments };
  const shown = isPending ? kept : fresh;

  return {
    merged,
    environments,
    selectedEnvironments,
    isPending,
    shown,
    isPartial: answeredCount > 0 && stillReporting > 0,
    refresh,
  };
}
