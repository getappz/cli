import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { workspaceFiles } from "./files.mjs";

const assert = NodeAssert;
const { test } = NodeTest;

const path = "notes/a.txt";
function fixture({
  scopes = ["filesystem:read", "filesystem:write"],
  readOnly = false,
  truncated = false,
} = {}) {
  let contents = "first";
  const calls = [];
  const events = [];
  const abort = new AbortController();
  const rpc = async (method, input) => {
    calls.push([method, input]);
    assert.equal(input.cwd, "server/worktree");
    if (method === "projects.searchEntries" || method === "projects.listEntries")
      return {
        entries: [
          { kind: "file", path },
          { kind: "file", path: "../escape" },
        ],
        truncated: false,
      };
    if (method === "projects.readFile")
      return { relativePath: path, contents, byteLength: contents.length, truncated, readOnly };
    assert.equal(method, "projects.writeFile");
    contents = input.contents;
    return { relativePath: path };
  };
  const files = workspaceFiles("server/worktree", scopes, abort.signal, rpc, (result) =>
    events.push(result),
  );
  const cmd = async (op, fields = {}) => {
    await files.run("req", { op, path, ...fields });
    return events.at(-1);
  };
  return {
    cmd,
    calls,
    abort,
    externalEdit: (s) => {
      contents = s;
    },
  };
}

test("uses server cwd, returns immediate children and saves a fully read file", async () => {
  const f = fixture();
  const list = await f.cmd("list", { path: "notes" });
  assert.deepEqual(list.entries, [{ kind: "file", path }]);
  const { revision } = await f.cmd("read");
  assert.ok(revision);
  assert.ok((await f.cmd("save", { revision, contents: "new" })).revision);
  assert.equal((await f.cmd("read")).contents, "new");
});
test("read scope, workspace-relative paths and revision protect file operations", async () => {
  for (const opts of [{ scopes: ["filesystem:read"] }, { readOnly: true }, { truncated: true }]) {
    const f = fixture(opts);
    const read = await f.cmd("read");
    assert.equal(read.editable, false);
    assert.ok((await f.cmd("save", { revision: read.revision, contents: "no" })).error);
    assert.ok(!f.calls.some(([m]) => m === "projects.writeFile"));
  }
  const f = fixture({ scopes: [] });
  assert.ok((await f.cmd("list", { path: "" })).error);
  assert.equal(f.calls.length, 0);
  for (const bad of ["/outside", "../outside", "C:/outside", "a\\b"]) {
    const g = fixture();
    assert.ok((await g.cmd("read", { path: bad })).error);
    assert.equal(g.calls.length, 0);
  }
});
test("a changed or newly read-only file cannot overwrite its server contents", async () => {
  const f = fixture();
  const { revision } = await f.cmd("read");
  f.externalEdit("changed");
  assert.match((await f.cmd("save", { revision, contents: "draft" })).error, /changed/);
  assert.equal((await f.cmd("read")).contents, "changed");
});
test("selection interruption during preflight prevents write dispatch and late result", async () => {
  const abort = new AbortController();
  const calls = [];
  const out = [];
  const f = workspaceFiles(
    "root",
    ["filesystem:read", "filesystem:write"],
    abort.signal,
    async (m) => {
      calls.push(m);
      if (calls.length === 2) abort.abort();
      return { relativePath: path, contents: "first", byteLength: 5, truncated: false };
    },
    (v) => out.push(v),
  );
  await f.run("1", { op: "read", path });
  await f.run("2", { op: "save", path, revision: out[0].revision, contents: "change" });
  assert.deepEqual(calls, ["projects.readFile", "projects.readFile"]);
  assert.equal(out.length, 1);
});

test("plan exports resolve selected server content, require write access and a relative destination", async () => {
  const calls = [];
  const results = [];
  const files = (scopes) =>
    workspaceFiles(
      "/worktree",
      scopes,
      new AbortController().signal,
      async (method, input) => {
        calls.push([method, input]);
        return { relativePath: input.relativePath };
      },
      (result) => results.push(result),
      (id) => (id === "visible" ? "# Current plan\n" : undefined),
    );
  const input = { op: "savePlan", path: "plans/current.md", itemId: "visible", contents: "forged" };
  const writer = files(["filesystem:write"]);
  await files(["filesystem:read"]).run("denied", input);
  await writer.run("path", { ...input, path: "../escape.md" });
  await writer.run("stale", { ...input, itemId: "other" });
  assert.ok(results.every((result) => result.error));
  await writer.run("saved", input);
  assert.deepEqual(calls, [
    [
      "projects.writeFile",
      { cwd: "/worktree", relativePath: "plans/current.md", contents: "# Current plan\n" },
    ],
  ]);
  assert.equal(results.at(-1).error, undefined);
});

test("file search uses selected cwd and ignores unsafe results", async () => {
  const f = fixture();
  assert.deepEqual((await f.cmd("search", { path: "notes" })).entries, [{ kind: "file", path }]);
  assert.deepEqual(f.calls[0], [
    "projects.searchEntries",
    { cwd: "server/worktree", query: "notes", kind: "file", limit: 80 },
  ]);
  const denied = fixture({ scopes: [] });
  assert.ok((await denied.cmd("search")).error);
  assert.equal(denied.calls.length, 0);
});
