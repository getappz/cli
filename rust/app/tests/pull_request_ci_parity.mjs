// Forge tools, refused before any forge call (the server can find a local `gh` login).
// A Node MCP client cannot be bound to a thread, so those cases are Rust only.
//   node rust/app/tests/pull_request_ci_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import { outcome, paired, seedProject, seedThread } from "./mcp_parity.mjs";

const noBranchPullRequest =
  "This thread's branch has no known PR. Pass number, or open one with pull_request_create.";

paired("pull request forge tools", async ({ native, home, state, client }, seen) => {
  const checkout = async (name, remote) => {
    const cwd = NodePath.join(home, name);
    await NodeFSP.mkdir(cwd);
    for (const args of [
      ["init", "-q"],
      ["remote", "add", "origin", remote],
    ]) {
      NodeChildProcess.execFileSync("git", args, { cwd, windowsHide: true });
    }
    return cwd;
  };
  seedProject(state, await checkout("github", "git@github.com:Acme/App.git"));
  seedProject(state, await checkout("gitlab", "git@gitlab.com:g/p.git"), "gitlab-project");

  const full = await client("full-access");
  const readOnly = await client("read-only");
  const listed = await full.tools();
  const forgeTools = ["ci_logs", "ci_rerun", "pull_request_list", "pull_request_read"];
  const writeTools = [
    "pull_request_respond",
    "pull_request_update",
    "pull_request_review",
    "pull_request_merge",
  ];
  for (const name of [...forgeTools, ...writeTools]) {
    const tool = listed.find((entry) => entry.name === name);
    seen["listed " + name] = tool
      ? {
          description: tool.description,
          properties: Object.keys(tool.inputSchema.properties).sort(),
          required: [...(tool.inputSchema.required ?? [])].sort(),
        }
      : null;
  }

  const step = async (label, tool, args, who = full) => {
    seen[label] = outcome(await who.call(tool, args));
  };
  await step("logs without a thread", "ci_logs", {});
  await step("rerun without a thread", "ci_rerun", { number: 1 });
  await step("read only rerun", "ci_rerun", { number: 1 }, readOnly);
  await step("zero lines", "ci_logs", { tailLines: 0 });
  await step("too many lines", "ci_logs", { tailLines: 2001 });
  await step("zero number", "ci_logs", { number: 0 });
  await step("list without a thread", "pull_request_list", {});
  await step("respond with nothing", "pull_request_respond", {});
  await step("update nothing", "pull_request_update", {});
  await step("update without a thread", "pull_request_update", { body: "" });
  await step("read only update", "pull_request_update", { title: "x" }, readOnly);
  await step("update bad state", "pull_request_update", { state: "merged" });
  await step("update no labels", "pull_request_update", { addLabels: [] });
  const sha = "0123456789abcdef0123456789abcdef01234567";
  await step("approve without a head", "pull_request_review", { verdict: "approve" });
  await step("review without a verdict", "pull_request_review", { body: "x" });
  await step("review without a thread", "pull_request_review", { verdict: "comment" });
  await step("read only review", "pull_request_review", { verdict: "comment" }, readOnly);
  await step("review bad line", "pull_request_review", {
    verdict: "comment",
    comments: [{ path: "a", line: 0, body: "b" }],
  });
  await step("merge without a head", "pull_request_merge", {});
  await step("merge without a thread", "pull_request_merge", { expectedHeadSha: sha });
  await step("read only merge", "pull_request_merge", { expectedHeadSha: sha }, readOnly);
  await step("merge bad method", "pull_request_merge", { expectedHeadSha: sha, method: "force" });
  await step("resolve without a thread id", "pull_request_respond", { body: "x", resolved: true });
  await step("respond without a thread", "pull_request_respond", { body: "x" });
  await step("read only respond", "pull_request_respond", { body: "x" }, readOnly);
  await step("respond with a blank body", "pull_request_respond", { body: " " });
  await step("read without a thread", "pull_request_read", {});
  await step("read bad section", "pull_request_read", { include: ["reviews"] });
  await step("read foreign cursor", "pull_request_read", { cursor: "nope" });
  await step("list read only without a thread", "pull_request_list", {}, readOnly);
  await step("list bad state", "pull_request_list", { state: "draft" });
  await step("list bad involvement", "pull_request_list", { involvement: "mine" });
  await step("list zero limit", "pull_request_list", { limit: 0 });
  await step("list long query", "pull_request_list", { query: "a".repeat(201) });

  if (!native) return;

  seedThread(state, "bare", { branch: "feature" });
  seedThread(state, "elsewhere", {
    branch: "feature",
    pullRequests: [
      {
        host: "github.com",
        repository: "acme/app",
        number: 1,
        url: "https://github.com/acme/app/pull/1",
        source: "created",
        snapshot: { headBranch: "another" },
        stack: null,
      },
    ],
  });
  seedThread(state, "gitlab", {
    projectId: "gitlab-project",
    branchPullRequest: {
      repository: "g/p",
      number: 2,
      url: "https://gitlab.com/g/p/-/merge_requests/2",
    },
  });
  seedThread(state, "orphan", { projectId: "gone" });

  const from = async (thread, args = {}) =>
    outcome(await (await client("full-access", thread)).call("ci_logs", args)).text;
  NodeAssert.equal(await from("bare"), noBranchPullRequest);
  NodeAssert.equal(await from("elsewhere"), noBranchPullRequest);
  NodeAssert.equal(
    await from("orphan", { repository: "acme/app", number: 1 }),
    "No project in this environment is a checkout of acme/app, so its pull requests cannot be read here. Add one with t3_project_create.",
  );
  NodeAssert.equal(await from("gitlab"), "This server reaches pull requests only on GitHub.");
  const gitlab = await client("full-access", "gitlab");
  NodeAssert.equal(
    outcome(await gitlab.call("pull_request_list", {})).text,
    "This server lists pull requests only on GitHub.",
  );
});
