import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { once } from "node:events";
import {
  appendFile,
  mkdir,
  mkdtemp,
  readFile,
  rmdir,
  stat,
  unlink,
  utimes,
  writeFile,
} from "node:fs/promises";
import { request as sendRequest } from "node:http";
import { createServer } from "node:net";
import { join, resolve } from "node:path";
import { buffer } from "node:stream/consumers";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { brotliDecompressSync, gunzipSync, inflateSync } from "node:zlib";

const repo = fileURLToPath(new URL("../../", import.meta.url));
const builtServer = resolve(
  process.argv[2] ?? ".t3/migration-http-target/debug/t3-migration-baseline.exe",
);
const dist = join(repo, "apps", "web", "dist");
const modifiedAt = new Date("2001-02-03T04:05:06Z");
const indexHtml = `<!doctype html><p>${"migration fixture ".repeat(100)}</p>`;
const settingsHtml = `<!doctype html><p>${"nested settings fixture ".repeat(100)}</p>`;
const threadHtml = `<!doctype html><p>${"nested thread fixture ".repeat(100)}</p>`;
const previewHtml = `<!doctype html><p>${"EPUB preview fixture ".repeat(100)}</p>`;
const projectHtml = `<!doctype html><p>${"nested project fixture ".repeat(100)}</p>`;
const environmentId = "a3ae1c8d-e1c5-4ab6-b733-73ff4561c54e";
const threadId = "f617bee0-fb33-43a1-8910-c69c9c7a1cf9";
const nestedThreadId = "bf900912-bcb9-4b95-b9f0-22402c76a400";
const projectKey = encodeURIComponent(`${environmentId}:c:\\work trees\\t3code`);
const repositoryKey = encodeURIComponent("github.com/t3tools/t3code");
const smallAsset = "console.log('small static fixture');\n";
const largeAsset = "console.log('streaming fixture');\n".repeat(2600);
const webAssemblyPath = "/assets/migration-module-12345678.wasm";
const imagePath = "/assets/migration-image-12345678.png";
const binaryFixture = Buffer.alloc(2048, 164);
const unlistedAssets = [
  [
    "/assets/migration-unlisted-12345678.js",
    "text/javascript",
    "console.log('unlisted fixture');\n",
  ],
  ["/assets/migration-unlisted-12345678.CSS", "text/css", "body { color: red; }\n"],
  [
    "/assets/migration-unlisted-12345678.svg",
    "image/svg+xml",
    '<svg xmlns="http://www.w3.org/2000/svg"/>',
  ],
  ["/apple-touch-icon.png", "image/png", binaryFixture],
  ["/favicon.ico", "application/octet-stream", binaryFixture],
  ["/manifest.webmanifest", "application/manifest+json", '{"name":"Fixture"}'],
  ["/third-party-licenses.json", "application/json", '{"licenses":[]}'],
  ["/settings/custom.js", "text/javascript", "console.log('custom settings asset');\n"],
  [
    "/.well-known/apple-app-site-association.json",
    "application/json",
    '{"applinks":{"details":[]}}',
  ],
  ["/.well-known/assetlinks.json", "application/json", "[]"],
];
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

function replayEnv(context) {
  const env = { ...process.env, NO_COLOR: "1", CI: "1", ...context };
  delete env.VITE_DEV_SERVER_URL;
  delete env.T3CODE_MIGRATION_WS_TEST_TOKEN;
  delete env.RUST_ANYTHING_UNIT_BROWSER_CORS;
  return env;
}

async function rustAnything(args, context) {
  const { stdout } = await exec("rust-anything", args, {
    cwd: repo,
    env: replayEnv(context),
    encoding: "utf8",
  });
  return stdout;
}

async function checkLiveAssets(replayDir, mode) {
  const reservation = createServer().listen(0, "127.0.0.1");
  await once(reservation, "listening");
  const { port } = reservation.address();
  reservation.close();
  await once(reservation, "close");

  const fallbackLog = join(replayDir, `${mode}-live-fallback.log`);
  const child = spawn(builtServer, {
    cwd: repo,
    env: replayEnv({
      PORT: String(port),
      RUST_ANYTHING_FALLBACK_LOG: fallbackLog,
      RUST_ANYTHING_UNIT_STATIC_ASSETS: mode === "original" ? mode : "",
    }),
    stdio: "ignore",
    windowsHide: true,
  });
  const exited = once(child, "exit");
  void exited.catch(() => {});
  try {
    const base = `http://127.0.0.1:${port}`;
    const asset = "/assets/migration-large-12345678.js";
    const request = async (path, headers, method = "GET") => {
      const pending = sendRequest(new URL(path, base), {
        headers,
        method,
        signal: AbortSignal.timeout(2_000),
      });
      const received = once(pending, "response");
      pending.end();
      const [response] = await received;
      return response;
    };
    const deadline = Date.now() + 180_000;
    let gzip;
    while (!gzip && Date.now() < deadline && child.exitCode === null) {
      gzip = await request(asset, { "accept-encoding": "gzip" }).catch(() => undefined);
      if (!gzip) await sleep(100);
    }
    assert.ok(gzip, "the test server must start");
    const expected = Buffer.from(largeAsset);
    const conditional = await request(asset, {
      range: "bytes=0-7",
      "if-range": '"different"',
      "if-match": '"different"',
      "if-unmodified-since": "Sun, 01 Jan 1995 00:00:00 GMT",
      "accept-encoding": ["gzip", "br"],
    });
    assert.equal(conditional.statusCode, 200);
    assert.equal(conditional.headers["content-range"], undefined);
    assert.equal(conditional.headers["content-encoding"], "br");
    assert.deepEqual(brotliDecompressSync(await buffer(conditional)), expected);
    for (const [encoding, decode] of Object.entries({
      gzip: gunzipSync,
      br: brotliDecompressSync,
      deflate: inflateSync,
    })) {
      const response =
        encoding === "gzip" ? gzip : await request(asset, { "accept-encoding": encoding });
      assert.equal(response.statusCode, 200, encoding);
      assert.equal(response.headers["content-encoding"], encoding);
      assert.equal(response.headers["content-length"], undefined, encoding);
      assert.equal(response.headers["vary"], "Accept-Encoding", encoding);
      assert.equal(
        response.headers.etag,
        `W/"${expected.length.toString(16)}-${modifiedAt.getTime().toString(16)}"`,
      );
      assert.equal(response.headers["last-modified"], modifiedAt.toUTCString(), encoding);
      assert.deepEqual(decode(await buffer(response)), expected, encoding);
    }
    for (const [path, html, method = "GET"] of [
      ["/index.html", indexHtml],
      ["/settings/general", indexHtml],
      [`/${environmentId}/${threadId}`, indexHtml],
      ["/settings/about", settingsHtml],
      ["/settings/about/", settingsHtml, "HEAD"],
      [`/threads/${environmentId}/${nestedThreadId}`, threadHtml],
      ["/pair", indexHtml],
      ["/approve-agent/", indexHtml, "HEAD"],
      ["/usage", indexHtml],
      [`/projects/${projectKey}?review=1`, projectHtml],
      [`/projects/${repositoryKey}`, indexHtml],
      [`/draft/${threadId}`, indexHtml],
      ["/linked/v/e/t/", indexHtml, "HEAD"],
      ["/epub-preview.html", previewHtml],
    ]) {
      const head = method === "HEAD";
      const page = await request(
        path,
        { "accept-encoding": head ? "identity" : "gzip", "if-none-match": "*" },
        method,
      );
      assert.equal(page.statusCode, 200, path);
      assert.equal(page.headers["content-type"], "text/html; charset=utf-8");
      assert.equal(page.headers["content-encoding"], head ? undefined : "gzip");
      assert.equal(
        page.headers["content-length"],
        head ? String(Buffer.byteLength(html)) : undefined,
      );
      assert.equal(page.headers["cache-control"], "no-cache");
      assert.equal(page.headers["content-security-policy"], "frame-ancestors 'none'");
      assert.equal(page.headers["x-frame-options"], "DENY");
      assert.equal(page.headers["access-control-allow-origin"], "*");
      assert.equal(page.headers.vary, "Accept-Encoding");
      assert.equal(page.headers.etag, undefined);
      assert.equal(page.headers["last-modified"], undefined);
      const body = await buffer(page);
      assert.deepEqual(head ? body : gunzipSync(body), Buffer.from(head ? "" : html), path);
    }
    for (const [path, mime, content] of unlistedAssets) {
      const unlisted = await request(path, { "accept-encoding": "identity" });
      const tag = `W/"${Buffer.byteLength(content).toString(16)}-${modifiedAt.getTime().toString(16)}"`;
      assert.equal(unlisted.statusCode, 200, path);
      assert.equal(unlisted.headers["content-type"], mime, path);
      assert.equal(unlisted.headers["cache-control"], "no-cache", path);
      assert.equal(unlisted.headers.etag, tag, path);
      assert.equal(unlisted.headers["last-modified"], modifiedAt.toUTCString(), path);
      assert.deepEqual(await buffer(unlisted), Buffer.from(content), path);
      const unchanged = await request(path, { "if-none-match": tag });
      assert.equal(unchanged.statusCode, 304, path);
      assert.equal(unchanged.headers["cache-control"], "no-cache", path);
      assert.equal(unchanged.headers.etag, tag, path);
      assert.equal((await buffer(unchanged)).length, 0, path);
    }
    const acceptGzip = { "accept-encoding": "gzip" };
    for (const method of ["GET", "HEAD"]) {
      const expectedBody = method === "GET" ? binaryFixture : Buffer.alloc(0);
      const wasm = await request(webAssemblyPath, acceptGzip, method);
      assert.equal(wasm.statusCode, 200, method);
      assert.equal(wasm.headers["content-type"], "application/wasm", method);
      assert.equal(wasm.headers["content-encoding"], "gzip", method);
      assert.equal(wasm.headers.vary, "Accept-Encoding", method);
      const wasmBody = await buffer(wasm);
      assert.deepEqual(method === "GET" ? gunzipSync(wasmBody) : wasmBody, expectedBody, method);

      const png = await request(imagePath, acceptGzip, method);
      assert.equal(png.statusCode, 200, method);
      assert.equal(png.headers["content-type"], "image/png", method);
      assert.equal(png.headers["content-encoding"], undefined, method);
      assert.equal(png.headers["content-length"], String(binaryFixture.length), method);
      assert.equal(png.headers["cache-control"], "public, max-age=31536000, immutable");
      assert.equal(png.headers.vary, undefined, method);
      assert.deepEqual(await buffer(png), expectedBody, method);
    }
    const unchangedImage = await request(imagePath, { ...acceptGzip, "if-none-match": "*" });
    assert.equal(unchangedImage.statusCode, 304);
    assert.equal(unchangedImage.headers.vary, "Accept-Encoding");
    assert.equal((await buffer(unchangedImage)).length, 0);
    if (mode === "rust") {
      assert.equal(
        await readFile(fallbackLog, "utf8"),
        "",
        "live asset requests must be served by Rust",
      );
    }
    const projectFile = await request("/projects/fixture.txt", { "accept-encoding": "identity" });
    assert.equal(projectFile.statusCode, 200);
    assert.equal(projectFile.headers["content-type"], "text/plain");
    assert.equal((await buffer(projectFile)).toString(), "existing project file\n");
    const discoveryPaths = [
      "/.well-known/t3/environment",
      "/.well-known/oauth-authorization-server",
    ];
    for (const path of discoveryPaths) {
      const discovery = await request(path, { "accept-encoding": "identity" });
      assert.equal(discovery.statusCode, 200, path);
      assert.match(discovery.headers["content-type"], /^application\/json\b/, path);
      await buffer(discovery);
    }
    if (mode === "rust") {
      assert.equal(
        await readFile(fallbackLog, "utf8"),
        ["/projects/fixture.txt", ...discoveryPaths].map((path) => `GET ${path}\n`).join(""),
      );
    }
  } finally {
    child.kill();
    await exited;
  }
}

try {
  await mkdirFixture(dist);
  await mkdirFixture(join(dist, "assets"));
  await mkdirFixture(join(dist, ".vite"));
  await mkdirFixture(join(dist, ".well-known"));
  await mkdirFixture(join(dist, "settings"));
  await mkdirFixture(join(dist, "settings", "about"));
  await mkdirFixture(join(dist, "threads"));
  await mkdirFixture(join(dist, "threads", environmentId));
  await mkdirFixture(join(dist, "threads", environmentId, nestedThreadId));
  await mkdirFixture(join(dist, "projects"));
  await mkdirFixture(join(dist, "projects", projectKey));
  await mkdirFixture(join(dist, "projects", repositoryKey));
  await writeFixture("index.html", indexHtml);
  await writeFixture("epub-preview.html", previewHtml);
  await writeFixture("settings/about/index.html", settingsHtml);
  await writeFixture(`threads/${environmentId}/${nestedThreadId}/index.html`, threadHtml);
  await writeFixture(`projects/${projectKey}/index.html`, projectHtml);
  await writeFixture(`projects/${repositoryKey}/index.html`, projectHtml);
  await writeFixture("projects/fixture.txt", "existing project file\n");
  await writeFixture("assets/migration-small-12345678.js", smallAsset);
  await writeFixture("assets/migration-large-12345678.js", largeAsset);
  await writeFixture(webAssemblyPath.slice(1), binaryFixture);
  await writeFixture(imagePath.slice(1), binaryFixture);
  for (const [path, , content] of unlistedAssets) {
    await writeFixture(path.slice(1), content);
  }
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
        assets: [
          "assets/migration-image-12345678.svg",
          webAssemblyPath.slice(1),
          imagePath.slice(1),
        ],
      },
      chunk: { file: "assets/migration-large-12345678.js" },
    }),
  );

  const scratch = join(repo, ".t3");
  await mkdir(scratch, { recursive: true });
  const replayDir = await mkdtemp(join(scratch, "migration-static-replay-"));
  // Encoded bytes can differ between compressors for the same asset.
  await checkLiveAssets(replayDir, "rust");
  await checkLiveAssets(replayDir, "original");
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
  for (const name of [
    "static-spa",
    "static-index-head",
    "static-settings-page",
    "static-settings-deep-link",
    "static-settings-head",
    "static-thread-link",
    "static-thread-refresh",
    "static-pair-page",
    "static-approve-agent-head",
    "static-usage-page",
    "static-repository-project-page",
    "static-draft-page",
    "static-linked-page-head",
  ]) {
    await appendFile(
      join(replayDir, "rust", "app-cases", "http", `${name}.toml`),
      `\ncontent-length = "${Buffer.byteLength(indexHtml)}"\n`,
    );
  }
  const replay = ["app", "replay", replayDir, "--build", builtServer];
  const original = await rustAnything(replay, { RUST_ANYTHING_UNIT_STATIC_ASSETS: "original" });
  assert.match(original, /49\/49 cases passed/);
  assert.match(original, /\(49\/49\)/);
  const native = await rustAnything(replay, { RUST_ANYTHING_UNIT_STATIC_ASSETS: "" });
  assert.match(native, /49\/49 cases passed/);
  assert.match(native, /\(4\/49\)/);
  process.stdout.write(native);
} finally {
  for (const path of files.reverse()) await unlink(path);
  for (const path of dirs.reverse()) await rmdir(path);
}
