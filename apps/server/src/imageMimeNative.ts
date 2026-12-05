import * as original from "./imageMime.ts";
import { loadRustAddon } from "./rustAddon.ts";

export { SAFE_IMAGE_FILE_EXTENSIONS } from "./imageMime.ts";

const native = loadRustAddon<{
  parseBase64DataUrl(dataUrl: string): string;
  inferImageExtension(input: string): string;
}>(
  "T3CODE_RUST_IMAGE_DATA_URL",
  "RUST_ANYTHING_UNIT_IMAGEMIME",
  ["parseBase64DataUrl", "inferImageExtension"],
  "imagemime_rs.node",
);

export const parseBase64DataUrl: typeof original.parseBase64DataUrl = (dataUrl) => {
  if (!native || !dataUrl.isWellFormed()) return original.parseBase64DataUrl(dataUrl);
  return JSON.parse(native.parseBase64DataUrl(dataUrl)) as ReturnType<
    typeof original.parseBase64DataUrl
  >;
};

export const inferImageExtension: typeof original.inferImageExtension = (input) => {
  if (
    !native ||
    typeof input?.mimeType !== "string" ||
    !input.mimeType.isWellFormed() ||
    (input.fileName !== undefined &&
      (typeof input.fileName !== "string" || !input.fileName.isWellFormed()))
  ) {
    return original.inferImageExtension(input);
  }
  return native.inferImageExtension(JSON.stringify(input));
};
