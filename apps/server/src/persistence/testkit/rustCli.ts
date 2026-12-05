// @effect-diagnostics nodeBuiltinImport:off
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as HostProcess from "@t3tools/shared/HostProcess";

const cli =
  HostProcess.Environment.defaultValue().T3CODE_RUST_MIGRATOR ??
  HostProcess.Environment.defaultValue().T3CODE_RUST_SCHEMA_WORKER ??
  NodePath.resolve(
    import.meta.dirname,
    "../../../../../rust/app/target/debug",
    HostProcess.Platform.defaultValue() === "win32" ? "t3.exe" : "t3",
  );

export const rustDatabaseEnvironment: NodeJS.ProcessEnv = NodeFS.existsSync(cli)
  ? {
      T3CODE_RUST_MIGRATOR: cli,
      T3CODE_RUST_SCHEMA_WORKER: cli,
      T3CODE_RUST_V1_SNAPSHOT_CLI: cli,
      T3CODE_RUST_SQLITE_WORKER: cli,
    }
  : {};
