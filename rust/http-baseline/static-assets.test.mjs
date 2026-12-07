import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeHttp from "node:http";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";
import * as NodeStreamConsumers from "node:stream/consumers";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";
import * as NodeUtil from "node:util";
import * as NodeZlib from "node:zlib";

const repo = NodeURL.fileURLToPath(new URL("../../", import.meta.url));
const builtServer = NodePath.resolve(
  process.argv[2] ?? ".t3/migration-http-target/debug/t3-migration-baseline.exe",
);
const dist = NodePath.join(repo, "apps", "web", "dist");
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
const exec = NodeUtil.promisify(NodeChildProcess.execFile);
const indexAtHigherPriority = NodePath.join(repo, "apps", "server", "src", "client", "index.html");
NodeAssert.default.equal(
  await NodeFSP.stat(indexAtHigherPriority).then(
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
  await NodeFSP.mkdir(path);
  dirs.push(path);
}
async function writeFixture(relative, content) {
  const path = NodePath.join(dist, relative);
  await NodeFSP.writeFile(path, content, { flag: "wx" });
  files.push(path);
  await NodeFSP.utimes(path, modifiedAt, modifiedAt);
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
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  reservation.close();
  await NodeEvents.once(reservation, "close");

  const fallbackLog = NodePath.join(replayDir, `${mode}-live-fallback.log`);
  const child = NodeChildProcess.spawn(builtServer, {
    cwd: repo,
    env: replayEnv({
      PORT: String(port),
      RUST_ANYTHING_FALLBACK_LOG: fallbackLog,
      RUST_ANYTHING_UNIT_STATIC_ASSETS: mode === "original" ? mode : "",
    }),
    stdio: "ignore",
    windowsHide: true,
  });
  const exited = NodeEvents.once(child, "exit");
  void exited.catch(() => {});
  try {
    const base = `http://127.0.0.1:${port}`;
    const asset = "/assets/migration-large-12345678.js";
    const request = async (path, headers, method = "GET") => {
      const pending = NodeHttp.request(new URL(path, base), {
        headers,
        method,
        signal: AbortSignal.timeout(2_000),
      });
      const received = NodeEvents.once(pending, "response");
      pending.end();
      const [response] = await received;
      return response;
    };
    const deadline = Date.now() + 180_000;
    let gzip;
    while (!gzip && Date.now() < deadline && child.exitCode === null) {
      gzip = await request(asset, { "accept-encoding": "gzip" }).catch(() => undefined);
      if (!gzip) await NodeTimersPromises.setTimeout(100);
    }
    NodeAssert.default.ok(gzip, "the test server must start");
    const expected = Buffer.from(largeAsset);
    const conditional = await request(asset, {
      range: "bytes=0-7",
      "if-range": '"different"',
      "if-match": '"different"',
      "if-unmodified-since": "Sun, 01 Jan 1995 00:00:00 GMT",
      "accept-encoding": ["gzip", "br"],
    });
    NodeAssert.default.equal(conditional.statusCode, 200);
    NodeAssert.default.equal(conditional.headers["content-range"], undefined);
    NodeAssert.default.equal(conditional.headers["content-encoding"], "br");
    NodeAssert.default.deepEqual(
      NodeZlib.brotliDecompressSync(await NodeStreamConsumers.buffer(conditional)),
      expected,
    );
    for (const [encoding, decode] of Object.entries({
      gzip: NodeZlib.gunzipSync,
      br: NodeZlib.brotliDecompressSync,
      deflate: NodeZlib.inflateSync,
    })) {
      const response =
        encoding === "gzip" ? gzip : await request(asset, { "accept-encoding": encoding });
      NodeAssert.default.equal(response.statusCode, 200, encoding);
      NodeAssert.default.equal(response.headers["content-encoding"], encoding);
      NodeAssert.default.equal(response.headers["content-length"], undefined, encoding);
      NodeAssert.default.equal(response.headers["vary"], "Accept-Encoding", encoding);
      NodeAssert.default.equal(
        response.headers.etag,
        `W/"${expected.length.toString(16)}-${modifiedAt.getTime().toString(16)}"`,
      );
      NodeAssert.default.equal(
        response.headers["last-modified"],
        modifiedAt.toUTCString(),
        encoding,
      );
      NodeAssert.default.deepEqual(
        decode(await NodeStreamConsumers.buffer(response)),
        expected,
        encoding,
      );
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
      NodeAssert.default.equal(page.statusCode, 200, path);
      NodeAssert.default.equal(page.headers["content-type"], "text/html; charset=utf-8");
      NodeAssert.default.equal(page.headers["content-encoding"], head ? undefined : "gzip");
      NodeAssert.default.equal(
        page.headers["content-length"],
        head ? String(Buffer.byteLength(html)) : undefined,
      );
      NodeAssert.default.equal(page.headers["cache-control"], "no-cache");
      NodeAssert.default.equal(page.headers["content-security-policy"], "frame-ancestors 'none'");
      NodeAssert.default.equal(page.headers["x-frame-options"], "DENY");
      NodeAssert.default.equal(page.headers["access-control-allow-origin"], "*");
      NodeAssert.default.equal(page.headers.vary, "Accept-Encoding");
      NodeAssert.default.equal(page.headers.etag, undefined);
      NodeAssert.default.equal(page.headers["last-modified"], undefined);
      const body = await NodeStreamConsumers.buffer(page);
      NodeAssert.default.deepEqual(
        head ? body : NodeZlib.gunzipSync(body),
        Buffer.from(head ? "" : html),
        path,
      );
    }
    for (const [path, mime, content] of unlistedAssets) {
      const unlisted = await request(path, { "accept-encoding": "identity" });
      const tag = `W/"${Buffer.byteLength(content).toString(16)}-${modifiedAt.getTime().toString(16)}"`;
      NodeAssert.default.equal(unlisted.statusCode, 200, path);
      NodeAssert.default.equal(unlisted.headers["content-type"], mime, path);
      NodeAssert.default.equal(unlisted.headers["cache-control"], "no-cache", path);
      NodeAssert.default.equal(unlisted.headers.etag, tag, path);
      NodeAssert.default.equal(unlisted.headers["last-modified"], modifiedAt.toUTCString(), path);
      NodeAssert.default.deepEqual(
        await NodeStreamConsumers.buffer(unlisted),
        Buffer.from(content),
        path,
      );
      const unchanged = await request(path, { "if-none-match": tag });
      NodeAssert.default.equal(unchanged.statusCode, 304, path);
      NodeAssert.default.equal(unchanged.headers["cache-control"], "no-cache", path);
      NodeAssert.default.equal(unchanged.headers.etag, tag, path);
      NodeAssert.default.equal((await NodeStreamConsumers.buffer(unchanged)).length, 0, path);
    }
    const acceptGzip = { "accept-encoding": "gzip" };
    for (const method of ["GET", "HEAD"]) {
      const expectedBody = method === "GET" ? binaryFixture : Buffer.alloc(0);
      const wasm = await request(webAssemblyPath, acceptGzip, method);
      NodeAssert.default.equal(wasm.statusCode, 200, method);
      NodeAssert.default.equal(wasm.headers["content-type"], "application/wasm", method);
      NodeAssert.default.equal(wasm.headers["content-encoding"], "gzip", method);
      NodeAssert.default.equal(wasm.headers.vary, "Accept-Encoding", method);
      const wasmBody = await NodeStreamConsumers.buffer(wasm);
      NodeAssert.default.deepEqual(
        method === "GET" ? NodeZlib.gunzipSync(wasmBody) : wasmBody,
        expectedBody,
        method,
      );

      const png = await request(imagePath, acceptGzip, method);
      NodeAssert.default.equal(png.statusCode, 200, method);
      NodeAssert.default.equal(png.headers["content-type"], "image/png", method);
      NodeAssert.default.equal(png.headers["content-encoding"], undefined, method);
      NodeAssert.default.equal(png.headers["content-length"], String(binaryFixture.length), method);
      NodeAssert.default.equal(png.headers["cache-control"], "public, max-age=31536000, immutable");
      NodeAssert.default.equal(png.headers.vary, undefined, method);
      NodeAssert.default.deepEqual(await NodeStreamConsumers.buffer(png), expectedBody, method);
    }
    const unchangedImage = await request(imagePath, { ...acceptGzip, "if-none-match": "*" });
    NodeAssert.default.equal(unchangedImage.statusCode, 304);
    NodeAssert.default.equal(unchangedImage.headers.vary, "Accept-Encoding");
    NodeAssert.default.equal((await NodeStreamConsumers.buffer(unchangedImage)).length, 0);
    if (mode === "rust") {
      NodeAssert.default.equal(
        await NodeFSP.readFile(fallbackLog, "utf8"),
        "",
        "live asset requests must be served by Rust",
      );
    }
    const projectFile = await request("/projects/fixture.txt", { "accept-encoding": "identity" });
    NodeAssert.default.equal(projectFile.statusCode, 200);
    NodeAssert.default.equal(projectFile.headers["content-type"], "text/plain");
    NodeAssert.default.equal(
      (await NodeStreamConsumers.buffer(projectFile)).toString(),
      "existing project file\n",
    );
    const discoveryPaths = [
      "/.well-known/t3/environment",
      "/.well-known/oauth-authorization-server",
    ];
    for (const path of discoveryPaths) {
      const discovery = await request(path, { "accept-encoding": "identity" });
      NodeAssert.default.equal(discovery.statusCode, 200, path);
      NodeAssert.default.match(discovery.headers["content-type"], /^application\/json\b/, path);
      await NodeStreamConsumers.buffer(discovery);
    }
    if (mode === "rust") {
      NodeAssert.default.equal(
        await NodeFSP.readFile(fallbackLog, "utf8"),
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
  await mkdirFixture(NodePath.join(dist, "assets"));
  await mkdirFixture(NodePath.join(dist, ".vite"));
  await mkdirFixture(NodePath.join(dist, ".well-known"));
  await mkdirFixture(NodePath.join(dist, "settings"));
  await mkdirFixture(NodePath.join(dist, "settings", "about"));
  await mkdirFixture(NodePath.join(dist, "threads"));
  await mkdirFixture(NodePath.join(dist, "threads", environmentId));
  await mkdirFixture(NodePath.join(dist, "threads", environmentId, nestedThreadId));
  await mkdirFixture(NodePath.join(dist, "projects"));
  await mkdirFixture(NodePath.join(dist, "projects", projectKey));
  await mkdirFixture(NodePath.join(dist, "projects", repositoryKey));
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

  const scratch = NodePath.join(repo, ".t3");
  await NodeFSP.mkdir(scratch, { recursive: true });
  const replayDir = await NodeFSP.mkdtemp(NodePath.join(scratch, "migration-static-replay-"));
  // Encoded bytes can differ between compressors for the same asset.
  await checkLiveAssets(replayDir, "rust");
  await checkLiveAssets(replayDir, "original");
  const launcher = NodeURL.fileURLToPath(new URL("launch-original.mjs", import.meta.url));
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
    NodePath.join(repo, "rust", "inputs", "http-static.jsonl"),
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
    await NodeFSP.appendFile(
      NodePath.join(replayDir, "rust", "app-cases", "http", `${name}.toml`),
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
    await NodeFSP.appendFile(
      NodePath.join(replayDir, "rust", "app-cases", "http", `${name}.toml`),
      `\ncontent-length = "${Buffer.byteLength(indexHtml)}"\n`,
    );
  }
  const replay = ["app", "replay", replayDir, "--build", builtServer];
  const original = await rustAnything(replay, { RUST_ANYTHING_UNIT_STATIC_ASSETS: "original" });
  NodeAssert.default.match(original, /49\/49 cases passed/);
  NodeAssert.default.match(original, /\(49\/49\)/);
  const native = await rustAnything(replay, { RUST_ANYTHING_UNIT_STATIC_ASSETS: "" });
  NodeAssert.default.match(native, /49\/49 cases passed/);
  NodeAssert.default.match(native, /\(4\/49\)/);
  process.stdout.write(native);
} finally {
  for (const path of files.reverse()) await NodeFSP.unlink(path);
  for (const path of dirs.reverse()) await NodeFSP.rmdir(path);
}
