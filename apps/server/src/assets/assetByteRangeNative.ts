import {
  assetByteRange as parseOriginal,
  downloadContentDisposition as formatOriginal,
  immutableManifestAssets as readOriginalManifest,
  matchesStaticEtag as matchOriginal,
} from "./assetByteRange.ts";
import { loadRustAddon } from "../rustAddon.ts";

const native = loadRustAddon<{
  assetByteRange(header: string, size: string): string;
  downloadContentDisposition?(fileName: string): string;
  immutableManifestAssets?(source: string): string;
  matchesStaticEtag?(ifNoneMatch: string, opaqueTag: string): boolean;
}>("T3CODE_RUST_ASSET_BYTE_RANGE", "RUST_ANYTHING_UNIT_ASSET_BYTE_RANGE", ["assetByteRange"]);

export function downloadContentDisposition(fileName?: string): string {
  if (fileName === undefined) return "attachment";
  if (typeof native?.downloadContentDisposition !== "function") {
    return formatOriginal(fileName);
  }
  return native.downloadContentDisposition(fileName.toWellFormed());
}

export const matchesStaticEtag: typeof matchOriginal = (ifNoneMatch, opaqueTag) => {
  if (
    typeof native?.matchesStaticEtag !== "function" ||
    !ifNoneMatch.isWellFormed() ||
    !opaqueTag.isWellFormed()
  ) {
    return matchOriginal(ifNoneMatch, opaqueTag);
  }
  return native.matchesStaticEtag(ifNoneMatch, opaqueTag);
};

export const immutableManifestAssets: typeof readOriginalManifest = (source) => {
  if (typeof native?.immutableManifestAssets === "function" && source.isWellFormed()) {
    const assets = JSON.parse(
      native.immutableManifestAssets(source),
    ) as ReadonlyArray<string> | null;
    if (assets !== null) return assets;
  }
  return readOriginalManifest(source);
};

type NativeRange =
  | { _tag: "Unsatisfiable" }
  | {
      _tag: "Range";
      offset: { $bigint: string };
      bytesToRead: { $bigint: string };
      contentRange: string;
    };

export const assetByteRange: typeof parseOriginal = (header, size) => {
  if (!native || typeof size !== "bigint" || !header.isWellFormed()) {
    return parseOriginal(header, size);
  }
  const range = JSON.parse(
    native.assetByteRange(header, JSON.stringify({ $bigint: size.toString() })),
  ) as NativeRange | null;
  return range?._tag === "Range"
    ? {
        ...range,
        offset: BigInt(range.offset.$bigint),
        bytesToRead: BigInt(range.bytesToRead.$bigint),
      }
    : range;
};
