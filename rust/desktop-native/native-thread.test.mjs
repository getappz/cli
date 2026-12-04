import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { threadOptions, launchInput } from "./native-thread.mjs";

const project = {
  id: "p",
  workspaceRoot: "/code",
  defaultModelSelection: { instanceId: "a", model: "legacy" },
};
const provider = {
  instanceId: "a",
  displayName: "Local",
  driver: "acpRegistry",
  enabled: true,
  installed: true,
  auth: { status: "unknown" },
  status: "ready",
  models: [{ slug: "machine", name: "Machine" }],
  workspaceSnapshots: [
    {
      cwd: "/code",
      models: [
        { slug: "x", name: "X" },
        { slug: "hidden", name: "Hidden" },
      ],
    },
  ],
};
const selected = { instanceId: "a", model: "x", options: [{ id: "effort", value: "low" }] };
const settings = {
  defaultRuntimeMode: "full-access",
  projectSettingsOverrides: { p: { defaultModelSelection: selected } },
  providerModelPreferences: { a: { hiddenModels: ["hidden"] } },
};
const config = { providers: [provider], settings };
const draft = {
  projectId: "p",
  title: "  Review  ",
  requestId: "abc-123",
  instanceId: "a",
  model: "x",
};

NodeTest.test(
  "offers this project's actual visible models and preserves its configured model options",
  () => {
    const choices = threadOptions(project, config);
    NodeAssert.deepEqual(choices.models, [{ instanceId: "a", model: "x", label: "Local · X" }]);
    NodeAssert.deepEqual(choices.defaultSelection, selected);
    const first = launchInput(draft, choices);
    NodeAssert.deepEqual(first, launchInput(draft, choices));
    NodeAssert.notEqual(first.commandId, first.threadId);
    NodeAssert.equal(first.runtimeMode, "approval-required");
    NodeAssert.equal(first.interactionMode, "default");
    NodeAssert.deepEqual(first.workspaceStrategy, { type: "root" });
    NodeAssert.deepEqual(first.modelSelection, selected);
    NodeAssert.equal(first.title, "Review");
    NodeAssert.throws(() => launchInput({ ...draft, model: "machine" }, choices));
    NodeAssert.throws(() => launchInput({ ...draft, title: " " }, choices));
  },
);

NodeTest.test("no defaults are guessed when configuration is stale or changes", () => {
  const stale = threadOptions(project, {
    ...config,
    settings: {
      ...settings,
      projectSettingsFolded: true,
      projectSettingsOverrides: {},
      defaultModelSelection: { instanceId: "a", model: "gone" },
    },
  });
  NodeAssert.equal(stale.defaultSelection, null);
  for (const patch of [
    { enabled: false },
    { installed: false },
    { availability: "unavailable" },
    { status: "error" },
    { auth: { status: "unauthenticated" } },
    { supportedRuntimeModes: ["full-access"] },
  ]) {
    NodeAssert.deepEqual(
      threadOptions(project, { ...config, providers: [{ ...provider, ...patch }] }).models,
      [],
    );
  }
  NodeAssert.deepEqual(
    threadOptions(project, {
      ...config,
      managedPolicy: { limits: { providers: { allowedDrivers: ["pi"] } } },
    }).models,
    [],
  );
  NodeAssert.deepEqual(
    threadOptions(project, {
      ...config,
      settings: {
        ...settings,
        projectSettingsOverrides: { p: { providerInstances: { a: { enabled: false } } } },
      },
    }).models,
    [],
  );
});
