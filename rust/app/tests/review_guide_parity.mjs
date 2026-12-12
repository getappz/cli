// The review guide tools, refused before any forge or provider call.
// Writing a guide needs GitHub, which this suite never reaches.
//   node rust/app/tests/review_guide_parity.mjs <Rust binary> [node|rust]
import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import { outcome, paired, seedProject } from "./mcp_parity.mjs";

paired("pull request review guides", async ({ home, state, client }, seen) => {
  const cwd = NodePath.join(home, "github");
  await NodeFSP.mkdir(cwd);
  for (const args of [
    ["init", "-q"],
    ["remote", "add", "origin", "git@github.com:Acme/App.git"],
  ]) {
    NodeChildProcess.execFileSync("git", args, { cwd, windowsHide: true });
  }
  seedProject(state, cwd);

  const full = await client("full-access");
  const readOnly = await client("read-only");
  const listed = await full.tools();
  for (const name of ["write_pull_request_guides", "read_pull_request_guide"]) {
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
  const url = "https://github.com/acme/app/pull/3";
  const write = "write_pull_request_guides";
  // Node resolves a seeded project's repository identity in the background; wait for it.
  const known = async () =>
    !(
      await full.call(write, { pullRequests: [{ url }] })
    ).structuredContent.guides[0].detail.startsWith("No project");
  for (let attempt = 0; attempt < 100 && !(await known()); attempt++) {
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  await step("write while guides are off", write, { pullRequests: [{ url }] });
  await step("write for a repository with no project", write, {
    pullRequests: [{ url: "https://github.com/other/repo/pull/1" }],
  });
  await step("write nothing", write, { pullRequests: [] });
  await step("read only write", write, { pullRequests: [{ url }] }, readOnly);
  await step("read a repository with no project", "read_pull_request_guide", {
    url: "https://github.com/other/repo/pull/1",
  });
});
