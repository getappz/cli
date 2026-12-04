export function scratchProject(rpc, canOperate, emitAvailability) {
  let available;
  let probing = false;
  let opening = false;

  async function probe() {
    if (available !== undefined || probing) return;
    probing = true;
    try {
      const config = canOperate ? await rpc("server.getConfig", {}) : null;
      const root = config?.scratchWorkspaceRoot;
      available = typeof root === "string" && root.length > 0;
      emitAvailability({ available });
    } catch {
      // A later workspace refresh can probe again after a transient config failure.
    } finally {
      probing = false;
    }
  }

  async function open(requestId, refreshProjects) {
    const result = { requestId };
    if (typeof requestId !== "string" || !requestId)
      return { error: "Invalid scratch project request." };
    if (!available) return { ...result, error: "Starting without a project is unavailable." };
    if (opening) return { ...result, error: "A scratch project request is already in progress." };

    opening = true;
    try {
      const { projectId } = await rpc("projects.ensureScratch", {});
      const projects = await refreshProjects();
      if (typeof projectId === "string" && projects.some((project) => project.id === projectId))
        return { ...result, projectId };
    } catch {
      // The server reuses its canonical scratch project if an earlier attempt already created it.
    } finally {
      opening = false;
    }
    return { ...result, error: "Could not start without a project. Try again." };
  }

  return { probe, open };
}
