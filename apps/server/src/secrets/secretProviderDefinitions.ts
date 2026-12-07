import { builtInSecretProviderDefinitions } from "@t3tools/secret-provider-definitions/registry";
import { makeVaultDriver } from "./BuiltInVault.ts";
import * as OnePasswordDriver from "@t3tools/secret-provider-onepassword/server/driver";

/** In the shared registry's order. */
export const builtInSecretProviderDrivers = (
  vaultExecutable: string | undefined,
  stateDir: string,
) => [makeVaultDriver(vaultExecutable, stateDir), OnePasswordDriver.driver] as const;

export const secretProviderDefinitions = builtInSecretProviderDefinitions;
