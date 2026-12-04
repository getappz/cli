import { imageMessageText } from "./attachments.mjs";
import { deriveThreadTitleSeed } from "../../packages/client-runtime/src/operations/threadTitle.ts";

import {
  managedRuntimeModeDenial,
  providerRuntimeModeLimitMessage,
} from "../../packages/client-runtime/src/contractLabels.ts";

const permissions = [
  ["approval-required", "Supervised"],
  ["auto-accept-edits", "Auto-accept edits"],
  ["auto", "Auto"],
  ["full-access", "Full access"],
];
export function threadOptions(project, { providers, settings, managedPolicy }, folderLimits = {}) {
  const modes = {};

  const overrides = settings.projectSettingsOverrides?.[project.id] ?? {};
  const allowed = managedPolicy?.limits?.providers?.allowedDrivers;
  const models = [];
  for (const provider of providers) {
    const { instanceId } = provider;
    const enabled = overrides.providerInstances?.[instanceId]?.enabled ?? provider.enabled;
    if (
      !enabled ||
      !provider.installed ||
      provider.availability === "unavailable" ||
      provider.auth.status === "unauthenticated" ||
      provider.driver === "grok" ||
      (allowed && !allowed.includes(provider.driver))
    )
      continue;
    modes[instanceId] = permissions
      .filter(
        ([id]) =>
          !provider.supportedRuntimeModes?.length || provider.supportedRuntimeModes.includes(id),
      )
      .map(([id, label]) => ({
        id,
        label,
        reason:
          managedRuntimeModeDenial(managedPolicy, id) ??
          providerRuntimeModeLimitMessage(folderLimits[instanceId], id),
      }));
    const workspace = provider.workspaceSnapshots?.find(
      (item) => item.cwd === project.workspaceRoot,
    );
    const hidden = settings.providerModelPreferences?.[instanceId]?.hiddenModels ?? [];
    for (const model of workspace?.models ?? provider.models) {
      const sub = provider.subProviders?.find((item) => item.name === model.subProvider);
      const usable =
        provider.status === "ready" ||
        (provider.status === "warning" &&
          (sub || provider.modelsRetained || provider.auth.status === "authenticated"));
      if (!usable || sub?.unavailableReason || (hidden.includes(model.slug) && !model.isCustom))
        continue;
      models.push({
        instanceId,
        model: model.slug,
        label: (provider.displayName ?? instanceId) + " · " + model.name,
      });
    }
  }
  const legacy = settings.projectSettingsFolded ? null : project.defaultModelSelection;
  const configured = Object.hasOwn(overrides, "defaultModelSelection")
    ? overrides.defaultModelSelection
    : (legacy ?? settings.defaultModelSelection);
  const defaultSelection =
    configured &&
    models.some((m) => m.instanceId === configured.instanceId && m.model === configured.model)
      ? configured
      : null;
  return {
    models,
    defaultSelection,
    modes,
    defaultMode: overrides.defaultRuntimeMode ?? settings.defaultRuntimeMode ?? "approval-required",
  };
}

export function launchInput(draft, choices, attachments = []) {
  const { projectId, requestId, instanceId, model } = draft;
  if (typeof requestId !== "string" || !/^[A-Za-z0-9_-]{1,128}$/.test(requestId))
    throw Error("Invalid creation request ID");
  const firstSend = draft.prompt !== undefined;
  if (!firstSend && attachments.length)
    throw Error("Image attachments require an initial message.");
  if (
    firstSend
      ? typeof draft.prompt !== "string" || (!draft.prompt.trim() && !attachments.length)
      : typeof draft.title !== "string" || !draft.title.trim()
  ) {
    throw Error(firstSend ? "Enter a message" : "Enter a thread title");
  }
  if (!choices.models.some((m) => m.instanceId === instanceId && m.model === model))
    throw Error("The selected model is unavailable. Refresh the model list.");
  const runtimeMode = draft.runtimeMode ?? "approval-required";
  const mode = choices.modes[instanceId]?.find((option) => option.id === runtimeMode);
  if (!mode || mode.reason)
    throw Error(mode?.reason || "The selected permission mode is unavailable.");
  const configured = choices.defaultSelection;
  return {
    commandId: "native-create-" + requestId,
    threadId: "native-thread-" + requestId,
    projectId,
    title: firstSend
      ? deriveThreadTitleSeed({ text: draft.prompt, attachments })
      : draft.title.trim(),
    ...(firstSend
      ? {
          creationSource: "web",
          generateTitle: true,
          initialMessage: {
            messageId: "native-message-" + requestId,
            text: attachments.length ? imageMessageText(draft.prompt) : draft.prompt.trim(),
            attachments,
          },
        }
      : {}),
    modelSelection:
      configured?.instanceId === instanceId && configured.model === model
        ? configured
        : { instanceId, model },
    runtimeMode,
    interactionMode: "default",
    workspaceStrategy: { type: "root" },
  };
}

export async function projectThreadOptions(project, config, rpc, selectedInstance) {
  const relevant = selectedInstance
    ? [selectedInstance]
    : [...new Set(threadOptions(project, config).models.map((m) => m.instanceId))];
  const limits = await Promise.all(
    relevant.map(async (instanceId) => {
      const result = await rpc("server.getProviderRuntimeModeLimits", {
        instanceId,
        cwd: project.workspaceRoot,
      }).catch(() => null);
      return [instanceId, result?.limits ?? []];
    }),
  );
  return threadOptions(project, config, Object.fromEntries(limits));
}
