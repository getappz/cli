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

NodeTest.test(
  "first send launches with the shared title seed and one stable initial message",
  () => {
    const choices = threadOptions(project, config);
    const prompt = "Review\n  the draft";
    const input = launchInput({ ...draft, prompt }, choices);
    NodeAssert.equal(input.title, "Review the draft");
    NodeAssert.equal(input.generateTitle, true);
    NodeAssert.deepEqual(input.initialMessage, {
      messageId: "native-message-" + draft.requestId,
      text: prompt,
      attachments: [],
    });
    NodeAssert.deepEqual(launchInput({ ...draft, prompt }, choices), input);
    NodeAssert.throws(() => launchInput({ ...draft, prompt: " " }, choices));
  },
);

NodeTest.test(
  "modes honor project defaults, provider support, managed ceilings and folder limits",
  () => {
    const choices = threadOptions(
      project,
      { ...config, managedPolicy: { organization: "Example", limits: { maxRuntimeMode: "auto" } } },
      { a: [{ mode: "auto", reason: "project-settings" }] },
    );
    NodeAssert.equal(choices.defaultMode, "full-access");
    NodeAssert.throws(() => launchInput({ ...draft, runtimeMode: "full-access" }, choices));
    NodeAssert.throws(() => launchInput({ ...draft, runtimeMode: "auto" }, choices));
    NodeAssert.equal(
      launchInput({ ...draft, runtimeMode: "auto-accept-edits" }, choices).runtimeMode,
      "auto-accept-edits",
    );
    const narrow = threadOptions(project, {
      ...config,
      providers: [{ ...provider, supportedRuntimeModes: ["full-access"] }],
    });
    NodeAssert.deepEqual(
      narrow.modes.a.map((m) => m.id),
      ["full-access"],
    );
    NodeAssert.throws(() => launchInput(draft, narrow));
  },
);

NodeTest.test(
  "an attachment-only first message keeps the existing launch identity and title",
  () => {
    const choices = threadOptions(project, config);
    const image = {
      type: "image",
      name: "screen.png",
      mimeType: "image/png",
      sizeBytes: 70,
      id: "pending-image",
    };
    const input = launchInput({ ...draft, prompt: " " }, choices, [image]);
    NodeAssert.equal(input.title, "Attached image");
    NodeAssert.equal(input.commandId, "native-create-abc-123");
    NodeAssert.equal(input.threadId, "native-thread-abc-123");
    NodeAssert.deepEqual(input.initialMessage.attachments, [image]);
    NodeAssert.match(input.initialMessage.text, /User attached one or more files/);
    NodeAssert.throws(() => launchInput(draft, choices, [image]), /initial message/);
  },
);
