import {
  SecretProviderId,
  SecretProviderKind,
  type SecretProviderConfig,
  type ServerSettings,
} from "@t3tools/contracts";
import { defineSecretProvider } from "./definition.ts";
import * as Schema from "effect/Schema";

export const vaultProviderId = SecretProviderId.make("T3CodeBuiltInVault");
export const vaultReferencePrefix = "vault://";
export const vaultDefinition = defineSecretProvider({
  kind: SecretProviderKind.make("t3_vault"),
  label: "Appz Studio Vault",
  configSchema: Schema.Struct({}),
  isReference: (reference) => /^vault:\/\/[A-Za-z0-9._-]{1,128}$/.test(reference),
  referencePlaceholder: "vault://example-token",
  invalidReferenceMessage: "Use a vault reference like vault://example-token.",
});

const vaultProvider: SecretProviderConfig = {
  kind: vaultDefinition.kind,
  label: vaultDefinition.label,
  config: {},
};

export function withVaultProvider(
  providers: ServerSettings["secretProviders"],
): ServerSettings["secretProviders"] {
  const configured = Object.fromEntries(
    Object.entries(providers).filter(([, provider]) => provider.kind !== vaultDefinition.kind),
  );
  if (Object.hasOwn(configured, vaultProviderId)) return configured;
  return { [vaultProviderId]: vaultProvider, ...configured };
}
