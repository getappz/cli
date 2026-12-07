import { makeSecretProviderDefinitionRegistry } from "@t3tools/secret-provider-core/shared/definition";
import * as OnePassword from "@t3tools/secret-provider-onepassword/shared/definition";
import { vaultDefinition } from "@t3tools/secret-provider-core/shared/vault";

export {
  vaultDefinition,
  vaultProviderId,
  vaultReferencePrefix,
  withVaultProvider,
} from "@t3tools/secret-provider-core/shared/vault";

export const builtInSecretProviderDefinitions = makeSecretProviderDefinitionRegistry([
  vaultDefinition,
  OnePassword.definition,
]);
