import * as NodeFS from "node:fs";
import * as NodeChildProcess from "node:child_process";
import { inventory } from "./surface_inventory.mjs";

const root = new URL("../../../", import.meta.url);
const source = inventory();
const observed = JSON.parse(
  NodeFS.readFileSync(new URL("presence-evidence.json", import.meta.url), "utf8"),
);
const names = (entries) => [...new Set(entries.map(({ value }) => value))].sort();
const node = names(source.node.mcp);
const rust = names(source.rust.mcp);
const union = [...new Set([...node, ...rust])].sort();
const report = {
  base: observed.base,
  sourceHead: NodeChildProcess.execFileSync("git", ["rev-parse", "HEAD"], {
    cwd: root,
    encoding: "utf8",
  }).trim(),
  complete: false,
  semantics:
    "Offline source candidates joined with prior scoped listings; no behavior or aggregate runtime presence claim.",
  limitations: [
    "RPC Rust literal matches are candidates, not dispatch or successful reply proof.",
    "MCP declaration extraction is heuristic; dynamic factories and conditional visibility need review.",
    "Prior runtime evidence has its own sourceHead; this script does not rerun servers.",
    "Device, preview and other capability scopes are not fully listed.",
    "macOS, live, accounts, paid and deployed evidence remains unverified.",
  ],
  rpc: source.node.rpc.map((name) => ({
    name,
    rustLiteralCandidate: source.rust.rpc.includes(name),
    focusedRuntimeObservation: Object.hasOwn(observed.evidence.node, name),
  })),
  mcp: union.map((name) => ({
    name,
    declarations: {
      node: source.node.mcp.filter(({ value }) => value === name),
      rust: source.rust.mcp.filter(({ value }) => value === name),
    },
    priorListings: Object.fromEntries(
      ["node", "rust"].map((side) => [
        side,
        Object.fromEntries(
          ["threadlessTools", "launchedThreadTools"].map((scope) => [
            scope,
            observed.evidence[side][scope].includes(name),
          ]),
        ),
      ]),
    ),
  })),
  priorRuntimeSourceHead: observed.sourceHead,
};
const output = process.argv[2];
if (!output) throw new Error("Usage: node presence_inventory.mjs <output.json>");
NodeFS.writeFileSync(output, JSON.stringify(report, null, 2) + "\n");
