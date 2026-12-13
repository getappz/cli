// Exports the Node server's config defaults (keybindings, editors, provider catalogs) and the
// Node-produced keybinding results the Rust server must reproduce, as
// rust/app/data/config-defaults.json. The Rust server embeds that file, so nothing here runs at
// runtime.
//
// Usage:
//   node rust/app/scripts/gen_config_defaults.mjs <repo-root>           (rewrite both files)
//   node rust/app/scripts/gen_config_defaults.mjs --check <repo-root>   (exit 1 if either is stale)
//
// Writes rust/app/data/config-defaults.json (embedded in the binary) and
// rust/app/tests/fixtures/keybindings-node.json (Node's keybinding results, used by tests only).
//
// <repo-root> must have dependencies installed (the sources import `effect`).
//
// Adapted from read_config_defaults.mjs in Ferrum (https://github.com/ttulttul/Ferrum), MIT:
//
//   MIT License
//
//   Copyright (c) 2026 ttulttul
//   Portions Copyright (c) 2026 T3 Tools Inc.
//
//   Permission is hereby granted, free of charge, to any person obtaining a copy
//   of this software and associated documentation files (the "Software"), to deal
//   in the Software without restriction, including without limitation the rights
//   to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//   copies of the Software, and to permit persons to whom the Software is
//   furnished to do so, subject to the following conditions:
//
//   The above copyright notice and this permission notice shall be included in all
//   copies or substantial portions of the Software.
//
//   THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//   IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//   FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//   AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//   LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//   OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//   SOFTWARE.
import * as NodeFS from "node:fs";
import * as NodeModule from "node:module";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

const args = process.argv.slice(2);
const check = args[0] === "--check";
if (check) args.shift();
const [rootArg] = args;
if (!rootArg) {
  console.error("usage: gen_config_defaults.mjs [--check] <repo-root>");
  process.exit(2);
}
const outputs = {
  data: NodeURL.fileURLToPath(new URL("../data/config-defaults.json", import.meta.url)),
  fixtures: NodeURL.fileURLToPath(
    new URL("../tests/fixtures/keybindings-node.json", import.meta.url),
  ),
};
const root = NodePath.resolve(rootArg);
const load = (p) => import(NodeURL.pathToFileURL(NodePath.join(root, p)));
const require = NodeModule.createRequire(NodePath.join(root, "apps/server/package.json"));
const { Schema, Cause, Effect, Exit } = await import(
  NodeURL.pathToFileURL(require.resolve("effect"))
);
const {
  DEFAULT_KEYBINDINGS,
  DEFAULT_RESOLVED_KEYBINDINGS,
  compileResolvedKeybindingsConfig,
  mergeWithDefaultKeybindings,
} = await load("packages/shared/src/keybindings.ts");
const { KeybindingRule, STATIC_KEYBINDING_COMMANDS } = await load(
  "packages/contracts/src/keybindings.ts",
);
const { ResolvedKeybindingFromConfig } = await load("apps/server/src/keybindings.ts");
const { fromLenientJson } = await load("packages/shared/src/schemaJson.ts");
const { EDITORS } = await load("packages/contracts/src/editor.ts");

const definitions = [
  ["codex", "apps/server/src/provider/CodexProvider.ts", "makePendingCodexProvider"],
  ["claudeAgent", "apps/server/src/provider/ClaudeProvider.ts", "makePendingClaudeProvider"],
  ["cursor", "packages/provider-cursor/src/server/status.ts", "buildInitialCursorProviderSnapshot"],
  ["opencode", "packages/provider-opencode/src/server/status.ts", "makePendingOpenCodeProvider"],
  ["antigravity", null, null],
  ["fx", "packages/provider-fx/src/server/status.ts", "buildInitialFxProviderSnapshot"],
  ["kiro", "packages/provider-kiro/src/server/status.ts", "buildInitialKiroProviderSnapshot"],
  ["muse", "packages/provider-muse/src/server/status.ts", "makePendingMuseProvider"],
  ["pi", "packages/provider-pi/src/server/status.ts", "buildInitialPiProviderSnapshot"],
];
const providers = {};
for (const [id, file, func] of definitions) {
  if (!file) {
    providers[id] = {
      displayName: "Antigravity",
      showInteractionModeToggle: false,
      supportsConversationRollback: true,
      supportsTextGeneration: false,
      supportedRuntimeModes: ["approval-required", "auto-accept-edits", "full-access"],
      models: [],
      slashCommands: [],
      skills: [],
      setup: { canAuthenticate: true, canInstall: true },
    };
    continue;
  }
  const initial = (await load(file))[func];
  const snapshot = await Effect.runPromise(
    initial({ enabled: false, customModels: [], binaryPath: "", homePath: "", serverUrl: "" }),
  );
  const catalog = {};
  for (const key of [
    "displayName",
    "showInteractionModeToggle",
    "reportsContextWindow",
    "supportedRuntimeModes",
    "supportsConversationRollback",
    "supportsTextGeneration",
    "models",
    "slashCommands",
    "skills",
  ]) {
    if (snapshot[key] !== undefined) catalog[key] = snapshot[key];
  }
  catalog.setup = { canAuthenticate: id === "cursor", canInstall: false };
  providers[id] = catalog;
}

// Mirrors loadRuntimeCustomKeybindingsConfig + loadConfigStateFromDisk in
// apps/server/src/keybindings.ts, minus the filesystem.
const decodeRaw = Schema.decodeUnknownExit(fromLenientJson(Schema.Array(Schema.Unknown)));
const decodeRule = Schema.decodeUnknownExit(KeybindingRule);
const decodeResolved = Schema.decodeExit(ResolvedKeybindingFromConfig);
const message = (detail) => detail.trim() || "Invalid keybindings configuration.";
function nodeConfigState(text) {
  const raw = decodeRaw(text);
  if (Exit.isFailure(raw)) {
    return {
      custom: [],
      total: DEFAULT_RESOLVED_KEYBINDINGS.length,
      issues: [
        {
          kind: "keybindings.malformed-config",
          message: message(`expected JSON array (${Cause.pretty(raw.cause)})`),
        },
      ],
    };
  }
  const rules = [];
  const issues = [];
  for (const [index, entry] of raw.value.entries()) {
    const rule = decodeRule(entry);
    const resolved = Exit.isFailure(rule) ? rule : decodeResolved(rule.value);
    if (Exit.isFailure(resolved)) {
      issues.push({
        kind: "keybindings.invalid-entry",
        index,
        message: message(Cause.pretty(resolved.cause)),
      });
    } else {
      rules.push(rule.value);
    }
  }
  const custom = compileResolvedKeybindingsConfig(rules);
  return { custom, total: mergeWithDefaultKeybindings(custom).length, issues };
}

// Every message that lists the static commands gets a placeholder instead of the ~3 KB list.
const commandList = STATIC_KEYBINDING_COMMANDS.map((command) => `"${command}"`).join(" | ");
const compact = (issues) =>
  issues.map((issue) => ({
    ...issue,
    message: issue.message.replaceAll(commandList, "{commands}"),
  }));

const ok = { key: "a", command: "chat.new" };
const badEntries = [
  42,
  null,
  "text",
  [],
  {},
  { key: "a" },
  { command: "chat.new" },
  { key: 1, command: "chat.new" },
  { key: null, command: "chat.new" },
  { key: "", command: "chat.new" },
  { key: "  ", command: "chat.new" },
  { key: "x".repeat(65), command: "chat.new" },
  { key: " " + "x".repeat(65) + " ", command: "chat.new" },
  // 33 surrogate pairs: 33 chars but 66 UTF-16 code units.
  { key: "\u{1F600}".repeat(33), command: "chat.new" },
  { ...ok, when: "" },
  { ...ok, when: "   " },
  { ...ok, when: "x".repeat(257) },
  { ...ok, when: "\u{1F600}".repeat(129) },
  { ...ok, when: 5 },
  { ...ok, when: null },
  { key: "a", command: "nope" },
  { key: "a", command: "" },
  { key: "a", command: 5 },
  { key: "a", command: null },
  { key: "a", command: {} },
  { key: "a", command: [] },
  { key: "a", command: true },
  { key: "a", command: "script.Bad.run" },
  { key: "a", command: "script..run" },
  { key: "a", command: "script.-a.run" },
  { key: "a", command: "script.a_b.run" },
  { key: "a", command: "script.build" },
  { key: "a", command: `script.${"a".repeat(25)}.run` },
  { key: "", command: "nope", when: "" },
  { key: "a", command: "nope", when: "" },
  { key: 1 },
  { key: "a", when: "" },
  { key: "a+b", command: "chat.new" },
  { key: "ctrl+", command: "chat.new" },
  { key: "ctrl+a+b", command: "chat.new" },
  { key: "mod", command: "chat.new" },
  { ...ok, when: "a &&" },
  { ...ok, when: "(a" },
  { ...ok, when: "a b" },
  { ...ok, when: "a & b" },
  { ...ok, when: `${"(".repeat(65)}a${")".repeat(65)}` },
];
const goodEntries = [
  ok,
  { key: " mod+shift++ ", command: "chat.new", when: " a && !b || (c) " },
  { key: "﻿Space", command: "chat.new", extra: 1 },
  { key: "esc", command: "script.0a-b.run" },
  { key: "a", command: `script.${"a".repeat(24)}.run` },
  { key: " " + "x".repeat(64) + " ", command: "chat.new" },
  // 32 pairs is exactly 64 units; 31 pairs plus one ASCII char is 63.
  { key: "\u{1F600}".repeat(32), command: "chat.new" },
  { key: "\u{1F600}".repeat(31) + "b", command: "chat.new" },
  { ...ok, when: `${"(".repeat(64)}a${")".repeat(64)}` },
];
const keybindingIssueFixtures = badEntries.map((entry) => {
  const { issues } = nodeConfigState(JSON.stringify([entry]));
  if (issues.length !== 1) throw new Error(`expected one issue for ${JSON.stringify(entry)}`);
  return { entry, message: compact(issues)[0].message };
});
// Whole-file cases run through the same Node decode path, with the resulting config state.
const fileTexts = [
  "",
  "   ",
  "{}",
  "7",
  "null",
  '"x"',
  "[1,",
  "[,]",
  "[1,,]",
  "[]",
  JSON.stringify(goodEntries),
  JSON.stringify([...badEntries, ...goodEntries]),
  '// comment\n[ /* block */ {"key":"mod+k","command":"chat.new",}, ]\n',
  '[{"key":"a//b","command":"chat.new"}, {"key":"c","command":"chat.new","when":"x"},]',
  '[{"key":"a","command":"chat.new"} /* unterminated',
];
const keybindingFileFixtures = fileTexts.map((text) => {
  const { custom, total, issues } = nodeConfigState(text);
  return { text, custom, total, issues: compact(issues) };
});

const files = {
  data: {
    defaultKeybindings: DEFAULT_KEYBINDINGS,
    defaultResolvedKeybindings: DEFAULT_RESOLVED_KEYBINDINGS,
    commands: STATIC_KEYBINDING_COMMANDS,
    // Availability discovery needs the labels (app bundle names) and the launch style (JetBrains).
    editors: EDITORS.map(({ id, label, commands, baseArgs, launchStyle }) => ({
      id,
      label,
      commands,
      baseArgs,
      launchStyle,
    })),
    providers,
  },
  // The merged list is the retained defaults followed by `custom`, so a fixture keeps the custom
  // rules and the merged length.
  fixtures: { keybindingIssueFixtures, keybindingFileFixtures },
};
const stale = [];
for (const [name, value] of Object.entries(files)) {
  const json = JSON.stringify(value, null, 2) + "\n";
  if (!check) {
    NodeFS.writeFileSync(outputs[name], json);
  } else if (
    !NodeFS.existsSync(outputs[name]) ||
    NodeFS.readFileSync(outputs[name], "utf8") !== json
  ) {
    stale.push(NodePath.relative(process.cwd(), outputs[name]));
  }
}
if (stale.length > 0) {
  console.error(
    `${stale.join(", ")} stale. Regenerate:\n  node rust/app/scripts/gen_config_defaults.mjs <repo-root>`,
  );
  process.exit(1);
}
