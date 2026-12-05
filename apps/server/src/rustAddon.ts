import * as NodeModule from "node:module";
// @effect-diagnostics-next-line nodeBuiltinImport:off -- Optional SEA companions are resolved before Effect services load.
import * as NodeFS from "node:fs";
import * as NodeSea from "node:sea";
// @effect-diagnostics-next-line nodeBuiltinImport:off -- Addon resolution runs synchronously before Effect services load.
import * as NodePath from "node:path";

import * as HostProcess from "@t3tools/shared/HostProcess";

/** Record only fixed operation names; provider argv and environments can contain credentials. */
export function recordRustFallback(operation: string) {
  const path = HostProcess.Environment.defaultValue().RUST_ANYTHING_FALLBACK_LOG;
  if (path) {
    try {
      NodeFS.appendFileSync(path, operation + "\n");
    } catch {}
  }
}

export function loadRustAddon<T>(
  pathEnv: string,
  rollbackEnv: string,
  methods: ReadonlyArray<keyof T>,
  bundledName?: string,
): T | undefined {
  const env = HostProcess.Environment.defaultValue();
  const bundled =
    bundledName && NodeSea.isSea()
      ? NodePath.join(NodePath.dirname(process.execPath), bundledName)
      : undefined;
  const path = env[pathEnv] ?? (bundled && NodeFS.existsSync(bundled) ? bundled : undefined);
  if (!path || env[rollbackEnv] === "original") return undefined;
  if (!NodePath.isAbsolute(path)) throw new Error(`${pathEnv} must be an absolute path`);

  const addon = NodeModule.createRequire(import.meta.url)(path) as Partial<T> | undefined;
  if (!addon || methods.some((name) => typeof addon[name] !== "function")) {
    throw new Error(`${pathEnv} does not provide the requested Rust addon functions`);
  }
  return addon as T;
}
