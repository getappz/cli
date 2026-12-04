import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const addonPath = fileURLToPath(new URL("asset_byte_range_rs.node", import.meta.url));
const native = createRequire(import.meta.url)(addonPath);
const original = await import("../../apps/server/src/assets/assetByteRange.ts");
const fixtures = await readFile(
  new URL("../inputs/asset-byte-range.jsonl", import.meta.url),
  "utf8",
);
const cases = fixtures
  .trim()
  .split(/\r?\n/)
  .map((line) => JSON.parse(line));

test("the asset handler receives native range decisions with bigint offsets", async (t) => {
  process.env.T3CODE_RUST_ASSET_BYTE_RANGE = addonPath;
  const parse = t.mock.method(native, "assetByteRange");
  const server = await import("../../apps/server/src/assets/assetByteRangeNative.ts");
  const rangeCases = cases.filter(({ fn }) => fn === "assetByteRange");
  for (const {
    args: [header, size],
  } of rangeCases) {
    const fileSize = BigInt(size.$bigint);
    assert.deepEqual(
      server.assetByteRange(header, fileSize),
      original.assetByteRange(header, fileSize),
      header,
    );
  }
  assert.equal(parse.mock.callCount(), rangeCases.length);
});

test("the rollback switch restores the original asset parser", async () => {
  process.env.RUST_ANYTHING_UNIT_ASSET_BYTE_RANGE = "original";
  process.env.T3CODE_RUST_ASSET_BYTE_RANGE = "intentionally-unavailable";
  const server = await import("../../apps/server/src/assets/assetByteRangeNative.ts?original");
  assert.deepEqual(
    server.assetByteRange("bytes=-3", 10n),
    original.assetByteRange("bytes=-3", 10n),
  );
  assert.equal(
    server.downloadContentDisposition("a🦀b.txt"),
    `attachment; filename="a__b.txt"; filename*=UTF-8''a%F0%9F%A6%80b.txt`,
  );
  assert.equal(server.matchesStaticEtag('"other", *', '"current"'), true);
});

test("download headers use Rust and match TypeScript for Unicode and control characters", async (t) => {
  delete process.env.RUST_ANYTHING_UNIT_ASSET_BYTE_RANGE;
  process.env.T3CODE_RUST_ASSET_BYTE_RANGE = addonPath;
  const format = t.mock.method(native, "downloadContentDisposition");
  const { downloadContentDisposition } = await import("../../apps/server/src/http.ts");
  const filenames = [
    "",
    "report.pdf",
    'report"\\.pdf',
    "résumé '(*).pdf",
    "a🦀b.txt",
    "bad\ud800name\udfff.txt",
    ...Array.from({ length: 256 }, (_, code) => `é${String.fromCharCode(code)}.txt`),
  ];
  for (const filename of filenames) {
    assert.equal(
      downloadContentDisposition(filename),
      original.downloadContentDisposition(filename),
      JSON.stringify(filename),
    );
  }
  assert.equal(downloadContentDisposition(), "attachment");
  assert.equal(format.mock.callCount(), filenames.length);
});

test("static ETag matching uses Rust and preserves original header handling", async (t) => {
  const matches = t.mock.method(native, "matchesStaticEtag");
  const server = await import("../../apps/server/src/assets/assetByteRangeNative.ts");
  const etagCases = cases.filter(({ fn }) => fn === "matchesStaticEtag");
  for (const { args } of etagCases) {
    assert.equal(server.matchesStaticEtag(...args), original.matchesStaticEtag(...args));
  }
  assert.equal(server.matchesStaticEtag('"\ud800"', '"\ufffd"'), false);
  assert.equal(matches.mock.callCount(), etagCases.length);
});

test("static manifest decoding uses Rust and preserves the original immutable asset list", async (t) => {
  const decode = t.mock.method(native, "immutableManifestAssets");
  const server = await import("../../apps/server/src/assets/assetByteRangeNative.ts");
  const manifestCases = cases.filter(({ fn }) => fn === "immutableManifestAssets");
  for (const { args } of manifestCases) {
    assert.deepEqual(
      server.immutableManifestAssets(...args),
      original.immutableManifestAssets(...args),
    );
  }
  const escapedSurrogate = String.raw`{"entry":{"file":"assets/\ud800-12345678.js"}}`;
  assert.deepEqual(
    server.immutableManifestAssets(escapedSurrogate),
    original.immutableManifestAssets(escapedSurrogate),
  );
  assert.equal(decode.mock.callCount(), manifestCases.length + 1);
});
