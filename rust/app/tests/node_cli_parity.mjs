import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTest from "node:test";
import * as NodeURL from "node:url";

const [binary, ...command] = process.argv.slice(2);
NodeAssert.default.ok(
  binary,
  "Usage: node rust/app/tests/node_cli_parity.mjs <rust t3 binary> [command args]",
);
const native = NodePath.resolve(binary);
const original = NodePath.resolve(
  process.env.T3_CLI_PARITY_ORIGINAL ??
    NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url)),
);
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
    timeout: 90_000,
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

function captureProject(subject, argv) {
  using scratch = NodeFS.mkdtempDisposableSync(
    NodePath.join(NodeOS.tmpdir(), "t3-project-parity-"),
  );
  const cwd = scratch.path;
  const env = {
    ...referenceEnv,
    T3CODE_HOME: NodePath.join(cwd, "home"),
  };
  for (const name of Object.keys(env)) {
    if (/^(T3CODE_LOG_LEVEL|FORCE_COLOR)$/i.test(name)) delete env[name];
  }
  if (process.env.T3_PROJECT_PARITY_COLOR === "1") {
    delete env.NO_COLOR;
    env.FORCE_COLOR = "1";
  }
  const isOriginal = subject === "original";
  if (!isOriginal && process.env.RUST_ANYTHING_FALLBACK_LOG) {
    env.RUST_ANYTHING_FALLBACK_LOG = NodePath.resolve(process.env.RUST_ANYTHING_FALLBACK_LOG);
  }
  const run = (args) =>
    isOriginal
      ? capture(process.execPath, [original, ...args], cwd, env)
      : capture(NodePath.resolve(subject), args, cwd, env);

  NodeFS.mkdirSync(NodePath.join(cwd, "workspace"));
  NodeFS.mkdirSync(NodePath.join(cwd, "external"));
  const seed = process.env.T3_PROJECT_PARITY_SEED;
  if (seed) {
    const setup = run(["project", "add", "workspace", "--title", seed]);
    NodeAssert.default.equal(setup.status, 0, JSON.stringify(setup));
  }
  if (process.env.T3_PROJECT_PARITY_ARCHIVED === "1") {
    using db = new NodeSqlite.DatabaseSync(
      NodePath.join(env.T3CODE_HOME, "userdata/statev2.sqlite"),
    );
    NodeAssert.default.equal(
      db.prepare("UPDATE projection_projects SET archived_at = updated_at").run().changes,
      1,
    );
  }

  const result = run(argv);
  const normalize = (output) =>
    output
      .replaceAll(cwd, "<WORKSPACE_ROOT>")
      .replace(/^(\[)\d{2}:\d{2}:\d{2}\.\d{3}(\] )/gm, "$1<TIME>$2")
      .replace(
        /^(Added project |Unarchived project |Renamed project |Removed project |Project )[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}(?= )/gm,
        "$1<PROJECT_ID>",
      )
      .replace(/file:\/\/\/[^\r\n]*?\/apps\/server\/src\/cli\//g, "<CHECKOUT>/apps/server/src/cli/")
      .replace(
        /file:\/\/\/[^\r\n]*?\/node_modules\/(?:\.pnpm\/[^/\r\n]+\/node_modules\/)?effect\/dist\//g,
        "<EFFECT>/dist/",
      );
  process.stdout.write(normalize(result.stdout));
  process.stderr.write(normalize(result.stderr));
  process.exitCode = result.status;
}

if (binary === "--project-capture") {
  const [subject, ...argv] = command;
  NodeAssert.default.ok(subject && argv[0] === "project");
  captureProject(subject, argv);
}

for (const [name, argv] of binary === "--project-capture" ? [] : cases) {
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
