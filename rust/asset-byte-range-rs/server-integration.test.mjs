import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const addonPath = fileURLToPath(new URL("asset_byte_range_rs.node", import.meta.url));
const native = createRequire(import.meta.url)(addonPath);
const original = await import("../../apps/server/src/assets/assetByteRange.ts");

test("the asset handler receives native range decisions with bigint offsets", async (t) => {
  process.env.T3CODE_RUST_ASSET_BYTE_RANGE = addonPath;
  const parse = t.mock.method(native, "assetByteRange");
  const server = await import("../../apps/server/src/assets/assetByteRangeNative.ts");
  const fixtures = await readFile(
    new URL("../inputs/asset-byte-range.jsonl", import.meta.url),
    "utf8",
  );
  const cases = fixtures.trim().split(/\r?\n/);
  for (const line of cases) {
    const {
      args: [header, size],
    } = JSON.parse(line);
    const fileSize = BigInt(size.$bigint);
    assert.deepEqual(
      server.assetByteRange(header, fileSize),
      original.assetByteRange(header, fileSize),
      header,
    );
  }
  assert.equal(parse.mock.callCount(), cases.length);
});

test("the rollback switch restores the original asset parser", async () => {
  process.env.RUST_ANYTHING_UNIT_ASSET_BYTE_RANGE = "original";
  process.env.T3CODE_RUST_ASSET_BYTE_RANGE = "intentionally-unavailable";
  const server = await import("../../apps/server/src/assets/assetByteRangeNative.ts?original");
  assert.deepEqual(
    server.assetByteRange("bytes=-3", 10n),
    original.assetByteRange("bytes=-3", 10n),
  );
});
