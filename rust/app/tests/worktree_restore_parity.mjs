// Paired Node/Rust cases for what a send and a terminal do with a removed worktree, and for
// `thread.delete`, over disposable repositories. The only provider is a fixture Codex. Needs rustc.
//
//   node rust/app/tests/worktree_restore_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTest from "node:test";

import { withParent } from "./fixtures/paired_parent.mjs";
import { buildFixtureCodex, session, waitFor } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node worktree_restore_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.realpath(
  await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-restore-")),
);
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();
NodeTest.after(() =>
  NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }),
);

const git = (cwd, ...args) =>
  NodeChildProcess.execFileSync(
    "git",
    ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", ...args],
    { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] },
  ).trim();
const exists = (path) =>
  NodeFSP.stat(path).then(
    () => true,
    () => false,
  );

const LAYOUT = `
import { execFileSync } from "node:child_process";
import { appendFileSync } from "node:fs";
const { T3_PROJECT_ROOT: cwd, T3_WORKTREE_BRANCH: branch, T3_WORKTREE_BASE: base } = process.env;
const path = process.env.T3_WORKTREE_PROJECT_PATH;
const git = (...args) => execFileSync("git", args, { cwd, stdio: "ignore" });
appendFileSync("laid.log", JSON.stringify({ branch, base }) + "\\n");
if (process.argv[2] === "fail") process.exit(3);
git("worktree", "add", ...(base ? ["-b", branch, path, base] : [path, branch]));
`;

async function cases({ agent, db, server, cookie }) {
  const { home, workspace } = server;
  const seen = {};
  const trees = NodePath.join(home, "trees");
  // Only <worktrees>/<repository>/<branch> is restored.
  const tree = (name) => NodePath.join(trees, "workspace", name);
  const shown = (text) =>
    text
      .replaceAll("\\\\", "/")
      .replaceAll("\\", "/")
      .replaceAll(home.replaceAll("\\", "/"), "<home>");
  const rpc = await session({ origin: server.origin, cookie });
  const answer = async (tag, payload, pick = () => "ok") => {
    const exit = await rpc.call(tag, payload);
    if (exit._tag === "Success") return pick(exit.value);
    const error = exit.cause?.[0]?.error;
    if (!error) return { defect: true };
    // The Rust server words a refused command in `message` only.
    const { cause: _, commandId: __, detail: ___, ...rest } = error;
    return { error: JSON.parse(shown(JSON.stringify(rest))) };
  };
  const command = (type, commandId, fields) =>
    answer("orchestration.dispatchCommand", { type, commandId, ...fields });
  try {
    git(workspace, "init", "-q", "-b", "main");
    await NodeFSP.mkdir(NodePath.join(workspace, "sub"));
    await NodeFSP.writeFile(NodePath.join(workspace, "sub", "file"), "a");
    git(workspace, "add", "sub");
    git(workspace, "commit", "-q", "-m", "a");
    const { project_id: projectId } = db
      .prepare("SELECT project_id FROM projection_projects")
      .get();
    const restored = ["send", "ws", "open", "sub", "attach"];
    const blocked = ["send-blocked", "ws-blocked", "open-blocked"];
    const names = [...restored, ...blocked, "restart", "outside", "present"];
    for (const name of names) {
      git(workspace, "worktree", "add", "-q", "-b", name, tree(name));
      NodeAssert.equal(
        await answer("orchestration.launchThread", {
          commandId: "launch-" + name,
          projectId,
          threadId: name,
          title: name,
          modelSelection: { instanceId: "codex", model: "gpt-5.4" },
          runtimeMode: "auto-accept-edits",
          interactionMode: "default",
          workspaceStrategy: { type: "existing_worktree", worktreePath: tree(name), branch: name },
        }),
        "ok",
      );
    }
    for (const name of names) {
      if (name !== "present") git(workspace, "worktree", "remove", "--force", tree(name));
    }
    // A branch checked out elsewhere cannot be put back.
    for (const name of blocked) {
      git(workspace, "worktree", "add", "-q", NodePath.join(home, "blockers", name), name);
    }
    const checkout = async (name) =>
      (await exists(NodePath.join(tree(name), ".git")))
        ? git(tree(name), "branch", "--show-current")
        : null;

    const runsOf = (thread) =>
      db
        .prepare(
          "SELECT status FROM orchestration_v2_projection_runs WHERE thread_id=? ORDER BY ordinal",
        )
        .all(thread)
        .map(({ status }) => status);
    const settled = (thread) =>
      waitFor(
        () => {
          const runs = runsOf(thread);
          return runs.length > 0 &&
            !runs.some((status) => /queued|preparing|starting|running/.test(status))
            ? runs
            : undefined;
        },
        () => thread + " did not settle: " + JSON.stringify(runsOf(thread)),
      );
    const mcp = async (name, args) => {
      const result = await agent.call(name, args);
      if (result.rpcError) return { rejected: true };
      const text = result.content?.[0]?.text ?? "";
      const body = result.structuredContent ?? (text.startsWith("{") ? JSON.parse(text) : text);
      return result.isError
        ? { code: body.code, message: shown(body.message ?? String(body)) }
        : "ok";
    };

    const send = (thread) => ({
      threadId: thread,
      message: "Go [answer]",
      clientRequestId: "send-" + thread,
    });
    seen.mcpSend = await mcp("t3_thread_send", send("send"));
    seen.mcpSendBranch = await checkout("send");
    seen.mcpSendRuns = await settled("send");
    seen.mcpSendBlocked = await mcp("t3_thread_send", send("send-blocked"));
    seen.mcpSendBlockedRuns = runsOf("send-blocked");
    if (process.env.T3_PARITY_PRINT) console.log(JSON.stringify(seen));
    // A replay keeps its answer, whatever became of the folder since.
    // The provider still sits in the folder, which Windows cannot remove, so it is emptied.
    for (const entry of await NodeFSP.readdir(tree("send"))) {
      await NodeFSP.rm(NodePath.join(tree("send"), entry), { recursive: true, force: true });
    }
    git(workspace, "worktree", "prune");
    git(workspace, "worktree", "add", "-q", NodePath.join(home, "blockers", "send"), "send");
    seen.mcpSendReplay = await mcp("t3_thread_send", send("send"));

    for (const thread of ["ws", "ws-blocked"]) {
      seen[thread] = await command("message.dispatch", "message-" + thread, {
        threadId: thread,
        messageId: "message-" + thread,
        text: "Go [answer]",
        attachments: [],
        createdBy: "user",
        creationSource: "web",
        dispatchMode: { type: "start_immediately" },
      });
      seen[thread + " runs"] = await settled(thread);
      seen[thread + " branch"] = await checkout(thread);
    }

    const terminal = (method, thread, extra = {}) =>
      answer(
        "terminal." + method,
        { threadId: thread, terminalId: "term-1", cwd: tree(thread), ...extra },
        (value) => {
          const { status, cwd, worktreePath } = value.snapshot ?? value;
          return JSON.parse(shown(JSON.stringify({ status, cwd, worktreePath })));
        },
      );
    seen.open = await terminal("open", "open");
    seen.openBranch = await checkout("open");
    seen.sub = await terminal("open", "sub", { cwd: NodePath.join(tree("sub"), "sub") });
    seen.subBranch = await checkout("sub");
    seen.attach = await terminal("attach", "attach");
    seen.attachBranch = await checkout("attach");
    seen.restart = await terminal("restart", "restart", { cols: 80, rows: 24 });
    seen.restartBranch = await checkout("restart");
    seen.openBlocked = await terminal("open", "open-blocked");
    seen.openBlockedBranch = await checkout("open-blocked");
    seen.outside = await terminal("open", "outside", { cwd: NodePath.join(home, "missing") });
    seen.outsideBranch = await checkout("outside");
    seen.present = await terminal("open", "present");

    // A project that lays its own worktrees out rebuilds them with that command, when it may.
    await NodeFSP.writeFile(NodePath.join(workspace, "layout.mjs"), LAYOUT);
    const layout = async (create) => {
      await NodeFSP.writeFile(
        NodePath.join(workspace, "t3.json"),
        JSON.stringify({ worktreeLayout: { create } }),
      );
    };
    const approve = (command) =>
      answer("workspace.approveLayoutCommands", {
        projectId,
        approvals: [{ kind: "create", command }],
      });
    const run = "node layout.mjs";
    await layout(run);
    seen.approve = await approve(run);
    const laidOut = ["laid", "laid-unapproved", "laid-failed"];
    const folderOf = (thread) =>
      JSON.parse(
        db
          .prepare("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?")
          .get(thread).payload_json,
      ).worktreePath;
    for (const name of laidOut) {
      seen["launch " + name] = await answer("orchestration.launchThread", {
        commandId: "launch-" + name,
        projectId,
        threadId: name,
        title: name,
        modelSelection: { instanceId: "codex", model: "gpt-5.4" },
        runtimeMode: "auto-accept-edits",
        interactionMode: "default",
        workspaceStrategy: { type: "worktree", baseRef: "main", branch: name },
      });
      await waitFor(
        async () => folderOf(name) && (await exists(NodePath.join(folderOf(name), ".git"))),
        () => name + " was not laid out",
      );
    }
    for (const name of laidOut) git(workspace, "worktree", "remove", "--force", folderOf(name));
    const runs = async () =>
      (await NodeFSP.readFile(NodePath.join(workspace, "laid.log"), "utf8"))
        .trim()
        .split("\n")
        .map((line) => JSON.parse(line));
    const reopen = async (name) => {
      const before = (await runs()).length;
      const exit = await answer("terminal.open", {
        threadId: name,
        terminalId: "term-1",
        cwd: folderOf(name),
      });
      return {
        exit,
        branch: git(folderOf(name), "branch", "--show-current"),
        ran: (await runs()).slice(before),
      };
    };
    seen.laid = await reopen("laid");
    seen.withdraw = await approve(null);
    seen.laidUnapproved = await reopen("laid-unapproved");
    const failing = "node layout.mjs fail";
    await layout(failing);
    seen.approveFailing = await approve(failing);
    seen.laidFailed = await reopen("laid-failed");

    // thread.delete
    const deleted = (thread) =>
      db
        .prepare("SELECT deleted_at FROM orchestration_v2_projection_threads WHERE thread_id=?")
        .get(thread)?.deleted_at != null;
    seen.deleteUnknown = await command("thread.delete", "delete-unknown", { threadId: "nope" });
    seen.deleteUsed = await command("thread.delete", "delete-used", {
      threadId: "ws",
      onlyIfUnused: true,
    });
    seen.usedKept = !deleted("ws");
    seen.deleteUnused = await command("thread.delete", "delete-unused", {
      threadId: "outside",
      onlyIfUnused: true,
    });
    seen.unusedGone = deleted("outside");
    seen.deleteOpen = await command("thread.delete", "delete-open", { threadId: "open" });
    seen.deleteReplay = await command("thread.delete", "delete-open", { threadId: "open" });
    seen.deleteAgain = await command("thread.delete", "delete-again", { threadId: "open" });
    // Node closes the terminals after answering.
    seen.deletedTerminal = await waitFor(
      async () => {
        const write = await answer("terminal.write", {
          threadId: "open",
          terminalId: "term-1",
          data: "x",
        });
        return write === "ok" ? undefined : write;
      },
      () => "The deleted thread's terminal stayed open",
    );
    seen.deletedFolderKept = await checkout("open");

    // A delete takes the thread's stored files and preview tabs, and no other thread's.
    const upload = async ({ bytes, ...metadata }) => {
      metadata.sizeBytes = bytes.length;
      const issued = await answer("attachments.createUploadUrl", metadata, (value) => value);
      const response = await fetch(server.origin + issued.relativeUrl, {
        method: "POST",
        body: bytes,
        signal: AbortSignal.timeout(10_000),
      });
      NodeAssert.equal(response.status, 204);
      return { ...metadata, id: issued.attachmentId };
    };
    const owners = ["present", "attach"];
    const text = Buffer.from("abc");
    // The Rust server checks an image's first bytes.
    const png = Buffer.from("89504e470d0a1a0a", "hex");
    for (const thread of owners) {
      const attachments = [
        await upload({ type: "file", name: "notes.txt", mimeType: "text/plain", bytes: text }),
        await upload({ type: "image", name: "shot.png", mimeType: "image/png", bytes: png }),
      ];
      seen[thread + " attached"] = await command("message.dispatch", "files-" + thread, {
        threadId: thread,
        messageId: "files-" + thread,
        text: "Go [answer]",
        attachments,
        createdBy: "user",
        creationSource: "web",
        dispatchMode: { type: "start_immediately" },
      });
      await settled(thread);
      seen[thread + " tab"] = await answer("preview.open", { threadId: thread });
    }
    const storedFiles = async () => {
      const names = await NodeFSP.readdir(NodePath.join(server.state, "attachments"));
      return names.filter((name) => !name.startsWith("pending-")).sort();
    };
    const filesOf = async (thread) =>
      (await storedFiles())
        .filter((name) => name.startsWith(thread + "-"))
        .map((name) => NodePath.extname(name))
        .sort();
    const tabs = (thread) =>
      answer("preview.list", { threadId: thread }, (value) => value.sessions.length);
    seen.ownedBefore = [await filesOf("present"), await filesOf("attach"), await tabs("present")];
    NodeAssert.equal(seen.ownedBefore[2], 1, JSON.stringify(seen["present tab"]));
    seen.deleteOwner = await command("thread.delete", "delete-owner", { threadId: "present" });
    // Node cleans up after answering.
    await waitFor(
      async () =>
        (await filesOf("present")).length === 0 && (await tabs("present")) === 0 ? true : undefined,
      () => "The deleted thread kept its files or preview tabs",
    );
    seen.ownedAfter = [await filesOf("attach"), await tabs("attach")];

    // The parent goes with its side chat and its running subagent.
    seen.fork = await command("thread.fork", "fork-side", {
      sourceThreadId: "parent",
      targetThreadId: "side",
      sideChat: true,
      sourcePoint: { type: "latest_stable" },
      createdBy: "user",
      creationSource: "web",
    });
    seen.delegated = await mcp("delegate_task", { task: "Keep working", clientRequestId: "held" });
    const child = await waitFor(
      () =>
        db
          .prepare(
            `SELECT thread_id FROM orchestration_v2_projection_threads
              WHERE json_extract(payload_json,'$.lineage.relationshipToParent')='subagent'`,
          )
          .get()?.thread_id,
      () => "No subagent thread",
    );
    const attempted = db.prepare(
      "SELECT count(*) AS count FROM orchestration_v2_projection_run_attempts WHERE thread_id=?",
    );
    await waitFor(
      () => runsOf(child).includes("running") && attempted.get(child).count > 0,
      () => "The subagent did not start: " + JSON.stringify(runsOf(child)),
    );
    const family = { parent: "parent", side: "side", child };
    seen.deleteParent = await command("thread.delete", "delete-parent", { threadId: "parent" });
    seen.family = {};
    for (const [label, thread] of Object.entries(family)) {
      const all = (sql) => db.prepare(sql).all(thread).map(Object.values).map(String).sort();
      seen.family[label] = {
        deleted: deleted(thread),
        events: all(
          `SELECT event_type FROM orchestration_events
            WHERE stream_id=? AND command_id LIKE 'delete-parent%'`,
        ),
        effects: all(
          `SELECT effect_type FROM orchestration_v2_effect_outbox
            WHERE thread_id=? AND command_id LIKE 'delete-parent%'`,
        ),
        attempts: all(
          "SELECT status FROM orchestration_v2_projection_run_attempts WHERE thread_id=?",
        ),
      };
    }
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
  NodeTest.test(label + " restore and delete", { timeout: 600_000 }, async () => {
    const settings = (home) => ({
      worktreesDirectory: NodePath.join(home, "trees"),
      providerInstances: {
        codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
      },
    });
    await withParent(
      native,
      { scratch, settings, scopes: ["preview:operate"] },
      async (context) => {
        const seen = await cases(context);
        outcomes.set(label, seen);
        if (process.env.T3_PARITY_PRINT) console.log(label, JSON.stringify(seen, null, 1));
      },
    );
  });
}

NodeTest.test("Node and Rust agree", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  // The Rust server records no provider sessions, so a delete detaches none there.
  for (const thread of Object.values(node.family)) {
    for (const key of ["events", "effects"]) {
      thread[key] = thread[key].filter((name) => !name.startsWith("provider-session."));
    }
  }
  NodeAssert.deepEqual(rust, node);
});
