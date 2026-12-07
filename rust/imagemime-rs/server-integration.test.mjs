import * as NodeAssert from "node:assert/strict";
import * as NodeModule from "node:module";
import * as NodeTest from "node:test";
import * as NodeURL from "node:url";

const addonPath = NodeURL.fileURLToPath(new URL("imagemime_rs.node", import.meta.url));
const native = NodeModule.createRequire(import.meta.url)(addonPath);
const legacy = await import("../../apps/server/src/imageMime.ts");

NodeTest.test(
  "the server decodes both native parser results and follows JS for lone surrogates",
  async (t) => {
    process.env.T3CODE_RUST_IMAGE_DATA_URL = addonPath;
    const parse = t.mock.method(native, "parseBase64DataUrl");
    const server = await import("../../apps/server/src/imageMimeNative.ts");
    for (const dataUrl of ["data:IMAGE/PNG;base64,SGVsbG8=", "data:image/png;base64,SGV=bG8="]) {
      NodeAssert.default.deepEqual(
        server.parseBase64DataUrl(dataUrl),
        legacy.parseBase64DataUrl(dataUrl),
      );
    }
    const loneSurrogate = "data:image/\ud800;base64,ZA==";
    NodeAssert.default.deepEqual(
      server.parseBase64DataUrl(loneSurrogate),
      legacy.parseBase64DataUrl(loneSurrogate),
    );
    NodeAssert.default.equal(parse.mock.callCount(), 2);

    const infer = t.mock.method(native, "inferImageExtension");
    for (const input of [
      { mimeType: "IMAGE/TIFF", fileName: "photo.jpg" },
      { mimeType: "image/tiff; profile=1", fileName: "photo.jpg" },
      { mimeType: "unknown", fileName: "photo.ICO" },
      { mimeType: "unknown" },
    ]) {
      NodeAssert.default.equal(
        server.inferImageExtension(input),
        legacy.inferImageExtension(input),
      );
    }
    NodeAssert.default.equal(infer.mock.callCount(), 4);

    // Check the entire pinned catalog so a default extension outside the allowlist stays excluded.
    const { default: catalog } =
      await import("../../apps/server/node_modules/effect/dist/http/internal/mimeTypes.js");
    for (const type of Object.keys(catalog)) {
      for (const mimeType of [type, ` ${type.toUpperCase()}; profile=1`]) {
        NodeAssert.default.equal(
          server.inferImageExtension({ mimeType }),
          legacy.inferImageExtension({ mimeType }),
          mimeType,
        );
      }
    }
  },
);

NodeTest.test(
  "the Rust Anything rollback switch preserves attachment parsing without the addon",
  async () => {
    process.env.RUST_ANYTHING_UNIT_IMAGEMIME = "original";
    process.env.T3CODE_RUST_IMAGE_DATA_URL = "intentionally-unavailable";
    const server = await import("../../apps/server/src/imageMimeNative.ts?original");
    const dataUrl = "data:IMAGE/PNG;base64,SGVs bG8=";
    NodeAssert.default.deepEqual(
      server.parseBase64DataUrl(dataUrl),
      legacy.parseBase64DataUrl(dataUrl),
    );
    NodeAssert.default.equal(server.inferImageExtension({ mimeType: "image/png" }), ".png");
  },
);
