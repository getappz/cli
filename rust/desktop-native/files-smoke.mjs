import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";

const assert = NodeAssert;
const { randomUUID } = NodeCrypto;
const { mkdir, readFile, writeFile } = NodeFSP;
const { join } = NodePath;

export async function verifyFiles({ home, threadId, launch, issue }) {
  const directory = "files-" + randomUUID();
  const path = directory + "/notes.txt";
  const root = join(home, "project");
  await mkdir(join(root, directory));
  await writeFile(join(root, path), "first\r\n");
  async function withScopes(scopes, check) {
    const bridge = launch(await issue(home, "orchestration:read", ...scopes));
    try {
      await bridge.next("ready");
      await bridge.next("workspace");
      bridge.send("select", threadId);
      await bridge.next("workspace", (result) => result.selectedThreadId === threadId);
      const access = await bridge.next("fileAccess");
      assert.equal(access.read, scopes.includes("filesystem:read"));
      assert.equal(access.write, scopes.includes("filesystem:write"));
      await check(async (op, path, fields = {}) => {
        const requestId = randomUUID();
        bridge.send("workspaceFile", { op, path, ...fields }, threadId, requestId);
        return bridge.next("fileResult", (value) => value.requestId === requestId);
      });
    } finally {
      await bridge.stop();
    }
  }
  await withScopes(["filesystem:read", "filesystem:write"], async (file) => {
    const rootListing = await file("list", "");
    assert.ok(
      rootListing.entries?.some((row) => row.path === directory && row.kind === "directory"),
      rootListing.error,
    );
    const matches = await file("search", "notes");
    assert.ok(matches.entries?.some((entry) => entry.path === path), matches.error);
    const listing = await file("list", directory);
    assert.ok(
      listing.entries?.some((row) => row.path === path && row.kind === "file"),
      listing.error,
    );
    const snapshot = await file("read", path);
    assert.equal(snapshot.editable, true);
    assert.equal(snapshot.contents, "first\r\n");
    const saved = await file("save", path, { revision: snapshot.revision, contents: "saved\r\n" });
    assert.ok(saved.revision, saved.error);
    assert.equal(await readFile(join(root, path), "utf8"), "saved\r\n");
    await writeFile(join(root, path), "changed externally\n");
    assert.match(
      (await file("save", path, { revision: saved.revision, contents: "stale" })).error,
      /changed/,
    );
    assert.equal((await file("read", path)).contents, "changed externally\n");
  });
  await withScopes(["filesystem:read"], async (file) => {
    const snapshot = await file("read", path);
    assert.equal(snapshot.editable, false);
    assert.ok(
      (await file("save", path, { revision: snapshot.revision, contents: "forbidden" })).error,
    );
  });
  await withScopes([], async (file) => {
    assert.ok((await file("search", "notes")).error);
    assert.ok((await file("list", "")).error);
    assert.ok((await file("read", path)).error);
  });
  assert.equal(await readFile(join(root, path), "utf8"), "changed externally\n");
}
