import * as NodeAssert from "node:assert/strict";
import * as NodeModule from "node:module";
import * as NodeTest from "node:test";
import * as NodeURL from "node:url";

const addonPath = NodeURL.fileURLToPath(new URL("gitpatchpath_rs.node", import.meta.url));
const native = NodeModule.createRequire(import.meta.url)(addonPath);
const legacy = await import("../../packages/shared/src/gitPatchPath.ts");

NodeTest.test(
  "server callers use Rust for Git filenames and preserve JS string edge cases",
  async (t) => {
    process.env.T3CODE_RUST_GIT_PATCH_PATH = addonPath;
    const quote = t.mock.method(native, "quoteGitPatchPath");
    const unquote = t.mock.method(native, "unquoteGitPatchPath");
    const server = await import("../../apps/server/src/vcs/gitPatchPath.ts");

    const filename = "a/café/🚀\t.txt";
    const quoted = server.quoteGitPatchPath(filename);
    NodeAssert.default.equal(quoted, legacy.quoteGitPatchPath(filename));
    NodeAssert.default.equal(server.unquoteGitPatchPath(quoted), filename);
    NodeAssert.default.equal(quote.mock.callCount(), 1);
    NodeAssert.default.equal(unquote.mock.callCount(), 1);

    const loneSurrogate = "a/\ud800";
    NodeAssert.default.equal(server.quoteGitPatchPath(loneSurrogate), loneSurrogate);
    NodeAssert.default.equal(server.unquoteGitPatchPath(loneSurrogate), loneSurrogate);
    const oversized = "a/" + "x".repeat(20_000) + "\\t";
    NodeAssert.default.equal(
      server.unquoteGitPatchPath(oversized),
      legacy.unquoteGitPatchPath(oversized),
    );
    NodeAssert.default.equal(quote.mock.callCount(), 1);
    NodeAssert.default.equal(unquote.mock.callCount(), 1);
  },
);

NodeTest.test("the Rust Anything rollback switch keeps server callers on TypeScript", async () => {
  process.env.RUST_ANYTHING_UNIT_GITPATCHPATH = "original";
  process.env.T3CODE_RUST_GIT_PATCH_PATH = "intentionally-unavailable";
  const server = await import("../../apps/server/src/vcs/gitPatchPath.ts?original");
  NodeAssert.default.equal(
    server.quoteGitPatchPath("a/font\n.txt"),
    legacy.quoteGitPatchPath("a/font\n.txt"),
  );
});
