import * as NodeModule from "node:module";
// @effect-diagnostics-next-line nodeBuiltinImport:off -- Addon resolution runs synchronously before Effect services load.
import * as NodePath from "node:path";

import * as HostProcess from "@t3tools/shared/HostProcess";

export function loadRustAddon<T>(
  pathEnv: string,
  rollbackEnv: string,
  methods: ReadonlyArray<keyof T>,
): T | undefined {
  const env = HostProcess.Environment.defaultValue();
  const path = env[pathEnv];
  if (!path || env[rollbackEnv] === "original") return undefined;
  if (!NodePath.isAbsolute(path)) throw new Error(`${pathEnv} must be an absolute path`);

  const addon = NodeModule.createRequire(import.meta.url)(path) as Partial<T> | undefined;
  if (!addon || methods.some((name) => typeof addon[name] !== "function")) {
    throw new Error(`${pathEnv} does not provide the requested Rust addon functions`);
  }
  return addon as T;
}
