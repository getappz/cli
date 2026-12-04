import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const addonPath = fileURLToPath(new URL("gitpatchpath_rs.node", import.meta.url));
const native = createRequire(import.meta.url)(addonPath);
const legacy = await import("../../packages/shared/src/gitPatchPath.ts");

test("server callers use Rust for Git filenames and preserve JS string edge cases", async (t) => {
  process.env.T3CODE_RUST_GIT_PATCH_PATH = addonPath;
  const quote = t.mock.method(native, "quoteGitPatchPath");
  const unquote = t.mock.method(native, "unquoteGitPatchPath");
  const server = await import("../../apps/server/src/vcs/gitPatchPath.ts");

  const filename = "a/café/🚀\t.txt";
  const quoted = server.quoteGitPatchPath(filename);
  assert.equal(quoted, legacy.quoteGitPatchPath(filename));
  assert.equal(server.unquoteGitPatchPath(quoted), filename);
  assert.equal(quote.mock.callCount(), 1);
  assert.equal(unquote.mock.callCount(), 1);

  const loneSurrogate = "a/\ud800";
  assert.equal(server.quoteGitPatchPath(loneSurrogate), loneSurrogate);
  assert.equal(server.unquoteGitPatchPath(loneSurrogate), loneSurrogate);
  const oversized = "a/" + "x".repeat(20_000) + "\\t";
  assert.equal(server.unquoteGitPatchPath(oversized), legacy.unquoteGitPatchPath(oversized));
  assert.equal(quote.mock.callCount(), 1);
  assert.equal(unquote.mock.callCount(), 1);
});

test("the Rust Anything rollback switch keeps server callers on TypeScript", async () => {
  process.env.RUST_ANYTHING_UNIT_GITPATCHPATH = "original";
  process.env.T3CODE_RUST_GIT_PATCH_PATH = "intentionally-unavailable";
  const server = await import("../../apps/server/src/vcs/gitPatchPath.ts?original");
  assert.equal(server.quoteGitPatchPath("a/font\n.txt"), legacy.quoteGitPatchPath("a/font\n.txt"));
});
