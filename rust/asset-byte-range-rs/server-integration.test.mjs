import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodeModule from "node:module";
import * as NodeTest from "node:test";
import * as NodeURL from "node:url";

const addonPath = NodeURL.fileURLToPath(new URL("asset_byte_range_rs.node", import.meta.url));
const native = NodeModule.createRequire(import.meta.url)(addonPath);
const original = await import("../../apps/server/src/assets/assetByteRange.ts");
const fixtures = await NodeFSP.readFile(
  new URL("../inputs/asset-byte-range.jsonl", import.meta.url),
  "utf8",
);
const cases = fixtures
  .trim()
  .split(/\r?\n/)
  .map((line) => JSON.parse(line));

NodeTest.test(
  "the asset handler receives native range decisions with bigint offsets",
  async (t) => {
    process.env.T3CODE_RUST_ASSET_BYTE_RANGE = addonPath;
    const parse = t.mock.method(native, "assetByteRange");
    const server = await import("../../apps/server/src/assets/assetByteRangeNative.ts");
    const rangeCases = cases.filter(({ fn }) => fn === "assetByteRange");
    for (const {
      args: [header, size],
    } of rangeCases) {
      const fileSize = BigInt(size.$bigint);
      NodeAssert.default.deepEqual(
        server.assetByteRange(header, fileSize),
        original.assetByteRange(header, fileSize),
        header,
      );
    }
    NodeAssert.default.equal(parse.mock.callCount(), rangeCases.length);
  },
);

NodeTest.test("the rollback switch restores the original asset parser", async () => {
  process.env.RUST_ANYTHING_UNIT_ASSET_BYTE_RANGE = "original";
  process.env.T3CODE_RUST_ASSET_BYTE_RANGE = "intentionally-unavailable";
  const server = await import("../../apps/server/src/assets/assetByteRangeNative.ts?original");
  NodeAssert.default.deepEqual(
    server.assetByteRange("bytes=-3", 10n),
    original.assetByteRange("bytes=-3", 10n),
  );
  NodeAssert.default.equal(
    server.downloadContentDisposition("a🦀b.txt"),
    `attachment; filename="a__b.txt"; filename*=UTF-8''a%F0%9F%A6%80b.txt`,
  );
  NodeAssert.default.equal(server.matchesStaticEtag('"other", *', '"current"'), true);
});

NodeTest.test(
  "download headers use Rust and match TypeScript for Unicode and control characters",
  async (t) => {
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
      NodeAssert.default.equal(
        downloadContentDisposition(filename),
        original.downloadContentDisposition(filename),
        JSON.stringify(filename),
      );
    }
    NodeAssert.default.equal(downloadContentDisposition(), "attachment");
    NodeAssert.default.equal(format.mock.callCount(), filenames.length);
  },
);

NodeTest.test(
  "static ETag matching uses Rust and preserves original header handling",
  async (t) => {
    const matches = t.mock.method(native, "matchesStaticEtag");
    const server = await import("../../apps/server/src/assets/assetByteRangeNative.ts");
    const etagCases = cases.filter(({ fn }) => fn === "matchesStaticEtag");
    for (const { args } of etagCases) {
      NodeAssert.default.equal(
        server.matchesStaticEtag(...args),
        original.matchesStaticEtag(...args),
      );
    }
    NodeAssert.default.equal(server.matchesStaticEtag('"\ud800"', '"\ufffd"'), false);
    NodeAssert.default.equal(matches.mock.callCount(), etagCases.length);
  },
);

NodeTest.test(
  "static manifest decoding uses Rust and preserves the original immutable asset list",
  async (t) => {
    const decode = t.mock.method(native, "immutableManifestAssets");
    const server = await import("../../apps/server/src/assets/assetByteRangeNative.ts");
    const manifestCases = cases.filter(({ fn }) => fn === "immutableManifestAssets");
    for (const { args } of manifestCases) {
      NodeAssert.default.deepEqual(
        server.immutableManifestAssets(...args),
        original.immutableManifestAssets(...args),
      );
    }
    const escapedSurrogate = String.raw`{"entry":{"file":"assets/\ud800-12345678.js"}}`;
    NodeAssert.default.deepEqual(
      server.immutableManifestAssets(escapedSurrogate),
      original.immutableManifestAssets(escapedSurrogate),
    );
    NodeAssert.default.equal(decode.mock.callCount(), manifestCases.length + 1);
  },
);
