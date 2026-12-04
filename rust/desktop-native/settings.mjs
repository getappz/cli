import { requiredScopesForServerSettingsPatch } from "../../packages/contracts/src/settings.ts";

const onOff = { off: false, on: true };
const options = {
  defaultAutoPull: onOff,
  removeAgentCreditsOnMerge: onOff,
  pullRequestMergeMethod: { last: null, merge: "merge", squash: "squash", rebase: "rebase" },
  worktreeSubmodules: {
    default: null,
    recursive: "recursive",
    "top-level": "top-level",
    none: "none",
  },
};

function view(settings, projectId, scopes) {
  const entry = projectId === null ? null : (settings.projectSettingsOverrides?.[projectId] ?? {});
  const environment = {};
  const values = {};
  for (const [key, choices] of Object.entries(options)) {
    const setting = settings[key];
    const base = Object.keys(choices).find((id) => choices[id] === setting);
    if (!base) continue;
    environment[key] = base;
    if (entry === null) values[key] = base;
    else if (!Object.hasOwn(entry, key)) values[key] = "inherit";
    else {
      const stored = Object.keys(choices).find((id) => choices[id] === entry[key]);
      if (stored) values[key] = stored;
    }
  }
  const supported = projectId === null || settings.projectSettingsOverrides != null;
  const permissions = requiredScopesForServerSettingsPatch(
    entry === null
      ? { defaultAutoPull: false }
      : { projectSettingsOverrides: { [projectId]: entry } },
  );
  return {
    environment,
    values,
    canWrite: supported && permissions.every((scope) => scopes.includes(scope)),
  };
}

export function defaultsService(scopes, rpc, readShell) {
  let saving = false;
  return async (type, requestId, input) => {
    const projectId = input?.projectId;
    const response = { requestId, projectId };
    const fail = (error) => ({ ...response, error });
    const writing = type === "saveDefaults";
    if (
      typeof requestId !== "string" ||
      !requestId ||
      (projectId !== null && typeof projectId !== "string")
    )
      return fail("Invalid settings scope.");
    if (writing && saving) return fail("A settings change is pending. Reload before saving.");
    if (writing) saving = true;
    try {
      if (
        projectId !== null &&
        !(await readShell()).projects.some((project) => project.id === projectId)
      )
        return fail("This project is unavailable. Choose another scope.");
      const { settings } = await rpc("server.getConfig", {});
      const snapshot = view(settings, projectId, scopes);
      if (!writing) return { ...response, ...snapshot };
      if (!snapshot.canWrite)
        return fail("This connection lacks permission to change these settings.");
      const entries = Object.entries(input.edits ?? {});
      if (!entries.length) return fail("Choose a setting to change.");
      const patch = projectId === null ? {} : { ...settings.projectSettingsOverrides[projectId] };
      for (const [key, id] of entries) {
        if (!Object.hasOwn(snapshot.values, key) || typeof id !== "string")
          return fail("This setting is unavailable.");
        if (snapshot.values[key] !== input.expected?.[key])
          return fail("These settings changed. Reload before saving.");
        if (id === "inherit" && projectId !== null) delete patch[key];
        else if (
          Object.hasOwn(options[key], id) &&
          !(projectId !== null && id === "default" && key === "worktreeSubmodules")
        )
          patch[key] = options[key][id];
        else return fail("This setting value is unavailable.");
      }
      const inputPatch =
        projectId === null
          ? patch
          : { projectSettingsOverrides: { [projectId]: Object.keys(patch).length ? patch : null } };
      if (
        !requiredScopesForServerSettingsPatch(inputPatch).every((scope) => scopes.includes(scope))
      )
        return fail("This connection lacks permission to change these settings.");
      const saved = await rpc("server.updateSettings", { patch: inputPatch });
      const updated = view(saved, projectId, scopes);
      if (entries.some(([key, id]) => updated.values[key] !== id))
        return fail("This server did not confirm every change. Reload to see the saved settings.");
      return { ...response, ...updated };
    } catch {
      return fail(
        writing
          ? "Save was not confirmed. Reload before making another change."
          : "Could not read settings from this server.",
      );
    } finally {
      if (writing) saving = false;
    }
  };
}
