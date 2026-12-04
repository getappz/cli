import { getLatestThreadForProject } from "../../packages/client-runtime/src/state/threadSort.ts";
import {
  findProjectByPath,
  inferProjectTitleFromPath,
  isUnsupportedWindowsProjectPath,
  resolveProjectPathForDispatch,
} from "../../packages/client-runtime/src/state/projects.ts";
import { isExplicitRelativePath } from "../../packages/shared/src/path.ts";

export async function openProject({ path, requestId }, currentRoot, projects, rpc) {
  if (typeof path !== "string" || !path.trim()) throw Error("Enter a project folder.");
  if (typeof requestId !== "string" || !/^[a-zA-Z0-9_-]{1,128}$/.test(requestId))
    throw Error("Invalid project request.");
  const config = await rpc("server.getConfig", {});
  const platform =
    config.environment.platform.os === "windows" ? "Win32" : config.environment.platform.os;
  if (isUnsupportedWindowsProjectPath(path.trim(), platform))
    throw Error("Windows-style paths are only supported on Windows.");
  if (isExplicitRelativePath(path.trim()) && !currentRoot)
    throw Error("Relative paths require an active project.");
  const cwd = resolveProjectPathForDispatch(path, currentRoot, platform);
  const existing = findProjectByPath(projects, cwd);
  const commandId = "native-open-project-" + requestId;
  if (existing) {
    if (existing.archivedAt)
      await rpc("projects.mutate", {
        type: "project.update",
        commandId,
        projectId: existing.id,
        archived: false,
      });
    return existing.id;
  }
  const projectId = "native-project-" + requestId;
  await rpc("projects.mutate", {
    type: "project.create",
    commandId,
    projectId,
    title: inferProjectTitleFromPath(cwd),
    workspaceRoot: cwd,
    createWorkspaceRootIfMissing: true,
    defaultModelSelection: null,
  });
  return projectId;
}

export function reopenThread(threads, projectId) {
  const latest = getLatestThreadForProject(threads, projectId, "updated_at");
  return latest?.settledOverride === "settled" ? null : (latest?.id ?? null);
}
