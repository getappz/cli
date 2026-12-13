// Paired Node/Rust cases for the folder each "No project" thread gets at launch. The only
// provider is a fixture Codex. Needs rustc.
//
//   node rust/app/tests/scratch_folders_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTest from "node:test";

import { withParent } from "./fixtures/paired_parent.mjs";
import { buildFixtureCodex, session, waitFor } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node scratch_folders_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.realpath(
  await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-scratch-")),
);
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();
NodeTest.after(() =>
  NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }),
);

async function cases({ db, server, cookie }) {
  const { home } = server;
  const seen = {};
  const rpc = await session({ origin: server.origin, cookie });
  const root = NodePath.join(home, "scratch");
  const shown = (text) =>
    text
      .replaceAll("\\\\", "/")
      .replaceAll("\\", "/")
      .replaceAll(home.replaceAll("\\", "/"), "<home>")
      .replace(/\d{4}-\d{2}-\d{2}/g, "<date>");
  const answer = async (tag, payload, pick = () => "ok") => {
    const exit = await rpc.call(tag, payload);
    if (exit._tag === "Success") return pick(exit.value);
    const error = exit.cause?.[0]?.error;
    if (!error) return { defect: true };
    const { cause: _, commandId: __, detail: ___, ...rest } = error;
    return { error: JSON.parse(shown(JSON.stringify(rest))) };
  };
  const threadOf = (id) => {
    const row = db
      .prepare("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?")
      .get(id);
    return row && JSON.parse(row.payload_json);
  };
  const folderOf = async (id) => {
    const thread = threadOf(id);
    if (!thread) return "no thread";
    const { worktreePath, branch } = thread;
    return {
      worktreePath: worktreePath && shown(worktreePath),
      branch,
      exists:
        worktreePath &&
        (await NodeFSP.stat(worktreePath).then(
          (stat) => stat.isDirectory(),
          () => false,
        )),
    };
  };
  try {
    const { projectId } = await answer("projects.ensureScratch", {}, (value) => value);
    const launch = async (threadId, fields = {}) => {
      const result = await answer("orchestration.launchThread", {
        commandId: "launch-" + threadId,
        projectId,
        threadId,
        title: threadId,
        modelSelection: { instanceId: "codex", model: "gpt-5.4" },
        runtimeMode: "auto-accept-edits",
        interactionMode: "default",
        workspaceStrategy: { type: "root" },
        ...fields,
      });
      // Node answers before the launch is prepared.
      if (result === "ok") {
        await waitFor(
          () => threadOf(threadId),
          () => threadId + " was not created",
        );
      }
      return [result, await folderOf(threadId)];
    };
    seen.prompted = await launch("prompted-thread", {
      title: "Ignored title",
      initialMessage: {
        text: "Fix the Łogin page, please: nöw and then [answer]",
        attachments: [],
      },
    });
    // The folder is not a checkout, and a second turn runs in it all the same.
    const runsOf = () =>
      db
        .prepare(
          "SELECT status FROM orchestration_v2_projection_runs WHERE thread_id=? ORDER BY ordinal",
        )
        .all("prompted-thread")
        .map(({ status }) => status);
    const settled = (count) =>
      waitFor(
        () => {
          const runs = runsOf();
          return runs.length === count &&
            !runs.some((status) => /queued|preparing|starting|running/.test(status))
            ? runs
            : undefined;
        },
        () => "prompted-thread did not settle: " + JSON.stringify(runsOf()),
      );
    await settled(1);
    seen.again = await answer("orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: "message-again",
      threadId: "prompted-thread",
      messageId: "message-again",
      text: "Go [answer]",
      attachments: [],
      createdBy: "user",
      creationSource: "web",
      dispatchMode: { type: "start_immediately" },
    });
    seen.runs = await settled(2);
    seen.titled = await launch("titled-thread", { title: "Ünïcode Títle" });
    seen.wordless = await launch("wordless-thread", { title: "!!!" });
    seen.clashFirst = await launch("one-same-suffix", { title: "Clash" });
    seen.clashSecond = await launch("two-same-suffix", { title: "Clash" });
    seen.worktree = await launch("worktree-thread", {
      workspaceStrategy: { type: "worktree", baseRef: "main" },
    });
    seen.branchAsked = await launch("branch-thread", {
      workspaceStrategy: { type: "root", branch: "main" },
    });
    const shared = threadOf("titled-thread")?.worktreePath;
    seen.shared = await launch("sharing-thread", {
      workspaceStrategy: { type: "existing_worktree", worktreePath: shared },
    });
    seen.replayed = await launch("titled-thread", { title: "Ünïcode Títle" });
    seen.folders = (await NodeFSP.readdir(root)).map(shown).sort();
  } finally {
    rpc.close();
  }
  return seen;
}

for (const [label, native] of [
  ["node", undefined],
  ["rust", binary],
]) {
  if (selected && selected !== label) continue;
  NodeTest.test(label + " scratch folders", { timeout: 600_000 }, async () => {
    const settings = () => ({
      providerInstances: {
        codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
      },
    });
    await withParent(native, { scratch, settings }, async (context) => {
      const seen = await cases(context);
      outcomes.set(label, seen);
      if (process.env.T3_PARITY_PRINT) console.log(label, JSON.stringify(seen, null, 1));
    });
  });
}

NodeTest.test("Node and Rust agree", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  NodeAssert.deepEqual(rust, node);
});
