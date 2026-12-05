import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import { createRequire } from "node:module";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { test } from "node:test";
import "./session-mac.test.mjs";

const { CodexStdioFramer, encodeWebSocketClaims, spawnCodexProcess } = createRequire(
  import.meta.url,
)(process.env.T3CODE_TEST_CODEC_PATH ?? "./websocket_ticket_rs.node");
const key = Buffer.from("fixture-only");
const sign = (payload) => createHmac("sha256", key).update(payload).digest("base64url");

test(
  "Linux process group receives TERM before escalation and survives leader exit only until scope cleanup",
  { skip: process.platform !== "linux", timeout: 15000 },
  async () => {
    const directory = await mkdtemp(join(tmpdir(), "t3-codex-group-"));
    const childCode = `
    process.on('SIGTERM', () => {
      require('node:fs').writeFileSync('term-seen', 'yes');
      if (!process.env.IGNORE) process.exit(0);
    });
    process.send('ready');
    setInterval(() => {}, 1000);
  `;
    const parent = `
    const child = require('node:child_process').spawn(process.execPath, ['-e', ${JSON.stringify(childCode)}], {stdio:['ignore','ignore','ignore','ipc']});
    child.once('message', () => { process.stdout.write(String(child.pid)); child.disconnect(); child.unref(); });
  `;
    try {
      for (const ignore of ["", "yes"]) {
        const child = await spawnCodexProcess(
          process.execPath,
          ["-e", parent],
          { IGNORE: ignore },
          directory,
        );
        let grandchild;
        try {
          assert.equal(await child.wait(), 0);
          grandchild = Number((await child.readStdout()).toString());
          assert.ok(grandchild > 1);
          process.kill(grandchild, 0);
          const group = (await readFile(`/proc/${grandchild}/stat`, "utf8"))
            .split(") ")
            .at(-1)
            .split(" ");
          assert.equal(Number(group[2]), child.pid);
          assert.equal(Number(group[3]), child.pid);
        } finally {
          await child.stop();
        }
        assert.equal(await readFile(join(directory, "term-seen"), "utf8"), "yes");
        await rm(join(directory, "term-seen"));
        for (let i = 0; i < 40; i++) {
          const stat = await readFile(`/proc/${grandchild}/stat`, "utf8").catch(() => "");
          if (!stat || stat.split(") ").at(-1).startsWith("Z ")) break;
          if (i === 39) {
            process.kill(grandchild, "SIGKILL");
            assert.fail("live process after cleanup");
          }
          await delay(25);
        }
      }
    } finally {
      await rm(directory, { recursive: true, force: true });
    }
  },
);

test(
  "native Windows job reaps a detached grandchild after the provider exits",
  {
    skip: process.platform !== "win32",
    timeout: 10000,
  },
  async () => {
    const script = `
    const child = require("node:child_process").spawn(process.execPath, ["-e", "setInterval(()=>{}, 1000)"], {detached:true, stdio:"ignore"});
    child.unref();
    process.stdout.write(JSON.stringify({pid:child.pid, args:process.argv.slice(1), env:process.env.FIXTURE, cwd:process.cwd()}));
    process.stderr.write("fixture stderr");
  `;
    const args = ["space arg", 'x"y', "C:\\trailing slash\\", ""];
    const child = await spawnCodexProcess(
      process.execPath,
      ["-e", script, ...args],
      { SystemRoot: process.env.SystemRoot, FIXTURE: "isolated" },
      process.cwd(),
    );
    const drain = async (read) => {
      const parts = [];
      for (;;) {
        const bytes = await read();
        if (!bytes.length) return Buffer.concat(parts).toString();
        parts.push(bytes);
      }
    };
    let grandchild;
    try {
      const [code, stdout, stderr] = await Promise.all([
        child.wait(),
        drain(() => child.readStdout()),
        drain(() => child.readStderr()),
      ]);
      assert.equal(code, 0);
      assert.equal(stderr, "fixture stderr");
      const result = JSON.parse(stdout);
      grandchild = result.pid;
      assert.deepEqual(result, { pid: grandchild, args, env: "isolated", cwd: process.cwd() });
      process.kill(grandchild, 0);
    } finally {
      await child.stop();
    }
    assert.throws(() => process.kill(grandchild, 0), { code: "ESRCH" });
  },
);

test("Codex framing matches streaming TextDecoder at every split and size boundary", () => {
  const input = Buffer.concat([
    Buffer.from("\uFEFFok\r\n\n水🐟"),
    Buffer.from([0xff, 0x0a, 0xe2, 0x82]),
  ]);
  for (let split = 0; split <= input.length; split++) {
    for (let limit = 0; limit <= 12; limit++) {
      const native = new CodexStdioFramer(limit);
      const decoder = new TextDecoder();
      let pending = "";
      for (const chunk of [input.subarray(0, split), input.subarray(split), null]) {
        const actual = chunk === null ? native.finish() : native.push(chunk);
        const parts = (
          pending + decoder.decode(chunk ?? undefined, { stream: chunk !== null })
        ).split("\n");
        pending = parts.pop();
        const lines = [];
        let overflow = false;
        for (const line of parts) {
          if (Buffer.byteLength(line) > limit) {
            overflow = true;
            break;
          }
          lines.push(line.replace(/\r$/, ""));
        }
        overflow ||= Buffer.byteLength(pending) > limit;
        if (!overflow && chunk === null) lines.push(pending);
        assert.deepEqual(actual, { lines, overflow }, `split ${split}, limit ${limit}`);
        if (overflow) break;
      }
    }
  }
});

test("legacy, RPC and media claims match the existing signed wire format", () => {
  for (const binding of [{}, { aud: "rpc", jkt: "fixture-proof-key" }, { aud: "media" }]) {
    const claims = {
      v: 1,
      kind: "websocket",
      sid: 'fixture-"\\é🐟',
      ...binding,
      iat: 1780000000123,
      exp: 1780000300123,
    };
    const original = Buffer.from(JSON.stringify(claims)).toString("base64url");
    const native = encodeWebSocketClaims(claims);
    assert.equal(native, original);
    assert.equal(sign(native), sign(original));
    assert.deepEqual(JSON.parse(Buffer.from(native, "base64url").toString()), claims);
  }
});
