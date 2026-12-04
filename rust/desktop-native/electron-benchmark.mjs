import * as NodeModule from "node:module";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeChildProcess from "node:child_process";
import * as NodeTimersPromises from "node:timers/promises";
const { createRequire } = NodeModule;
const { mkdtemp, mkdir, writeFile, readFile, readdir } = NodeFSP;
const { tmpdir } = NodeOS;
const { resolve, join } = NodePath;
const { spawnSync } = NodeChildProcess;
const { setTimeout: wait } = NodeTimersPromises;
const require = createRequire(resolve("apps/desktop/package.json"));
const { _electron } = require("playwright-core");
const home = await mkdtemp(join(tmpdir(), "t3-electron-replay-"));
const fixture = join(home, "project");
await mkdir(fixture);
await mkdir(join(home, "userdata"));
await writeFile(
  join(home, "userdata/settings.json"),
  JSON.stringify({
    providerInstances: {
      "native-replay": {
        driver: "acpRegistry",
        displayName: "Replay",
        enabled: true,
        config: {
          source: "local",
          commandPath: process.execPath,
          commandArgs: [resolve("apps/server/scripts/dev-replay-agent.ts")],
        },
      },
    },
  }),
);
await writeFile(
  join(home, "userdata/client-settings.json"),
  JSON.stringify({ onboardingCompletedAt: new Date().toISOString() }),
);
const env = { ...process.env, T3CODE_HOME: home };
delete env.ELECTRON_RUN_AS_NODE;
let app;
try {
  const now = performance.now();
  app = await _electron.launch({
    executablePath: require("electron"),
    args: [
      "--user-data-dir=" + join(home, "profile"),
      resolve("apps/desktop/dist-electron/main.cjs"),
    ],
    env,
    timeout: 60000,
  });
  const page = await app.firstWindow({ timeout: 90000 });
  await page.waitForFunction(
    () => document.body.innerText.trim().length > 15,
    {},
    { timeout: 90000 },
  );
  console.log(
    "renderer",
    ((performance.now() - now) / 1000).toFixed(2),
    JSON.stringify((await page.locator("body").innerText()).slice(0, 240)),
  );
  await wait(1500);
  const cli = (...args) =>
    spawnSync(process.execPath, [resolve("apps/server/dist/bin.mjs"), ...args], {
      env,
      encoding: "utf8",
      timeout: 90000,
      windowsHide: true,
    });
  const added = cli("project", "add", fixture);
  if (added.status !== 0) throw Error((added.stderr || added.stdout).slice(-600));
  await page.evaluate(() => {
    window.frameIntervals = [];
    let prev = 0;
    function tick(now) {
      if (prev) window.frameIntervals.push(now - prev);
      prev = now;
      requestAnimationFrame(tick);
    }
    requestAnimationFrame(tick);
  });
  const launch = (model) =>
    cli(
      "thread",
      "start",
      fixture,
      "Play the recorded response.",
      "--title",
      "Native comparison",
      "--provider",
      "native-replay",
      "--model",
      model,
      "--json",
    );
  let result = launch("showcase");
  if (
    result.status !== 0 &&
    (result.stderr || result.stdout).includes("Advertised models: default")
  )
    result = launch("default");
  if (result.status !== 0)
    throw Error("thread fixture " + (result.stderr || result.stdout).slice(-500));
  const { threadId } = JSON.parse(result.stdout);
  const environmentId = (await readFile(join(home, "userdata/environment-id"), "utf8")).trim();
  const link = page.getByText("Native comparison", { exact: true }).first();
  if (await link.count()) await link.click();
  else
    await page.goto(
      "t3code://app/#/" + encodeURIComponent(environmentId) + "/" + encodeURIComponent(threadId),
    );
  try {
    await page
      .getByText(/send it again as often as you need/)
      .first()
      .waitFor({ timeout: 30000 });
  } catch (e) {
    console.log(
      "page at timeout",
      page.url(),
      (await page.locator("body").innerText()).slice(-650),
    );
    throw e;
  }
  console.log("Electron replay transcript visible");
  console.log(
    "Renderer rAF during load/stream",
    await page.evaluate(() => {
      const v = (window.frameIntervals || []).sort((a, b) => a - b);
      return [v.length, v[Math.floor(v.length / 2)], v[Math.floor(v.length * 0.95)]];
    }),
  );
  console.log(
    "scroll intervals",
    await page.evaluate(async () => {
      const scroller = [...document.querySelectorAll("*")]
        .filter((e) => e.scrollHeight > e.clientHeight + 40 && e.clientHeight > 100)
        .sort((a, b) => b.scrollHeight - a.scrollHeight)[0];
      if (!scroller) return { error: "transcript fits viewport" };
      let last = performance.now();
      let times = [];
      for (let i = 0; i < 100; i++) {
        await new Promise((r) => requestAnimationFrame(r));
        let now = performance.now();
        times.push(now - last);
        last = now;
        scroller.scrollTop = (i % 80) * 14;
      }
      times.sort((a, b) => a - b);
      return { median: times[50], p95: times[94] };
    }),
  );
  console.log(
    "terminal controls",
    await page.getByRole("button", { name: /terminal/i }).allTextContents(),
  );
  const term = page.getByRole("button", { name: "Toggle terminal drawer" }).first();
  if (await term.count()) await term.click();
  else await page.keyboard.press("Control+Backquote");
  await wait(1500);
  console.log(
    "terminal surfaces",
    await page
      .locator("textarea,canvas,[contenteditable=true]")
      .evaluateAll((els) => els.map((e) => [e.tagName, e.className].join(" ").slice(0, 100))),
  );
  await app.evaluate(({ BrowserWindow }) => BrowserWindow.getAllWindows()[0].setSize(960, 640));
  const input = page.locator("textarea.t3-ghostty-input");
  await input.focus();
  await page.keyboard.type("echo (6 * 71234)");
  await page.keyboard.press("Enter");
  const logs = join(home, "userdata/logs/terminals");
  let output = false;
  for (let i = 0; i < 100 && !output; i++) {
    for (const name of await readdir(logs).catch(() => [])) {
      if ((await readFile(join(logs, name), "utf8")).includes("427404")) output = true;
    }
    if (!output) await wait(100);
  }
  if (!output) throw Error("Electron terminal output missing");
  console.log("Electron terminal command output verified in fixture history");
  await input.focus();
  await page.keyboard.type("exit");
  await page.keyboard.press("Enter");
} finally {
  if (app) await app.close();
}
