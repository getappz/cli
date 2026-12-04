export function threadOptions(project, { providers, settings, managedPolicy }) {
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
      (allowed && !allowed.includes(provider.driver)) ||
      (provider.supportedRuntimeModes?.length &&
        !provider.supportedRuntimeModes.includes("approval-required"))
    )
      continue;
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
  return { models, defaultSelection };
}

export function launchInput(draft, choices) {
  const { projectId, requestId, instanceId, model } = draft;
  if (typeof requestId !== "string" || !/^[A-Za-z0-9_-]{1,128}$/.test(requestId))
    throw Error("Invalid creation request ID");
  if (typeof draft.title !== "string" || !draft.title.trim()) throw Error("Enter a thread title");
  if (!choices.models.some((m) => m.instanceId === instanceId && m.model === model))
    throw Error("The selected model is unavailable. Refresh the model list.");
  const configured = choices.defaultSelection;
  return {
    commandId: "native-create-" + requestId,
    threadId: "native-thread-" + requestId,
    projectId,
    title: draft.title.trim(),
    modelSelection:
      configured?.instanceId === instanceId && configured.model === model
        ? configured
        : { instanceId, model },
    runtimeMode: "approval-required",
    interactionMode: "default",
    workspaceStrategy: { type: "root" },
  };
}
