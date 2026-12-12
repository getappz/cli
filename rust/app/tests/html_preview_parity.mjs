import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import { paired, seedProject, seedThread } from "./mcp_parity.mjs";

const tool = "html_preview";

// T3_TEST_PREVIEW_BROWSER points to an extracted Chrome for Testing shell directory.
paired("HTML preview", async ({ home, state, client, native, rpc }, seen) => {
  const thread = "preview-thread";
  seedProject(state, home);
  seedThread(state, thread);
  const outside = await client("read-only");
  seen.outside = (await outside.tools()).some(({ name }) => name === tool);
  NodeAssert.equal(seen.outside, false);

  const config = await rpc("server.getConfig", {});
  seen.htmlPreviewTheme = config.value?.environment.capabilities.htmlPreviewTheme;
  NodeAssert.equal(seen.htmlPreviewTheme, true);

  if (!native) return;
  const agent = await client("full-access", thread);
  const listed = (await agent.tools()).some(({ name }) => name === tool);
  NodeAssert.equal(listed, true);
  for (const [name, args] of Object.entries({
    missingSource: {},
    conflictingSources: { html: "<p>hello</p>", path: "page.html" },
    viewportHeight: { html: "<style>div {height: 100vh}</style><div></div>" },
  })) {
    const result = await agent.call(tool, args);
    NodeAssert.equal(result.isError, true, JSON.stringify(result));
    NodeAssert.equal(result.content[0].type, "text");
    NodeAssert.ok(result.content[0].text, name);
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
    // oxlint-disable-next-line t3code/no-global-process-runtime -- Use the host platform for this standalone browser fixture.
  }[NodeOS.platform() + "-" + NodeOS.arch()];
  const destination = NodePath.join(home, "tools", "chrome-headless-shell", platform);
  await NodeFSP.mkdir(destination, { recursive: true });
  await NodeFSP.cp(browser, NodePath.join(destination, "158.0.8127.88"), { recursive: true });

  const html =
    "<style>html{padding:0}body{margin:0} div{height:900px}@media(max-width:500px){div{height:1200px}}</style>" +
    '<div></div><script>console.log(matchMedia("(prefers-color-scheme: light)").matches)</script>';
  const result = await agent.call(tool, { html, width: 200, appearance: "light" });
  NodeAssert.equal(result.isError, false, JSON.stringify(result));
  const [text, image] = result.content;
  NodeAssert.deepEqual(JSON.parse(text.text), result.structuredContent);
  NodeAssert.equal(image.type, "image");
  NodeAssert.equal(image.mimeType, "image/png");
  const png = Buffer.from(image.data, "base64");
  NodeAssert.equal(png.subarray(1, 4).toString(), "PNG");
  NodeAssert.equal(png.readUInt32BE(16), 240);
  NodeAssert.equal(png.readUInt32BE(20), 1200);
  NodeAssert.equal(result.structuredContent.contentHeight, 1200);
  NodeAssert.deepEqual(result.structuredContent.consoleMessages, [{ level: "log", text: "true" }]);

  const rendered = await agent.call("html_render", { html, title: "Fixture", height: 900 });
  const heights = rendered.structuredContent?.htmlRender.heights;
  NodeAssert.equal(heights?.length, 9, JSON.stringify(rendered));
  NodeAssert.deepEqual(heights[0], [320, 1200]);
  NodeAssert.deepEqual(heights.at(-1), [1144, 900]);
});
