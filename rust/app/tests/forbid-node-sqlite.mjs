// Preload in native integration tests to catch both ESM imports and lazy CommonJS requires.
import { registerHooks } from "node:module";

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "node:sqlite")
      throw new Error("Native integration loaded node:sqlite from " + context.parentURL);
    return nextResolve(specifier, context);
  },
});
