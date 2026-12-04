import { assetByteRange as parseOriginal } from "./assetByteRange.ts";
import { loadRustAddon } from "../rustAddon.ts";

const native = loadRustAddon<{ assetByteRange(header: string, size: string): string }>(
  "T3CODE_RUST_ASSET_BYTE_RANGE",
  "RUST_ANYTHING_UNIT_ASSET_BYTE_RANGE",
  ["assetByteRange"],
);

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
