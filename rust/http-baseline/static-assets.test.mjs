import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import {
  appendFile,
  mkdir,
  mkdtemp,
  rmdir,
  stat,
  unlink,
  utimes,
  writeFile,
} from "node:fs/promises";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const repo = fileURLToPath(new URL("../../", import.meta.url));
const builtServer = resolve(
  process.argv[2] ?? ".t3/migration-http-target/debug/t3-migration-baseline.exe",
);
const dist = join(repo, "apps", "web", "dist");
const modifiedAt = new Date("2001-02-03T04:05:06Z");
const smallAsset = "console.log('small static fixture');\n";
const largeAsset = "console.log('streaming fixture');\n".repeat(2600);
const exec = promisify(execFile);
const indexAtHigherPriority = join(repo, "apps", "server", "src", "client", "index.html");
assert.equal(
  await stat(indexAtHigherPriority).then(
    () => true,
    (error) => {
      if (error.code === "ENOENT") return false;
      throw error;
    },
  ),
  false,
  "run this test without a higher-priority bundled client",
);

const files = [];
const dirs = [];
async function mkdirFixture(path) {
  await mkdir(path);
  dirs.push(path);
}
async function writeFixture(relative, content) {
  const path = join(dist, relative);
  await writeFile(path, content, { flag: "wx" });
  files.push(path);
  await utimes(path, modifiedAt, modifiedAt);
}

async function rustAnything(args, context) {
  const env = { ...process.env, NO_COLOR: "1", CI: "1", ...context };
  delete env.VITE_DEV_SERVER_URL;
  delete env.T3CODE_MIGRATION_WS_TEST_TOKEN;
  delete env.RUST_ANYTHING_UNIT_BROWSER_CORS;
  const { stdout } = await exec("rust-anything", args, { cwd: repo, env, encoding: "utf8" });
  return stdout;
}

try {
  await mkdirFixture(dist);
  await mkdirFixture(join(dist, "assets"));
  await mkdirFixture(join(dist, ".vite"));
  await writeFixture("index.html", "<!doctype html><p>migration fixture</p>");
  await writeFixture("assets/migration-small-12345678.js", smallAsset);
  await writeFixture("assets/migration-large-12345678.js", largeAsset);
  await writeFixture("assets/migration-unlisted-12345678.js", "console.log('unlisted fixture');\n");
  await writeFixture("assets/migration-style-12345678.css", "body { color: blue; }\n");
  await writeFixture(
    "assets/migration-image-12345678.svg",
    '<svg xmlns="http://www.w3.org/2000/svg"/>',
  );
  await writeFixture(
    ".vite/manifest.json",
    JSON.stringify({
      entry: {
        file: "assets/migration-small-12345678.js",
        css: ["assets/migration-style-12345678.css"],
        assets: ["assets/migration-image-12345678.svg"],
      },
      chunk: { file: "assets/migration-large-12345678.js" },
    }),
  );

  const scratch = join(repo, ".t3");
  await mkdir(scratch, { recursive: true });
  const replayDir = await mkdtemp(join(scratch, "migration-static-replay-"));
  const launcher = fileURLToPath(new URL("launch-original.mjs", import.meta.url));
  await rustAnything([
    "app",
    "record",
    replayDir,
    "--http",
    "--ready-timeout",
    "180",
    "--timeout",
    "8",
    "--inputs",
    join(repo, "rust", "inputs", "http-static.jsonl"),
    "--no-traps",
    "--",
    "node",
    launcher,
    "{port}",
  ]);
  // The recorder omits validators and length, but this fixture has fixed values.
  for (const [name, content, hasLength] of [
    ["static-head", largeAsset, true],
    ["static-head-gzip", largeAsset, false],
    ["static-head-browser", largeAsset, false],
    ["static-head-deflate", largeAsset, false],
    ["static-head-weighted", largeAsset, false],
    ["static-head-wildcard", largeAsset, false],
    ["static-head-encoding-priority", largeAsset, false],
    ["static-stream", largeAsset, true],
    ["static-stream-encoding-excluded", largeAsset, true],
    ["static-stream-encoding-malformed", largeAsset, true],
    ["static-stream-encoding-unsupported", largeAsset, true],
    ["static-revalidation", smallAsset, false],
    ["static-etag-weak", largeAsset, false],
    ["static-date-current", smallAsset, false],
    ["static-date-head", largeAsset, false],
  ]) {
    const length = Buffer.byteLength(content);
    const lengthHeader = hasLength ? `content-length = "${length}"\n` : "";
    await appendFile(
      join(replayDir, "rust", "app-cases", "http", `${name}.toml`),
      `\n${lengthHeader}etag = 'W/"${length.toString(16)}-${modifiedAt.getTime().toString(16)}"'\nlast-modified = "${modifiedAt.toUTCString()}"\n`,
    );
  }
  const replay = ["app", "replay", replayDir, "--build", builtServer];
  const original = await rustAnything(replay, { RUST_ANYTHING_UNIT_STATIC_ASSETS: "original" });
  assert.match(original, /26\/26 cases passed/);
  assert.match(original, /\(26\/26\)/);
  const native = await rustAnything(replay, { RUST_ANYTHING_UNIT_STATIC_ASSETS: "" });
  assert.match(native, /26\/26 cases passed/);
  assert.match(native, /\(5\/26\)/);
  process.stdout.write(native);
} finally {
  for (const path of files.reverse()) await unlink(path);
  for (const path of dirs.reverse()) await rmdir(path);
}
