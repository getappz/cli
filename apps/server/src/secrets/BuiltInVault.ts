// @effect-diagnostics nodeBuiltinImport:off -- The vault is a native executable with a private stdin pipe.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as HostProcess from "@t3tools/shared/HostProcess";
import {
  vaultDefinition,
  vaultReferencePrefix,
} from "@t3tools/secret-provider-definitions/registry";
import { defineSecretProviderDriver } from "@t3tools/secret-provider-core/server/driver";
import { type VaultOperation, VaultStatus } from "@t3tools/contracts";
import * as Option from "effect/Option";
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";

const decodeVaultStatus = Schema.decodeUnknownOption(VaultStatus);

function vaultFilePath(stateDir: string): string {
  const override = process.env.T3CODE_VAULT_FILE;
  if (override && NodePath.isAbsolute(override)) return override;
  const home = NodePath.dirname(stateDir);
  const global = NodePath.join(home, "vault.json");
  const legacy = NodePath.join(stateDir, "vault.json");
  if (NodeFS.existsSync(global) || !NodeFS.existsSync(legacy)) return global;
  return legacy;
}

function migrateStateVaultToGlobal(home: string, stateDir: string): void {
  const global = NodePath.join(home, "vault.json");
  const legacy = NodePath.join(stateDir, "vault.json");
  if (NodeFS.existsSync(global) || !NodeFS.existsSync(legacy)) return;
  try {
    NodeFS.mkdirSync(home, { recursive: true });
    const tmp = NodePath.join(home, "vault.json.migrate.tmp");
    NodeFS.copyFileSync(legacy, tmp);
    NodeFS.renameSync(tmp, global);
    const archived = NodePath.join(stateDir, "vault.json.migrated");
    try {
      NodeFS.renameSync(legacy, archived);
    } catch (error) {
      console.warn(`Vault migrated to ${global} but could not archive ${legacy}:`, error);
    }
  } catch (error) {
    console.warn(`Could not migrate vault to ${global}:`, error);
  }
}

function vaultExecutableCandidates(): string[] {
  const override = process.env.T3CODE_VAULT_PATH;
  const executable = process.execPath.toLowerCase().endsWith(".exe") ? "t3-vault.exe" : "t3-vault";
  const executableDirectory = NodePath.dirname(process.execPath);
  return [
    ...(override && NodePath.isAbsolute(override) ? [override] : []),
    NodePath.join(executableDirectory, executable),
    NodePath.join(executableDirectory, "resources/vault", executable),
    NodePath.join(executableDirectory, "../Resources/vault", executable),
    NodePath.join(import.meta.dirname, executable),
    NodePath.resolve(import.meta.dirname, "../../../../native/vault/target/release", executable),
    NodePath.resolve(import.meta.dirname, "../../../native/vault/target/release", executable),
  ];
}

function mergeDevVaultIntoGlobal(home: string): void {
  const global = NodePath.join(home, "vault.json");
  const devVault = NodePath.join(home, "dev", "vault.json");
  if (!NodeFS.existsSync(global) || !NodeFS.existsSync(devVault)) return;
  const command = vaultExecutableCandidates().find(NodeFS.existsSync);
  if (!command) return;
  try {
    const stdout = NodeChildProcess.execFileSync(command, [global], {
      input: JSON.stringify({ action: "mergeFrom", sourcePath: devVault }),
      timeout: 30_000,
      maxBuffer: 8 * 1024 * 1024,
      windowsHide: true,
    }).toString();
    const response = JSON.parse(stdout) as { status?: string };
    if (response.status === "merged") {
      const archived = NodePath.join(home, "dev", "vault.json.migrated");
      try {
        NodeFS.renameSync(devVault, archived);
      } catch (error) {
        console.warn(`Vault merged but could not archive ${devVault}:`, error);
      }
    }
  } catch (error) {
    console.warn(`Could not merge dev vault into ${global}:`, error);
  }
}

/** Moves legacy `userdata` / `dev` / active-state `vault.json` to `{home}/vault.json`. */
export function migrateLegacyVaultOnStartup(stateDir: string): void {
  if (process.env.T3CODE_VAULT_FILE?.trim()) return;
  const home = NodePath.dirname(stateDir);
  const global = NodePath.join(home, "vault.json");
  migrateStateVaultToGlobal(home, NodePath.join(home, "userdata"));
  if (!NodeFS.existsSync(global)) {
    migrateStateVaultToGlobal(home, NodePath.join(home, "dev"));
  }
  mergeDevVaultIntoGlobal(home);
  if (!NodeFS.existsSync(global)) {
    migrateStateVaultToGlobal(home, stateDir);
  }
}

export const findVaultExecutable = Effect.gen(function* () {
  const platform = yield* HostProcess.Platform;
  const executable = platform === "win32" ? "t3-vault.exe" : "t3-vault";
  const executableDirectory = NodePath.dirname(yield* HostProcess.ExecutablePath);
  const { T3CODE_VAULT_PATH: override } = yield* HostProcess.Environment;
  const candidates = [
    ...(override && NodePath.isAbsolute(override) ? [override] : []),
    NodePath.join(executableDirectory, executable),
    NodePath.join(executableDirectory, "resources/vault", executable),
    NodePath.join(executableDirectory, "../Resources/vault", executable),
    NodePath.join(import.meta.dirname, executable),
    NodePath.resolve(import.meta.dirname, "../../../../native/vault/target/release", executable),
    NodePath.resolve(import.meta.dirname, "../../../native/vault/target/release", executable),
  ];
  return candidates.find(NodeFS.existsSync);
});

function callVault(
  command: string,
  stateDir: string,
  request: VaultOperation | { readonly action: "read"; readonly names: ReadonlyArray<string> },
): Effect.Effect<unknown> {
  return Effect.promise(
    (signal) =>
      new Promise((done) => {
        const child = NodeChildProcess.execFile(
          command,
          [vaultFilePath(stateDir)],
          { signal, timeout: 30_000, maxBuffer: 8 * 1024 * 1024, windowsHide: true },
          (error, stdout) => {
            if (error) return done(undefined);
            try {
              done(JSON.parse(stdout) as unknown);
            } catch {
              done(undefined);
            }
          },
        );
        child.stdin?.on("error", () => {});
        child.stdin?.end(JSON.stringify(request));
      }),
  );
}

export function manageVault(
  command: string | undefined,
  stateDir: string,
  request: VaultOperation,
): Effect.Effect<VaultStatus> {
  if (command === undefined) return Effect.succeed({ status: "unavailable" });
  return callVault(command, stateDir, request).pipe(
    Effect.map((response) =>
      Option.getOrElse(decodeVaultStatus(response), (): VaultStatus => ({
        status: "unavailable",
      })),
    ),
  );
}

export const makeVaultDriver = (command: string | undefined, stateDir: string) =>
  defineSecretProviderDriver({
    kind: vaultDefinition.kind,
    definition: vaultDefinition,
    read: (_config, references) => {
      const unreadable = references.map(() => undefined);
      if (command === undefined) return Effect.succeed(unreadable);
      return callVault(command, stateDir, {
        action: "read",
        names: references.map((reference) => reference.slice(vaultReferencePrefix.length)),
      }).pipe(
        Effect.map((response) => {
          if (typeof response !== "object" || response === null || !("values" in response)) {
            return unreadable;
          }
          const { values } = response;
          if (!Array.isArray(values) || values.length !== references.length) return unreadable;
          return values.map((value: unknown) => (typeof value === "string" ? value : undefined));
        }),
      );
    },
  });
