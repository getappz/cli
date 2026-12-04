import * as NodeCrypto from "node:crypto";

const { createHash } = NodeCrypto;

function relative(path) {
  return (
    typeof path === "string" &&
    path.length <= 4096 &&
    !/^[a-z]:/i.test(path) &&
    !path.includes("\\") &&
    !path.includes("\0") &&
    path.split("/").every((part) => part && part !== "." && part !== "..")
  );
}

class FileFailure extends Error {}
const digest = (contents) => createHash("sha256").update(contents).digest("hex");

// A selection owns its cwd, access rights, and revisions. The server performs final authorization.
export function workspaceFiles(cwd, scopes, signal, rpc, emit, planContents) {
  const access = {
    cwd,
    read: scopes.includes("filesystem:read"),
    write: scopes.includes("filesystem:write"),
  };
  const opened = new Map();
  const saving = new Set();

  async function write(path, contents) {
    const result = await rpc("projects.writeFile", { cwd, relativePath: path, contents });
    if (result.relativePath !== path) throw Error();
  }

  async function read(path) {
    /** @type {import("@t3tools/contracts").ProjectReadFileResult} */
    const file = await rpc("projects.readFile", { cwd, relativePath: path });
    if (
      file.relativePath !== path ||
      file.exists === false ||
      typeof file.contents !== "string" ||
      typeof file.truncated !== "boolean"
    )
      throw Error();
    return {
      contents: file.contents,
      byteLength: file.byteLength,
      truncated: file.truncated,
      editable: access.write && !file.readOnly && !file.truncated,
      revision: digest(file.contents),
    };
  }

  async function run(requestId, value) {
    if (signal.aborted || typeof requestId !== "string" || !requestId) return;
    const { op, path } = value ?? {};
    const reply = (data) => {
      if (!signal.aborted) emit({ requestId, path, op, ...data });
    };
    let locked = false;
    const fail = (message) => {
      throw new FileFailure(message);
    };
    try {
      if (op === "savePlan") {
        if (!access.write) fail("This session cannot write workspace files.");
        if (!relative(path)) fail("Invalid workspace path.");
        const contents = planContents?.(value.itemId);
        if (typeof contents !== "string") fail("This plan is no longer available.");
        if (saving.has(path)) fail("A save to this path is already in progress.");
        saving.add(path);
        locked = true;
        await write(path, contents);
        reply({});
        return;
      }
      if (!access.read) fail("This session cannot read workspace files.");
      if (op === "search") {
        if (typeof path !== "string" || !path.trim() || path.length > 256)
          fail("Invalid file search.");
        const result = await rpc("projects.searchEntries", {
          cwd,
          query: path,
          kind: "file",
          limit: 80,
        });
        reply({
          entries: result.entries
            .filter((entry) => entry.kind === "file" && relative(entry.path))
            .slice(0, 80),
          truncated: result.truncated,
        });
        return;
      }
      if (!(op === "list" && path === "") && !relative(path)) fail("Invalid workspace path.");
      if (op === "list") {
        /** @type {import("@t3tools/contracts").ProjectListEntriesResult} */
        const list = await rpc("projects.listEntries", { cwd, directoryPath: path });
        const entries = list.entries.filter(
          (entry) =>
            relative(entry.path) &&
            entry.path.slice(0, Math.max(0, entry.path.lastIndexOf("/"))) === path &&
            (entry.kind === "file" || entry.kind === "directory"),
        );
        reply({ entries, truncated: list.truncated });
      } else if (op === "read") {
        const file = await read(path);
        if (signal.aborted) return;
        if (file.editable) opened.set(path, file.revision);
        else opened.delete(path);
        reply(file);
      } else if (op === "save") {
        if (!access.write || !opened.has(path)) fail("This file is read-only.");
        if (typeof value.contents !== "string" || value.revision !== opened.get(path))
          fail("The file changed. Reload before saving.");
        if (saving.has(path)) fail("A save is already in progress.");
        saving.add(path);
        locked = true;
        const file = await read(path);
        if (signal.aborted) return;
        if (!file.editable || file.revision !== value.revision)
          fail("The file changed or became read-only. Reload before saving.");
        /** @type {import("@t3tools/contracts").ProjectWriteFileResult} */
        await write(path, value.contents);
        const revision = digest(value.contents);
        opened.set(path, revision);
        reply({ revision });
      } else fail("Unknown file operation.");
    } catch (error) {
      reply({
        error:
          error instanceof FileFailure
            ? error.message
            : op === "save" || op === "savePlan"
              ? "Save was not confirmed. Reload to check the server copy."
              : "Could not load this workspace path. Check access and file type, then retry.",
      });
    } finally {
      if (locked) saving.delete(path);
    }
  }
  return { access, run };
}
