// Paired Node/Rust cases for the thread pull request link tools, the browser link commands and
// `pullRequests.linkedThreads`. No forge is called: every link is stored as named.
//
//   node rust/app/tests/thread_pull_request_links_parity.mjs <Rust binary> [node|rust]
import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import {
  open,
  outcome,
  paired,
  seededAt,
  seedProject,
  seedThread,
  threadRow,
} from "./mcp_parity.mjs";

const tools = [
  "link_pull_request",
  "link_pull_requests",
  "unlink_pull_request",
  "unlink_pull_requests",
  "list_thread_pull_requests",
];

/** What a command stored, without clock readings. */
function stored(state, threadId) {
  const thread = threadRow(state, threadId);
  return {
    pullRequests: (thread.pullRequests ?? []).map(({ linkedAt: _linkedAt, ...link }) => link),
    linkedPullRequest: thread.linkedPullRequest ?? null,
    touched: thread.updatedAt !== seededAt,
  };
}

const snapshot = (state, headBranch, baseBranch) => ({
  state,
  title: headBranch,
  headBranch,
  baseBranch,
  isDraft: false,
  updatedAt: seededAt,
  syncedAt: seededAt,
});

const link = (number, extra = {}) => ({
  host: "github.com",
  repository: "acme/app",
  number,
  url: `https://github.com/acme/app/pull/${number}`,
  source: "agent",
  linkedAt: seededAt,
  snapshot: null,
  stack: null,
  ...extra,
});

paired("thread pull request links", async ({ home, state, client, rpc }, seen) => {
  const checkout = NodePath.join(home, "checkout");
  await NodeFSP.mkdir(checkout);
  for (const args of [
    ["init", "-q"],
    ["remote", "add", "origin", "git@github.com:Acme/App.git"],
  ]) {
    NodeChildProcess.execFileSync("git", args, { cwd: checkout, windowsHide: true });
  }
  seedProject(state, checkout);
  seedThread(state, "main");
  seedThread(state, "other");
  seedThread(state, "child", {
    lineage: { rootThreadId: "main", parentThreadId: "main", relationshipToParent: "subagent" },
  });
  seedThread(state, "stacked", {
    pullRequests: [
      link(1, { snapshot: snapshot("merged", "a", "main") }),
      link(2, { snapshot: snapshot("open", "b", "a"), linkedAt: new Date().toISOString() }),
      link(3, { snapshot: snapshot("closed", "c", "z") }),
      link(4, { source: "stack-dismissed" }),
    ],
  });
  seedThread(state, "many", {
    pullRequests: Array.from({ length: 52 }, (_, index) => link(index + 1)),
  });
  seedThread(state, "branch", {
    branchPullRequest: {
      projectId: "parity-project",
      repository: "acme/app",
      number: 9,
      url: "https://github.com/acme/app/pull/9",
    },
  });

  const full = await client("full-access");
  const low = await client("approval-required");
  const readOnly = await client("read-only");

  const listed = await full.tools();
  for (const name of tools) {
    const tool = listed.find((entry) => entry.name === name);
    seen["listed " + name] = tool
      ? {
          description: tool.description,
          properties: Object.keys(tool.inputSchema.properties).sort(),
          required: [...(tool.inputSchema.required ?? [])].sort(),
        }
      : null;
  }

  const step = async (label, tool, args, thread = "main", who = full) => {
    seen[label] = {
      result: outcome(await who.call(tool, args)),
      thread: stored(state, thread),
    };
  };
  const on = (extra) => ({ threadId: "main", ...extra });

  await step("no thread", "link_pull_request", { url: "https://github.com/acme/app/pull/1" });
  await step("unknown thread", "link_pull_request", {
    threadId: "nope",
    url: "https://github.com/acme/app/pull/1",
  });
  await step("list unknown thread", "list_thread_pull_requests", { threadId: "nope" });
  await step(
    "above ceiling",
    "link_pull_request",
    on({ url: "https://github.com/a/b/pull/1" }),
    "main",
    low,
  );
  await step(
    "read only",
    "link_pull_request",
    on({ url: "https://github.com/a/b/pull/1" }),
    "main",
    readOnly,
  );
  await step("read only list", "list_thread_pull_requests", on({}), "main", readOnly);
  await step("url", "link_pull_request", on({ url: "https://github.com/Acme/App/pull/1/files" }));
  await step("url again", "link_pull_request", on({ url: "https://github.com/acme/app/pull/1" }));
  await step(
    "repository and number",
    "link_pull_request",
    on({ repository: "Acme/App", number: 2 }),
  );
  await step(
    "other host",
    "link_pull_request",
    on({ host: "gitlab.com", repository: "g/sub/p", number: 3 }),
  );
  await step(
    "self hosted",
    "link_pull_request",
    on({ host: "code.example.com", repository: "a/b", number: 4 }),
  );
  await step("invalid url", "link_pull_request", on({ url: "https://example.com/nothing" }));
  await step("incomplete", "link_pull_request", on({ repository: "acme/app" }));
  await step("bad repository", "link_pull_request", on({ repository: "acme", number: 5 }));
  await step("zero number", "link_pull_request", on({ repository: "acme/app", number: 0 }));
  await step(
    "several",
    "link_pull_requests",
    on({
      urls: [
        "https://github.com/acme/app/pull/1",
        "https://github.com/acme/app/pull/6",
        "https://github.com/acme/app/pull/6/files",
        "https://bitbucket.org/w/r/pull-requests/7",
        "nonsense",
      ],
    }),
  );
  await step("no urls", "link_pull_requests", on({ urls: [] }));
  await step("list", "list_thread_pull_requests", on({}));
  await step(
    "child",
    "link_pull_request",
    { threadId: "child", url: "https://github.com/acme/app/pull/1" },
    "child",
  );
  await step("unlink", "unlink_pull_request", on({ repository: "acme/app", number: 2 }));
  await step("unlink again", "unlink_pull_request", on({ repository: "acme/app", number: 2 }));

  await step("stack list", "list_thread_pull_requests", { threadId: "stacked" }, "stacked");
  await step(
    "stack list open",
    "list_thread_pull_requests",
    { threadId: "stacked", states: ["open"] },
    "stacked",
  );
  await step(
    "stack list unfiltered",
    "list_thread_pull_requests",
    { threadId: "stacked", states: [] },
    "stacked",
  );
  await step(
    "unlink by state",
    "unlink_pull_requests",
    { threadId: "stacked", states: ["merged", "closed"] },
    "stacked",
  );
  await step("no states", "unlink_pull_requests", { threadId: "stacked", states: [] }, "stacked");

  const first = outcome(await full.call("list_thread_pull_requests", { threadId: "many" }));
  seen["first page"] = first;
  seen["second page"] = outcome(
    await full.call("list_thread_pull_requests", { threadId: "many", cursor: first.nextCursor }),
  );

  await step(
    "unlink branch",
    "unlink_pull_request",
    { threadId: "branch", number: 9, repository: "acme/app" },
    "branch",
  );

  // The commands a browser sends.
  const dispatch = async (label, command, thread = "branch") => {
    const exit = await rpc("orchestration.dispatchCommand", {
      commandId: "browser:" + label,
      threadId: thread,
      ...command,
    });
    seen[label] = { result: exit._tag, thread: stored(state, thread) };
  };
  const pr = (number) => ({ host: "github.com", repository: "acme/app", number });
  const linking = (number, source) => ({
    type: "thread.pull-request.link",
    ...pr(number),
    url: `https://github.com/acme/app/pull/${number}`,
    source,
  });
  await dispatch("browser link", linking(10, "manual"));
  await dispatch("browser relink", linking(9, "manual"));
  await dispatch("browser unlink", { type: "thread.pull-request.unlink", ...pr(10) });
  seen["browser unknown thread"] = (
    await rpc("orchestration.dispatchCommand", {
      commandId: "browser:unknown",
      threadId: "missing",
      ...linking(11, "manual"),
    })
  )._tag;

  const linkedThreads = async (label, input) => {
    const exit = await rpc("pullRequests.linkedThreads", input);
    seen[label] = exit._tag === "Success" ? exit.value : exit;
  };
  {
    using db = open(state);
    db.prepare("UPDATE orchestration_v2_projection_threads SET updated_at=?").run(seededAt);
  }
  const of = (number, extra = {}) => ({
    projectId: "parity-project",
    repository: "Acme/App",
    number,
    ...extra,
  });
  await linkedThreads("linked threads", of(1, { host: "GitHub.com" }));
  await linkedThreads("linked threads on the project's host", of(1));
  await linkedThreads("no linked threads", of(999));
});
