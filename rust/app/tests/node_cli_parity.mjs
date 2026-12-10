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
  "Usage: node rust/app/tests/node_cli_parity.mjs <rust t3 binary> [--configured-connect | command args]",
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
const configuredConnect = command[0] === "--configured-connect";
const cases = configuredConnect
  ? [
      ["configured connect help", ["connect", "--help"], true],
      ["configured connect status", ["connect", "status", "--json"], true],
      [
        "configured connect stored link",
        ["connect", "link", "--publish-only", "--headless", "--log-level", "error"],
        true,
        "link",
      ],
      ["configured connect stored status", ["connect", "status", "--json"], true, true],
      ["configured setup status for managed link", ["status", "--json"], true, "setup-managed"],
      [
        "configured setup status for publish-only link",
        ["status", "--json"],
        true,
        "setup-publish",
      ],
      ["configured setup status for revoked link", ["status", "--json"], true, "setup-revoked"],
      ["configured setup status text for revoked link", ["status"], true, "setup-revoked"],
      [
        "configured connect stored login",
        ["connect", "login", "--headless", "--log-level", "error"],
        true,
        true,
      ],
      ["configured connect publish", ["connect", "publish", "--log-level", "error"], true],
      [
        "configured connect cancel pending publish",
        ["connect", "publish", "--disable", "--log-level", "error"],
        true,
        "pending",
      ],
      [
        "configured connect logout without login",
        ["connect", "logout", "--log-level", "error"],
        true,
      ],
    ]
  : command.length > 0
    ? [[command.join(" "), command]]
    : [
        ...names.map((name) => {
          const fixture = NodeFS.readFileSync(new URL(`${name}.toml`, fixtures), "utf8");
          const argv = /^args = (\[.*\])$/m.exec(fixture)?.[1];
          NodeAssert.default.ok(argv, `${name} must have an argument array`);
          return [name, JSON.parse(argv)];
        }),
        ...[
          ["serve", "--port", "0", "--host", "127.0.0.1"],
          ["serve", "--host", "127.0.0.1", "--port", "0"],
          ["serve", "--port", "--host", "127.0.0.1"],
          ["start", "--host=127.0.0.1", "--port=65536"],
          ["start", "--port", "0", "--mode", "invalid"],
          ["start", "--mode", "invalid", "--port", "0"],
        ].map((argv) => [argv.join(" "), argv]),
      ];
const referenceEnv = { ...process.env, CI: "1", NO_COLOR: "1", T3CODE_TELEMETRY_ENABLED: "false" };
for (const name of Object.keys(referenceEnv)) {
  if (/^(?:T3CODE_RUST_|RUST_ANYTHING_)/i.test(name)) delete referenceEnv[name];
  if (/^T3CODE_(?:RELAY_URL|CLERK_PUBLISHABLE_KEY|CLERK_CLI_OAUTH_CLIENT_ID)$/i.test(name)) {
    delete referenceEnv[name];
  }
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
      // Effect allocates fiber IDs at runtime. Preserve both migration messages and their payload.
      .replace(
        /^(\[<TIME>\] INFO \(#)\d+(\): (?:Running database migrations|Migrations ran successfully \{)\r?$)/gm,
        "$1<FIBER_ID>$2",
      )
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

for (const [name, argv, configured, seedConnect] of binary === "--project-capture" ? [] : cases) {
  NodeTest.test(name, () => {
    using scratch = NodeFS.mkdtempDisposableSync(NodePath.join(NodeOS.tmpdir(), "t3-cli-parity-"));
    const fallback = NodePath.join(scratch.path, "fallback.log");
    NodeFS.writeFileSync(fallback, "");
    const env = configured
      ? {
          ...referenceEnv,
          T3CODE_RELAY_URL: "https://relay.example.invalid",
          T3CODE_CLERK_PUBLISHABLE_KEY: `pk_test_${Buffer.from("clerk.example.invalid$").toString("base64")}`,
          T3CODE_CLERK_CLI_OAUTH_CLIENT_ID: "test-client",
        }
      : referenceEnv;
    if (typeof seedConnect === "string" && seedConnect.startsWith("setup-")) {
      for (const subject of ["node", "rust"]) {
        const secrets = NodePath.join(scratch.path, subject, "userdata", "secrets");
        NodeFS.mkdirSync(secrets, { recursive: true });
        NodeFS.writeFileSync(NodePath.join(secrets, "cloud-endpoint-runtime-config.bin"), "{}");
        if (seedConnect === "setup-publish") {
          NodeFS.writeFileSync(
            NodePath.join(secrets, "cloud-cli-desired-link.bin"),
            "publish_only",
          );
        } else if (seedConnect === "setup-revoked") {
          NodeFS.writeFileSync(NodePath.join(secrets, "cloud-link-revoked.bin"), "true");
        }
      }
    } else if (seedConnect) {
      for (const subject of ["node", "rust"]) {
        const secrets = NodePath.join(scratch.path, subject, "userdata", "secrets");
        NodeFS.mkdirSync(secrets, { recursive: true });
        for (const [name, value] of Object.entries({
          "cloud-cli-oauth-token": JSON.stringify({
            accessToken: "test-access",
            refreshToken: "test-refresh",
            expiresAtEpochMs: Date.now() + 3_600_000,
            identity: "parity@example.invalid",
          }),
          ...(seedConnect === "link" ? {} : { "cloud-cli-desired-link": "publish_only" }),
          ...(seedConnect === "pending" ? {} : { "cloud-linked-user-id": "user_parity" }),
          "cloud-relay-url": "https://relay.example.invalid",
          ...(seedConnect === "link" ? {} : { "cloud-publish-agent-activity": "true" }),
        })) {
          NodeFS.writeFileSync(NodePath.join(secrets, `${name}.bin`), value, { mode: 0o600 });
        }
      }
    }
    const expected = capture(process.execPath, [original, ...argv], scratch.path, {
      ...env,
      T3CODE_HOME: NodePath.join(scratch.path, "node"),
    });
    const actual = capture(native, argv, scratch.path, {
      ...env,
      T3CODE_HOME: NodePath.join(scratch.path, "rust"),
      RUST_ANYTHING_FALLBACK_LOG: fallback,
    });
    NodeAssert.default.deepEqual(actual, expected);
    if (seedConnect === "link" || seedConnect === "pending") {
      for (const subject of ["node", "rust"]) {
        const secrets = NodePath.join(scratch.path, subject, "userdata", "secrets");
        const desired = NodePath.join(secrets, "cloud-cli-desired-link.bin");
        const publish = NodePath.join(secrets, "cloud-publish-agent-activity.bin");
        if (seedConnect === "link") {
          NodeAssert.default.equal(NodeFS.readFileSync(desired, "utf8"), "publish_only");
          NodeAssert.default.equal(NodeFS.readFileSync(publish, "utf8"), "true");
        } else {
          NodeAssert.default.equal(NodeFS.existsSync(desired), false);
          NodeAssert.default.equal(NodeFS.readFileSync(publish, "utf8"), "false");
        }
      }
    }
    NodeAssert.default.equal(
      NodeFS.readFileSync(fallback, "utf8"),
      "",
      "Rust delegated to the original",
    );
  });
}
