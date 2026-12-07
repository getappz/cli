import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTest from "node:test";
import * as NodeURL from "node:url";

const [binary, ...command] = process.argv.slice(2);
NodeAssert.default.ok(
  binary,
  "Usage: node rust/app/tests/node_cli_parity.mjs <rust t3 binary> [command args]",
);
const native = NodePath.resolve(binary);
const original = NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const fixtures = new URL("../../app-cases/", import.meta.url);
const names = JSON.parse(
  NodeFS.readFileSync(new URL("rust-anything.json", fixtures), "utf8"),
).recorded;
const cases =
  command.length > 0
    ? [[command.join(" "), command]]
    : names.map((name) => {
        const fixture = NodeFS.readFileSync(new URL(`${name}.toml`, fixtures), "utf8");
        const argv = /^args = (\[.*\])$/m.exec(fixture)?.[1];
        NodeAssert.default.ok(argv, `${name} must have an argument array`);
        return [name, JSON.parse(argv)];
      });
const referenceEnv = { ...process.env, CI: "1", NO_COLOR: "1", T3CODE_TELEMETRY_ENABLED: "false" };
for (const name of Object.keys(referenceEnv)) {
  if (/^(?:T3CODE_RUST_|RUST_ANYTHING_)/i.test(name)) delete referenceEnv[name];
}

function capture(program, args, cwd, env) {
  const result = NodeChildProcess.spawnSync(program, args, {
    cwd,
    env,
    encoding: "utf8",
    timeout: 60_000,
    windowsHide: true,
  });
  if (result.error) throw result.error;
  NodeAssert.default.equal(result.signal, null, `${program} terminated by signal`);
  return {
    status: result.status,
    stdout: result.stdout.replaceAll(env.T3CODE_HOME, "<T3CODE_HOME>"),
    stderr: result.stderr.replaceAll(env.T3CODE_HOME, "<T3CODE_HOME>"),
  };
}

for (const [name, argv] of cases) {
  NodeTest.test(name, () => {
    using scratch = NodeFS.mkdtempDisposableSync(NodePath.join(NodeOS.tmpdir(), "t3-cli-parity-"));
    const fallback = NodePath.join(scratch.path, "fallback.log");
    NodeFS.writeFileSync(fallback, "");
    const expected = capture(process.execPath, [original, ...argv], scratch.path, {
      ...referenceEnv,
      T3CODE_HOME: NodePath.join(scratch.path, "node"),
    });
    const actual = capture(native, argv, scratch.path, {
      ...referenceEnv,
      T3CODE_HOME: NodePath.join(scratch.path, "rust"),
      RUST_ANYTHING_FALLBACK_LOG: fallback,
    });
    NodeAssert.default.deepEqual(actual, expected);
    NodeAssert.default.equal(
      NodeFS.readFileSync(fallback, "utf8"),
      "",
      "Rust delegated to the original",
    );
  });
}
