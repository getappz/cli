// Keeps the Rust `html_render` tool's copy of the shared page head and description current.
// `--write` regenerates the head; without it, drift fails.
import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import {
  HTML_RENDER_LAYOUT_GUIDE,
  HTML_RENDER_MAX_FIT_HEIGHT,
  HTML_RENDER_MEASURE_FONTS,
  HTML_RENDER_THEME_GUIDE,
  htmlRenderTheme,
  htmlRenderThemeFragment,
  injectHtmlRenderBootstrap,
} from "../../../packages/shared/src/htmlRender.ts";

import {
  T3_CODE_DARK_THEME_COLORS,
  T3_CODE_LIGHT_THEME_COLORS,
} from "../../../packages/shared/src/themePalettes.ts";

const sources = new URL("../src/", import.meta.url);
const headFile = new URL("mcp_server/html_render_head.txt", sources);

const page = injectHtmlRenderBootstrap("");
const start = page.indexOf('<style id="t3-theme">');
const end = page.lastIndexOf("</head>");
NodeAssert.ok(start >= 0 && end > start, "the shared bootstrap changed shape");
const head = `${page.slice(start, end)}\n`;

if (process.argv.includes("--write")) await NodeFSP.writeFile(headFile, head);
NodeAssert.equal(
  (await NodeFSP.readFile(headFile, "utf8")).replaceAll("\r\n", "\n"),
  head,
  "html_render_head.txt is stale; run with --write",
);

const description = `Show a finished HTML page (chart, diagram, mockup) inline in this thread, above your final reply. Do not announce or restate the page. Frame fits height to ${HTML_RENDER_MAX_FIT_HEIGHT}px. On mobile, content past the given height scrolls. ${HTML_RENDER_LAYOUT_GUIDE} ${HTML_RENDER_THEME_GUIDE}`;
NodeAssert.ok(
  (await NodeFSP.readFile(new URL("mcp_server.rs", sources), "utf8")).includes(
    JSON.stringify(description),
  ),
  "the html_render description in mcp_server.rs differs from Node's",
);
console.log("html_render head and description match");

for (const [appearance, colors] of [
  ["dark", T3_CODE_DARK_THEME_COLORS],
  ["light", T3_CODE_LIGHT_THEME_COLORS],
]) {
  const file = new URL(`mcp_server/html_preview_${appearance}.txt`, sources);
  const fragment = htmlRenderThemeFragment(
    htmlRenderTheme(colors, appearance, HTML_RENDER_MEASURE_FONTS),
  );
  if (process.argv.includes("--write")) await NodeFSP.writeFile(file, fragment + "\n");
  NodeAssert.equal((await NodeFSP.readFile(file, "utf8")).trimEnd(), fragment);
}
