import { expect, it } from "@effect/vitest";

import {
  builtInSecretProviderDrivers,
  secretProviderDefinitions,
} from "./secretProviderDefinitions.ts";

it("runs a driver for every secret provider the server and clients read, in their order", () => {
  expect(builtInSecretProviderDrivers(undefined, "").map((driver) => driver.definition)).toEqual(
    secretProviderDefinitions.definitions,
  );
});
