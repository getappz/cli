import assert from "node:assert/strict";
import { cp, mkdir } from "node:fs/promises";
import { join } from "node:path";
import { paired, seedProject, seedThread } from "./mcp_parity.mjs";

const tool = "html_preview";

// T3_TEST_PREVIEW_BROWSER points to an extracted Chrome for Testing shell directory.
paired("HTML preview", async ({ home, state, client, native }, seen) => {
  const thread = "preview-thread";
  seedProject(state, home);
  seedThread(state, thread);
  const outside = await client("read-only");
  seen.outside = (await outside.tools()).some(({ name }) => name === tool);
  assert.equal(seen.outside, false);

  if (!native) return;
  const agent = await client("full-access", thread);
  const listed = (await agent.tools()).some(({ name }) => name === tool);
  assert.equal(listed, true);
  for (const [name, args] of Object.entries({
    missingSource: {},
    conflictingSources: { html: "<p>hello</p>", path: "page.html" },
    viewportHeight: { html: "<style>div {height: 100vh}</style><div></div>" },
  })) {
    const result = await agent.call(tool, args);
    assert.equal(result.isError, true, JSON.stringify(result));
    assert.equal(result.content[0].type, "text");
    assert.ok(result.content[0].text, name);
  }

  const browser = process.env.T3_TEST_PREVIEW_BROWSER;
  if (!browser) return;
  const platform = {
    "win32-x64": "win64",
    "win32-arm64": "win64",
    "linux-x64": "linux64",
    "linux-arm64": "linux-arm64",
    "darwin-x64": "mac-x64",
    "darwin-arm64": "mac-arm64",
  }[process.platform + "-" + process.arch];
  const destination = join(home, "tools", "chrome-headless-shell", platform);
  await mkdir(destination, { recursive: true });
  await cp(browser, join(destination, "158.0.8127.88"), { recursive: true });

  const html =
    "<style>html{padding:0}body{margin:0} div{height:900px}@media(max-width:500px){div{height:1200px}}</style>" +
    '<div></div><script>console.log(matchMedia("(prefers-color-scheme: light)").matches)</script>';
  const result = await agent.call(tool, { html, width: 200, appearance: "light" });
  assert.equal(result.isError, false, JSON.stringify(result));
  const [text, image] = result.content;
  assert.deepEqual(JSON.parse(text.text), result.structuredContent);
  assert.equal(image.type, "image");
  assert.equal(image.mimeType, "image/png");
  const png = Buffer.from(image.data, "base64");
  assert.equal(png.subarray(1, 4).toString(), "PNG");
  assert.equal(png.readUInt32BE(16), 240);
  assert.equal(png.readUInt32BE(20), 1200);
  assert.equal(result.structuredContent.contentHeight, 1200);
  assert.deepEqual(result.structuredContent.consoleMessages, [{ level: "log", text: "true" }]);

  const rendered = await agent.call("html_render", { html, title: "Fixture", height: 900 });
  const heights = rendered.structuredContent?.htmlRender.heights;
  assert.equal(heights?.length, 9, JSON.stringify(rendered));
  assert.deepEqual(heights[0], [320, 1200]);
  assert.deepEqual(heights.at(-1), [1144, 900]);
});
