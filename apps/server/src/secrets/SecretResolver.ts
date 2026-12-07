import * as SecretResolverCore from "@t3tools/secret-provider-core/server/SecretResolver";
import type { ServerSettings } from "@t3tools/contracts";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";

import { withVaultProvider } from "@t3tools/secret-provider-definitions/registry";
import { builtInSecretProviderDrivers } from "./secretProviderDefinitions.ts";
import { findVaultExecutable } from "./BuiltInVault.ts";
import * as ServerConfig from "../config.ts";
import * as Settings from "../serverSettings.ts";

export const layer = Layer.unwrap(
  Effect.gen(function* () {
    const serverSettings = yield* Settings.ServerSettingsService;
    const { stateDir } = yield* ServerConfig.ServerConfig;
    const vaultExecutable = yield* findVaultExecutable;
    return SecretResolverCore.layer({
      drivers: builtInSecretProviderDrivers(vaultExecutable, stateDir),
      secretProviders: serverSettings.getSettings.pipe(
        Effect.map((settings) => settings.secretProviders),
        Effect.orElseSucceed((): ServerSettings["secretProviders"] => ({})),
        Effect.map((providers) => (vaultExecutable ? withVaultProvider(providers) : providers)),
      ),
    });
  }),
);
