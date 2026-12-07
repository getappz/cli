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
          [NodePath.join(stateDir, "vault.json")],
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
