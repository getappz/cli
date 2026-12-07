// @effect-diagnostics nodeBuiltinImport:off -- The service launcher starts before the CLI runtime.
import * as NodeModule from "node:module";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSea from "node:sea";
import * as NodeURL from "node:url";

import { isEntrypoint } from "./entrypoint.ts";

// Loads the CLI outside the launcher's module graph. Packaged builds embed it as a raw asset.
async function loadCliMain(): Promise<typeof import("./binMain.ts")> {
  if (!NodeSea.isSea()) return import("./binMain.ts");

  // Keep the executable's module URL so the CLI finds the web client and native packages beside it.
  const require = NodeModule.createRequire(import.meta.url);
  // require() resolves links in the executable path, such as a Windows junction.
  const cliUrl = NodeURL.pathToFileURL(require.resolve(process.execPath)).href;
  // The CLI's chunks are assets that appear to sit beside the executable. The hooks stay
  // registered because the CLI imports most of its chunks lazily.
  const assets = new Map([[cliUrl, "binMain.mjs"]]);
  for (const key of NodeSea.getAssetKeys()) {
    if (key !== "binMain.mjs") assets.set(new URL(key, cliUrl).href, key);
  }
  NodeModule.registerHooks({
    resolve(specifier, context, next) {
      const { parentURL } = context;
      const url =
        parentURL !== undefined && assets.has(parentURL) && specifier.startsWith("./")
          ? new URL(specifier, parentURL).href
          : undefined;
      if (url === undefined || !assets.has(url)) return next(specifier, context);
      return { url, format: "module", shortCircuit: true };
    },
    load(url, context, next) {
      const asset = assets.get(url);
      if (asset === undefined) return next(url, context);
      return {
        format: "module",
        source: new Uint8Array(NodeSea.getRawAsset(asset)),
        shortCircuit: true,
      };
    },
  });
  return require(process.execPath) as typeof import("./binMain.ts");
}

function ignoreOutputError(): void {}

if (
  isEntrypoint({
    moduleUrl: import.meta.url,
    entryPath: process.argv[1],
    runtimeMain: import.meta.main,
  })
) {
  // Logs go to stdout and stderr, which may be a closed desktop launcher pipe or a log file on
  // a full disk. Node emits a failed write as an unhandled stream error that crashes the process
  // and skips shutdown, so drop the line instead.
  process.stdout.on("error", ignoreOutputError);
  process.stderr.on("error", ignoreOutputError);

  // The launcher owns shutdown until its child exits, so it bypasses the Effect CLI runtime.
  // A service unit passes nothing, or on Windows the launcher's own flags; help and anything
  // else go through the full CLI.
  const launcher =
    process.argv[2] === "__service-launcher" ? await import("./cli/serviceLauncher.ts") : undefined;
  const launcherOptions = launcher?.parseServiceLauncherArgs(process.argv.slice(3));
  if (launcher !== undefined && launcherOptions !== undefined) {
    await launcher.runServiceLauncherCli(launcherOptions);
  } else if (process.argv[2] === "__process-launcher") {
    // Single executables host the launcher here; other builds run it with `node -e`.
    const { run } = await import("@effect/platform-node-shared/NodeChildProcessProxy");
    run();
  } else {
    if (process.argv[2] === "serve" && NodeSea.isSea()) {
      // oxlint-disable-next-line t3code/no-global-process-runtime -- Bootstrap runs before the Effect CLI loads.
      const platform = process.platform;
      const runtime = NodePath.join(
        NodePath.dirname(process.execPath),
        platform === "win32" ? "t3-native.exe" : "t3-native",
      );
      if (NodeFS.existsSync(runtime)) {
        if (platform === "linux") process.env.T3CODE_RUST_CLAUDE_WATCHDOG ??= runtime;
        if (process.env.T3CODE_RUST_HTTP_FRONTEND === undefined) {
          process.env.T3CODE_RUST_HTTP_FRONTEND = runtime;
          process.env.T3CODE_RUST_HTTP_CONFIG_V2_CLI ??= runtime;
        }
        for (const key of [
          "T3CODE_RUST_CLI",
          "T3CODE_RUST_SCHEMA_WORKER",
          "T3CODE_RUST_MIGRATOR",
          "T3CODE_RUST_SQLITE_WORKER",
          "T3CODE_RUST_OWNERSHIP",
          "T3CODE_RUST_PROCESS_PROXY",
          "T3CODE_RUST_V1_SNAPSHOT_CLI",
          "T3CODE_RUST_SERVE_PORT_CLI",
          "T3CODE_RUST_PROVIDER_DISCOVERY_CLI",
          "T3CODE_RUST_IDENTITY_CLI",
        ])
          process.env[key] ??= runtime;
      }
    }
    const { runCliCommand } = await loadCliMain();
    await runCliCommand();
  }
}
