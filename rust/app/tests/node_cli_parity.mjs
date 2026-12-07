import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempDisposableSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const [binary, ...command] = process.argv.slice(2);
assert.ok(binary, "Usage: node rust/app/tests/node_cli_parity.mjs <rust t3 binary> [command args]");
const native = resolve(binary);
const original = fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const fixtures = new URL("../../app-cases/", import.meta.url);
const names = JSON.parse(readFileSync(new URL("rust-anything.json", fixtures), "utf8")).recorded;
const cases =
  command.length > 0
    ? [[command.join(" "), command]]
    : names.map((name) => {
        const fixture = readFileSync(new URL(`${name}.toml`, fixtures), "utf8");
        const argv = /^args = (\[.*\])$/m.exec(fixture)?.[1];
        assert.ok(argv, `${name} must have an argument array`);
        return [name, JSON.parse(argv)];
      });
const referenceEnv = { ...process.env, CI: "1", NO_COLOR: "1", T3CODE_TELEMETRY_ENABLED: "false" };
for (const name of Object.keys(referenceEnv)) {
  if (/^(?:T3CODE_RUST_|RUST_ANYTHING_)/i.test(name)) delete referenceEnv[name];
}

function capture(program, args, cwd, env) {
  const result = spawnSync(program, args, {
    cwd,
    env,
    encoding: "utf8",
    timeout: 60_000,
    windowsHide: true,
  });
  if (result.error) throw result.error;
  assert.equal(result.signal, null, `${program} terminated by signal`);
  return {
    status: result.status,
    stdout: result.stdout.replaceAll(env.T3CODE_HOME, "<T3CODE_HOME>"),
    stderr: result.stderr.replaceAll(env.T3CODE_HOME, "<T3CODE_HOME>"),
  };
}

for (const [name, argv] of cases) {
  test(name, () => {
    using scratch = mkdtempDisposableSync(join(tmpdir(), "t3-cli-parity-"));
    const fallback = join(scratch.path, "fallback.log");
    writeFileSync(fallback, "");
    const expected = capture(process.execPath, [original, ...argv], scratch.path, {
      ...referenceEnv,
      T3CODE_HOME: join(scratch.path, "node"),
    });
    const actual = capture(native, argv, scratch.path, {
      ...referenceEnv,
      T3CODE_HOME: join(scratch.path, "rust"),
      RUST_ANYTHING_FALLBACK_LOG: fallback,
    });
    assert.deepEqual(actual, expected);
    assert.equal(readFileSync(fallback, "utf8"), "", "Rust delegated to the original");
  });
}
