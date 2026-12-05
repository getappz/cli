import * as legacy from "@t3tools/shared/gitPatchPath";

import { loadRustAddon } from "../rustAddon.ts";

const native = loadRustAddon<typeof legacy>(
  "T3CODE_RUST_GIT_PATCH_PATH",
  "RUST_ANYTHING_UNIT_GITPATCHPATH",
  ["quoteGitPatchPath", "unquoteGitPatchPath"],
  "gitpatchpath_rs.node",
);

export function quoteGitPatchPath(path: string): string {
  return native && path.isWellFormed()
    ? native.quoteGitPatchPath(path)
    : legacy.quoteGitPatchPath(path);
}

export function unquoteGitPatchPath(token: string): string {
  // Preserve V8's argument limits for oversized escaped input as well as lone surrogates.
  return native && token.length <= 16_384 && token.isWellFormed()
    ? native.unquoteGitPatchPath(token)
    : legacy.unquoteGitPatchPath(token);
}
