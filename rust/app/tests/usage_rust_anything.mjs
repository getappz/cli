import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

const [binary, ...selected] = process.argv.slice(2);
if (!binary) {
  throw new Error("Pass the path to the Rust t3 binary and, optionally, Usage scenario names.");
}

const scenarios =
  selected.length > 0
    ? selected
    : [
        "daily",
        "hourly",
        "invalid-window",
        "rates",
        "consent",
        "grant",
        "scope",
        "pi",
        "muse",
        "claude-limits",
        "fast-pricing",
        "retained-transcript",
        "limits",
        "grok-opencode",
        "antigravity-limits",
        "cursor-limits",
        "opencode-limits",
      ];
if (scenarios.some((name) => !/^[a-z][a-z0-9-]*$/.test(name))) {
  throw new Error("Usage scenarios must be lowercase names separated by hyphens.");
}

const recording = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-usage-recording-"));
const input = NodePath.join(recording, "inputs.jsonl");
const harness = NodeURL.fileURLToPath(new URL("./usage_parity.mjs", import.meta.url));
const nodeEntry = NodeURL.fileURLToPath(
  new URL("../../../apps/server/dist/bin.mjs", import.meta.url),
);
const env = {
  ...process.env,
  T3_USAGE_PARITY_NODE_ENTRY: process.env.T3_USAGE_PARITY_NODE_ENTRY ?? nodeEntry,
  RAYON_NUM_THREADS: process.env.RAYON_NUM_THREADS ?? "2",
};
NodeFS.writeFileSync(
  input,
  scenarios.map((name) => JSON.stringify({ name, args: [name] })).join("\n") + "\n",
);

function run(args) {
  const result = NodeChildProcess.spawnSync("rust-anything", args, {
    env,
    stdio: "inherit",
    windowsHide: true,
  });
  if (result.error) throw result.error;
  if (result.status !== 0) process.exit(result.status ?? 1);
}

console.log(`Usage recording: ${recording}`);
run([
  "app",
  "record",
  recording,
  "--inputs",
  input,
  "--timeout",
  "190",
  "--name",
  "t3-usage",
  "--no-traps",
  "--",
  process.execPath,
  harness,
]);

// The recorder can faithfully capture an oracle crash, which is invalid evidence of Usage parity.
for (const name of scenarios) {
  const cases = NodePath.join(recording, "rust", "app-cases");
  const spec = NodeFS.readFileSync(NodePath.join(cases, `${name}.toml`), "utf8");
  if (!/^status\.code\s*=\s*0\s*$/m.test(spec)) {
    throw new Error(
      `Node failed the ${name} scenario. See ${NodePath.join(cases, `${name}.stderr`)}.`,
    );
  }
  JSON.parse(NodeFS.readFileSync(NodePath.join(cases, `${name}.stdout`), "utf8"));
}

const build = [process.execPath, harness, "--native", NodePath.resolve(binary)]
  .map((arg) => JSON.stringify(NodePath.sep === "\\" ? arg.replaceAll("\\", "/") : arg))
  .join(" ");
run(["app", "replay", recording, "--build", build, "--timeout", "110"]);
