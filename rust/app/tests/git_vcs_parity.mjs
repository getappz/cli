import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeHttp from "node:http";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const args = process.argv.slice(2);
const scenarios = [
  "vcs-init-refs",
  "vcs-status-review",
  "vcs-worktree",
  "git-stacked-commit",
  "git-stacked-push",
  "git-stacked-branch",
  "git-stacked-files",
  "git-stacked-generate",
  "git-stacked-pr",
];
if (args[0] === "--compare") {
  NodeAssert.default.ok(args[1], "pass the path to the Rust t3 binary");
  const selected = args.slice(2).length ? args.slice(2) : scenarios;
  for (const scenario of selected) {
    const script = NodeURL.fileURLToPath(import.meta.url);
    const run = (...extra) =>
      JSON.parse(
        NodeChildProcess.execFileSync(process.execPath, [script, ...extra, scenario], {
          encoding: "utf8",
          // Every step spawns Git, and the pull request scenario stacks several per request.
          timeout: scenario === "git-stacked-pr" ? 300_000 : 110_000,
          windowsHide: true,
        }),
      );
    NodeAssert.default.deepEqual(run("--native", args[1]), run(), scenario);
    console.log(`${scenario}: matched`);
  }
  process.exit(0);
}

const native = args[0] === "--native" ? NodePath.resolve(args.splice(0, 2)[1]) : null;
const [scenario] = args;
if (!scenarios.includes(scenario)) {
  console.error(`Unknown scenario: ${scenario}`);
  process.exit(2);
}

/** Answers the GitHub API calls both servers make while opening a pull request. */
async function fakeForge() {
  const repository = { full_name: "acme/widgets", name: "widgets", owner: { login: "acme" } };
  const pulls = [];
  const posted = [];
  const node = (pull) => ({
    number: pull.number,
    title: pull.title,
    url: `https://github.com/acme/widgets/pull/${pull.number}`,
    baseRefName: pull.base,
    headRefName: pull.head,
    headRefOid: "0".repeat(40),
    state: "OPEN",
    isDraft: false,
    mergedAt: null,
    closedAt: null,
    updatedAt: "2026-01-01T00:00:00Z",
    isCrossRepository: false,
    headRepository: { name: "widgets", nameWithOwner: "acme/widgets" },
    headRepositoryOwner: { login: "acme" },
  });
  const server = NodeHttp.createServer((request, response) => {
    let text = "";
    request.setEncoding("utf8").on("data", (data) => (text += data));
    request.on("end", () => {
      const reply = (body, status = 200) => {
        response.writeHead(status, { "content-type": "application/json" });
        response.end(JSON.stringify(body));
      };
      const { pathname } = new URL(request.url, "http://127.0.0.1");
      if (pathname === "/graphql") {
        const { query, variables } = JSON.parse(text);
        const matching = (head) => ({
          pullRequests: { nodes: pulls.filter((pull) => pull.head === head).map(node) },
        });
        const aliased = [
          ...query.matchAll(/(\w+)\s*:\s*repository\b[\s\S]*?headRefName:\s*\$(\w+)/g),
        ];
        return reply({
          data: aliased.length
            ? Object.fromEntries(aliased.map(([, key, head]) => [key, matching(variables[head])]))
            : { repository: matching(variables.head) },
        });
      }
      if (pathname === "/repos/acme/widgets") {
        return reply({
          ...repository,
          id: 1,
          default_branch: "main",
          private: false,
          html_url: "https://github.com/acme/widgets",
          clone_url: "https://github.com/acme/widgets.git",
          ssh_url: "git@github.com:acme/widgets.git",
        });
      }
      if (pathname === "/repos/acme/widgets/pulls" && request.method === "POST") {
        const body = JSON.parse(text);
        posted.push(body);
        pulls.push({ ...body, number: pulls.length + 1 });
        return reply({ number: pulls.length }, 201);
      }
      return reply({ message: `Not Found: ${pathname}` }, 404);
    });
  });
  server.listen(0, "127.0.0.1");
  await NodeEvents.once(server, "listening");
  return {
    url: `http://127.0.0.1:${server.address().port}`,
    posted,
    close: () => {
      server.closeAllConnections();
      server.close();
    },
  };
}

const original = NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const base = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-git-parity-"));
const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
await NodeEvents.once(reservation, "listening");
const { port } = reservation.address();
await new Promise((done) => reservation.close(done));
const origin = `http://127.0.0.1:${port}`;
const repoDir = NodePath.join(base, "repo");
const fallback = NodePath.join(base, "fallback.log");
let credential = "git-parity-fixture-credential-0000";
let child;
let socket;

try {
  await NodeFSP.mkdir(repoDir, { recursive: true });
  const forge = scenario === "git-stacked-pr" ? await fakeForge() : null;
  if (scenario === "git-stacked-generate" || forge) {
    // A stand-in for the Claude CLI; no provider is contacted.
    const reply = JSON.stringify({
      type: "result",
      subtype: "success",
      is_error: false,
      structured_output: {
        subject: "feat: Add the thing.",
        body: "- one\n",
        branch: "add-thing",
        ...(forge ? { title: "feat: add the thing", body: "## Summary\n- one\n" } : {}),
      },
    });
    // The native server runs only native executables, so the stand-in is compiled.
    const source = NodePath.join(base, "fake-claude.rs");
    await NodeFSP.writeFile(
      source,
      `fn main() { let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink()); println!("{}", r###"${reply}"###); }\n`,
    );
    const binaryPath = NodePath.join(base, "fake-claude.exe");
    NodeChildProcess.execFileSync("rustc", [source, "-o", binaryPath], { windowsHide: true });
    const settings = JSON.stringify({
      textGenerationModelSelection: { instanceId: "claudeAgent", model: "claude-haiku-5-5" },
      providerInstances: {
        codex: { driver: "codex", enabled: false, config: {} },
        claudeAgent: { driver: "claudeAgent", enabled: true, config: { binaryPath } },
      },
    });
    for (const state of ["dev", "userdata"]) {
      await NodeFSP.mkdir(NodePath.join(base, state), { recursive: true });
      await NodeFSP.writeFile(NodePath.join(base, state, "settings.json"), settings);
    }
  }
  const env = {
    ...process.env,
    CI: "1",
    NO_COLOR: "1",
    T3CODE_DEV_AUTH_TOKEN: credential,
    T3CODE_HOST_ID: "git-parity-host",
    T3CODE_TELEMETRY_ENABLED: "false",
    RUST_ANYTHING_FALLBACK_LOG: fallback,
    NODE_DISABLE_COMPILE_CACHE: "1",
  };
  for (const key of Object.keys(env)) {
    if (key.startsWith("T3CODE_RUST_")) delete env[key];
  }

  const preload = [];
  if (forge) {
    // GitHub's Git transport and API are both stood in locally; nothing leaves the machine.
    const posix = (path) => path.replaceAll("\\", "/");
    const ssh = NodePath.join(base, "fake-ssh.sh");
    await NodeFSP.writeFile(
      ssh,
      `for last; do :; done\ncmd=\${last%% *}\nexec git "\${cmd#git-}" '${posix(NodePath.join(base, "remote.git"))}'\n`,
    );
    const rewrite = NodePath.join(base, "fake-fetch.mjs");
    await NodeFSP.writeFile(
      rewrite,
      `const real = globalThis.fetch;
globalThis.fetch = (input, init) => {
  const url = new URL(input instanceof Request ? input.url : input);
  if (url.host !== "api.github.com") return real(input, init);
  return real(process.env.T3CODE_GITHUB_API_BASE_URL + url.pathname + url.search, init);
};
`,
    );
    preload.push("--import", NodeURL.pathToFileURL(rewrite).href);
    // A global `insteadOf` rule would send this remote to the real GitHub.
    const gitConfig = NodePath.join(base, "gitconfig");
    await NodeFSP.writeFile(
      gitConfig,
      "[user]\n\tname = Parity\n\temail = parity@example.invalid\n",
    );
    Object.assign(env, {
      GIT_CONFIG_GLOBAL: gitConfig,
      GIT_TERMINAL_PROMPT: "0",
      GH_TOKEN: "fake-forge-token",
      GH_REPO: "",
      GIT_SSH_COMMAND: `sh '${posix(ssh)}'`,
      GIT_SSH_VARIANT: "simple",
      T3CODE_GITHUB_API_BASE_URL: forge.url,
    });
  }

  const flags = [
    "serve",
    "--host",
    "127.0.0.1",
    "--port",
    String(port),
    "--base-dir",
    base,
    "--no-browser",
    "--dev-url",
    "http://127.0.0.1:1",
  ];
  child = NodeChildProcess.spawn(
    native ?? process.execPath,
    native ? flags : [...preload, original, ...flags],
    {
      env,
      cwd: NodeURL.fileURLToPath(new URL("../../../", import.meta.url)),
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    },
  );

  let stderr = "";
  child.stdout.setEncoding("utf8").on("data", (data) => {
    stderr = (stderr + data).slice(-3000);
  });
  child.stderr.setEncoding("utf8").on("data", (data) => {
    stderr = (stderr + data).slice(-3000);
  });

  const deadline = Date.now() + 70_000;
  while (true) {
    const response = await fetch(`${origin}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1_000),
    }).catch(() => null);
    await response?.body?.cancel();
    if (response?.ok) break;
    NodeAssert.default(
      child.exitCode === null && child.signalCode === null && Date.now() < deadline,
      stderr || `server did not start (code ${child.exitCode}, signal ${child.signalCode})`,
    );
    await NodeTimersPromises.setTimeout(100);
  }

  if (native) {
    const paired = NodeChildProcess.execFileSync(
      native,
      [
        "pair",
        "--scope",
        "orchestration:read",
        "--scope",
        "orchestration:operate",
        "--base-dir",
        base,
      ],
      { encoding: "utf8", env, windowsHide: true, timeout: 15_000 },
    );
    credential = /^Token: (.+)$/m.exec(paired)?.[1];
    NodeAssert.default.ok(credential, "missing pair token");
  }

  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.default.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();

  const ticketResponse = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.default.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  socket = new WebSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(ticket)}`,
  );
  await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5_000) });

  let request = 0;
  async function rpc(tag, payload, chunks = []) {
    const id = String(++request);
    const replies = NodeEvents.on(socket, "message", {
      signal: AbortSignal.timeout(forge ? 90_000 : 25_000),
    });
    socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    for await (const [event] of replies) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Exit" && frame.requestId === id) return frame.exit;
      if (frame._tag === "Chunk" && frame.requestId === id) {
        chunks.push(...frame.values);
        socket.send(JSON.stringify({ _tag: "Ack", requestId: id }));
      }
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    }
    throw new Error(`WebSocket closed before ${tag} replied`);
  }

  const init = await rpc("vcs.init", { cwd: repoDir });
  NodeAssert.default.equal(init._tag, "Success", JSON.stringify(init));

  const createdProj = await rpc("projects.mutate", {
    type: "project.create",
    commandId: "cmd-git-parity-create-1",
    projectId: "project-git-parity-1",
    title: "Git Parity Repo",
    workspaceRoot: repoDir,
  });
  NodeAssert.default.equal(createdProj._tag, "Success", JSON.stringify(createdProj));

  NodeChildProcess.execFileSync("git", ["config", "user.email", "test@example.com"], {
    cwd: repoDir,
    windowsHide: true,
  });
  NodeChildProcess.execFileSync("git", ["config", "user.name", "Test User"], {
    cwd: repoDir,
    windowsHide: true,
  });
  await NodeFSP.writeFile(NodePath.join(repoDir, "README.md"), "hello\n");
  NodeChildProcess.execFileSync("git", ["add", "README.md"], { cwd: repoDir, windowsHide: true });
  NodeChildProcess.execFileSync("git", ["commit", "-m", "initial commit"], {
    cwd: repoDir,
    windowsHide: true,
  });

  let output;
  if (scenario === "vcs-init-refs") {
    const created = await rpc("vcs.createRef", {
      cwd: repoDir,
      refName: "feature/test",
      switchRef: true,
    });
    NodeAssert.default.equal(created._tag, "Success", JSON.stringify(created));
    const git = (...args) =>
      NodeChildProcess.execFileSync("git", args, { cwd: repoDir, windowsHide: true });
    git("branch", "-f", "main");
    git("remote", "add", "origin", ".");
    git("update-ref", "refs/remotes/origin/main", "HEAD");
    git("symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main");
    const refs = await rpc("vcs.listRefs", { cwd: repoDir, refresh: true });
    NodeAssert.default.equal(refs._tag, "Success", JSON.stringify(refs));
    NodeAssert.default.deepEqual(
      refs.value.refs.slice(0, 2).map((ref) => [ref.name, ref.current, ref.isDefault]),
      [
        ["feature/test", true, false],
        ["main", false, true],
      ],
    );
    NodeAssert.default.ok(!refs.value.refs.some((ref) => ref.name === "origin/main"));
    const remote = await rpc("vcs.listRefs", {
      cwd: repoDir,
      refKind: "remote",
      includeMatchingRemoteRefs: true,
      limit: 1,
    });
    NodeAssert.default.equal(remote._tag, "Success", JSON.stringify(remote));
    NodeAssert.default.deepEqual(
      remote.value.refs.map((ref) => [ref.name, ref.remoteName, ref.isDefault]),
      [["origin/main", "origin", true]],
    );
    git("checkout", "--quiet", "main");
    const afterCheckout = await rpc("vcs.listRefs", { cwd: repoDir });
    NodeAssert.default.equal(afterCheckout._tag, "Success", JSON.stringify(afterCheckout));
    NodeAssert.default.equal(afterCheckout.value.refs.find((ref) => ref.current)?.name, "main");
    const current = refs.value.refs.find((r) => r.current);
    const switched = await rpc("vcs.switchRef", { cwd: repoDir, refName: current.name });
    NodeAssert.default.equal(switched._tag, "Success", JSON.stringify(switched));
    output = {
      createdRef: created.value.refName,
      isRepo: refs.value.isRepo,
      currentRef: current?.name,
      hasFeature: refs.value.refs.some((r) => r.name === "feature/test"),
      switchedRef: switched.value.refName,
    };
  } else if (scenario === "vcs-status-review") {
    await NodeFSP.writeFile(NodePath.join(repoDir, "README.md"), "hello\nworld\n");
    const status = await rpc("vcs.refreshStatus", { cwd: repoDir, localOnly: true });
    NodeAssert.default.equal(status._tag, "Success", JSON.stringify(status));
    const commits = await rpc("review.getBranchCommits", { cwd: repoDir, limit: 10 });
    NodeAssert.default.equal(commits._tag, "Success", JSON.stringify(commits));
    const preview = await rpc("review.getDiffPreview", { cwd: repoDir });
    NodeAssert.default.equal(preview._tag, "Success", JSON.stringify(preview));
    const contents = await rpc("review.getDiffFileContents", {
      cwd: repoDir,
      sourceKind: "working-tree",
      changeType: "change",
      baseRef: "HEAD",
      headRef: null,
      oldPath: "README.md",
      newPath: "README.md",
    });
    NodeAssert.default.equal(contents._tag, "Success", JSON.stringify(contents));
    output = {
      isRepo: status.value.isRepo,
      hasWorkingTreeChanges: status.value.hasWorkingTreeChanges,
      insertions: status.value.workingTree.insertions,
      commitSubject: commits.value.commits[0]?.subject,
      previewHasWorkingTree: preview.value.sources.some((s) => s.kind === "working-tree"),
      oldContents: contents.value.oldContents,
      newContents: contents.value.newContents,
    };
  } else if (scenario === "git-stacked-commit") {
    const git = (...args) =>
      NodeChildProcess.execFileSync("git", args, {
        cwd: repoDir,
        encoding: "utf8",
        windowsHide: true,
      });
    const run = async (extra) => {
      const events = [];
      const exit = await rpc(
        "git.runStackedAction",
        { actionId: "action-1", cwd: repoDir, action: "commit", ...extra },
        events,
      );
      return { exit: exit._tag, error: exit.cause?.[0]?.error, events };
    };
    await NodeFSP.writeFile(NodePath.join(repoDir, "README.md"), "hello\nworld\n");
    await NodeFSP.writeFile(NodePath.join(repoDir, "new.txt"), "new\n");
    const commitMessage = "feat: add world\n\nWith a body.";
    const created = await run({ commitMessage });
    NodeAssert.default.equal(created.exit, "Success", JSON.stringify(created));
    const empty = await run({ commitMessage });
    const moved = await run({ commitMessage, expectedBranch: "elsewhere" });
    NodeAssert.default.equal(moved.exit, "Failure", JSON.stringify(moved));
    const sha = git("rev-parse", "HEAD").trim();
    // Commit ids and each server's own temporary directory differ between the two runs.
    const stable = (value) =>
      JSON.parse(
        JSON.stringify(value)
          .replaceAll(JSON.stringify(repoDir).slice(1, -1), "<repo>")
          .replaceAll(sha, "<sha>")
          .replaceAll(sha.slice(0, 7), "<short>"),
      );
    output = stable({ created, empty, moved, log: git("log", "-1", "--format=%B") });
  } else if (scenario === "git-stacked-push") {
    const git = (...args) =>
      NodeChildProcess.execFileSync("git", args, {
        cwd: repoDir,
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
        windowsHide: true,
      });
    const run = async (action, extra = {}) => {
      const events = [];
      const exit = await rpc(
        "git.runStackedAction",
        { actionId: "action-1", cwd: repoDir, action, ...extra },
        events,
      );
      return { exit: exit._tag, error: exit.cause?.[0]?.error, events };
    };
    const change = (name) =>
      NodeFSP.writeFile(
        NodePath.join(repoDir, name),
        `${name}
`,
      );
    const commit = async (name) => {
      await change(name);
      git("add", name);
      git("commit", "-m", `add ${name}`);
    };
    const remoteDir = NodePath.join(base, "remote.git").replaceAll("\\", "/");
    const seen = {};
    git("branch", "-M", "main");
    git("init", "--bare", remoteDir);
    seen.noRemote = await run("push");
    git("remote", "add", "origin", remoteDir);
    seen.firstPublish = await run("push");
    seen.upToDate = await run("push");
    await commit("on-default.txt");
    seen.onDefault = await run("push");
    git("switch", "-c", "feature/x");
    await change("feature.txt");
    seen.commitPush = await run("commit_push", { commitMessage: "feat: feature" });
    seen.commitPushEmpty = await run("commit_push", { commitMessage: "feat: nothing" });
    await commit("remote-only.txt");
    git("push", "origin", "feature/x");
    git("reset", "--hard", "HEAD~1");
    await commit("diverged.txt");
    seen.rejected = await run("push");
    git("switch", "-c", "topic", "--track", "origin/main");
    await commit("topic.txt");
    seen.fromBase = await run("push");
    seen.moved = await run("push", { expectedBranch: "elsewhere" });
    git("switch", "--detach");
    seen.detached = await run("push");
    git("switch", "topic");
    git("remote", "set-url", "origin", `${remoteDir}-missing`);
    await commit("unreachable.txt");
    seen.unreachable = await run("push");
    git("remote", "set-url", "origin", remoteDir);
    seen.config = git("config", "--get-regexp", "^branch\\.");
    seen.remoteRefs = NodeChildProcess.execFileSync(
      "git",
      ["for-each-ref", "--format=%(refname) %(subject)"],
      { cwd: remoteDir, encoding: "utf8", windowsHide: true },
    );
    // Commit ids and each server's own temporary directory differ between the two runs.
    const forms = [base, base.replaceAll("\\", "/")].map((dir) => JSON.stringify(dir).slice(1, -1));
    let text = JSON.stringify(seen);
    for (const form of forms) text = text.replaceAll(form, "<base>");
    output = JSON.parse(
      text
        .replace(/[0-9a-f]{40}/g, "<sha>")
        .replace(/(Committed|Pushed) [0-9a-f]{7}/g, "$1 <short>")
        .replace(/\[([^\]" ]+) [0-9a-f]{7}\]/g, "[$1 <short>]"),
    );
  } else if (scenario === "git-stacked-branch") {
    const git = (...args) =>
      NodeChildProcess.execFileSync("git", args, {
        cwd: repoDir,
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
        windowsHide: true,
      });
    const run = async (action, extra = {}) => {
      const events = [];
      const exit = await rpc(
        "git.runStackedAction",
        { actionId: "action-1", cwd: repoDir, action, featureBranch: true, ...extra },
        events,
      );
      return { exit: exit._tag, error: exit.cause?.[0]?.error, events };
    };
    const change = (name) => NodeFSP.writeFile(NodePath.join(repoDir, name), `${name}\n`);
    const remoteDir = NodePath.join(base, "remote.git").replaceAll("\\", "/");
    const seen = {};
    git("branch", "-M", "main");
    git("init", "--bare", remoteDir);
    git("remote", "add", "origin", remoteDir);
    git("push", "-u", "origin", "main");
    seen.nothing = await run("commit", { commitMessage: "Add nothing" });
    seen.pushOnly = await run("push");
    await change("one.txt");
    seen.created = await run("commit", { commitMessage: "Ajouter l'été: Đà!\n\nBody." });
    git("switch", "main");
    await change("two.txt");
    seen.numbered = await run("commit_push", { commitMessage: "Ajouter l'été: Đà!" });
    await change("three.txt");
    seen.moved = await run("commit", { commitMessage: "x", expectedBranch: "elsewhere" });
    git("switch", "--detach");
    seen.detached = await run("commit_push", { commitMessage: "fix/from detached" });
    seen.config = git("config", "--get-regexp", "^branch\\.");
    seen.graph = git("log", "--all", "--format=%D %s", "--topo-order");
    const forms = [base, base.replaceAll("\\", "/")].map((dir) => JSON.stringify(dir).slice(1, -1));
    let text = JSON.stringify(seen);
    for (const form of forms) text = text.replaceAll(form, "<base>");
    output = JSON.parse(
      text
        .replace(/[0-9a-f]{40}/g, "<sha>")
        .replace(/(Committed|Pushed) [0-9a-f]{7}/g, "$1 <short>")
        .replace(/\[([^\]" ]+) [0-9a-f]{7}\]/g, "[$1 <short>]"),
    );
  } else if (scenario === "git-stacked-files") {
    const git = (...args) =>
      NodeChildProcess.execFileSync("git", args, {
        cwd: repoDir,
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
        windowsHide: true,
      });
    const run = async (filePaths, extra = {}) => {
      const events = [];
      const exit = await rpc(
        "git.runStackedAction",
        {
          actionId: "action-1",
          cwd: repoDir,
          action: "commit",
          commitMessage: "feat: chosen",
          filePaths,
          ...extra,
        },
        events,
      );
      // The native server does not name hooks yet; their output and timing are not compared.
      const compared = events.filter((event) => !event.kind.startsWith("hook_"));
      return { exit: exit._tag, error: exit.cause?.[0]?.error, events: compared };
    };
    const change = async (name, text = name) => {
      await NodeFSP.mkdir(NodePath.dirname(NodePath.join(repoDir, name)), { recursive: true });
      await NodeFSP.writeFile(NodePath.join(repoDir, name), `${text}\n`);
    };
    const state = () => ({
      status: git("status", "--porcelain=v1", "--untracked-files=all"),
      files: git("show", "--name-status", "--format=%s", "HEAD"),
    });
    const seen = {};
    git("branch", "-M", "main");
    for (const name of ["gone.txt", "kept.txt", "staged.txt"]) await change(name);
    git("add", "-A");
    git("commit", "-m", "base");

    await change("kept.txt", "edited");
    await change("staged.txt", "edited");
    git("add", "staged.txt");
    await change("dir/new [1].txt");
    await change("other.txt");
    git("rm", "--quiet", "gone.txt");
    seen.chosen = [await run(["kept.txt", "dir/new [1].txt", "gone.txt"]), state()];
    seen.unchanged = [await run(["kept.txt"]), state()];
    // Node words a failed Git command generically, so only the failing step is compared.
    const missing = await run(["absent.txt"]);
    seen.missing = [missing.exit, missing.error?.operation, state()];
    seen.featureNothing = [await run(["kept.txt"], { featureBranch: true }), state()];
    seen.feature = [await run(["other.txt"], { featureBranch: true }), state()];

    // A hook's own files join the commit; the index follows them unless they were staged already.
    await NodeFSP.writeFile(
      NodePath.join(repoDir, ".git", "hooks", "pre-commit"),
      "#!/bin/sh\necho hooked > hooked.txt\ngit add hooked.txt\n",
      { mode: 0o755 },
    );
    await change("kept.txt", "again");
    seen.hooked = [await run(["kept.txt"]), state()];
    await NodeFSP.rm(NodePath.join(repoDir, ".git", "hooks", "pre-commit"));

    git("stash", "push", "--include-untracked", "--quiet");
    git("switch", "--quiet", "-c", "side");
    await change("kept.txt", "side");
    git("commit", "-qam", "side");
    git("switch", "--quiet", "main");
    await change("kept.txt", "main");
    git("commit", "-qam", "main");
    try {
      git("merge", "side");
    } catch {}
    await change("another.txt");
    seen.merging = [await run(["another.txt"]), state()];

    const forms = [base, base.replaceAll("\\", "/")].map((dir) => JSON.stringify(dir).slice(1, -1));
    let text = JSON.stringify(seen);
    for (const form of forms) text = text.replaceAll(form, "<base>");
    output = JSON.parse(
      text
        .replace(/[0-9a-f]{40}/g, "<sha>")
        .replace(/(Committed|Pushed) [0-9a-f]{7}/g, "$1 <short>")
        .replace(/\[([^\]" ]+) [0-9a-f]{7,}\]/g, "[$1 <short>]"),
    );
  } else if (scenario === "git-stacked-generate") {
    const git = (...args) =>
      NodeChildProcess.execFileSync("git", args, {
        cwd: repoDir,
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
        windowsHide: true,
      });
    const run = async (extra = {}) => {
      const events = [];
      const exit = await rpc(
        "git.runStackedAction",
        { actionId: "action-1", cwd: repoDir, action: "commit", ...extra },
        events,
      );
      return { exit: exit._tag, events };
    };
    const change = (name) => NodeFSP.writeFile(NodePath.join(repoDir, name), `${name}\n`);
    const seen = {};
    git("branch", "-M", "main");
    seen.nothing = await run();
    await change("one.txt");
    seen.generated = [await run(), git("log", "-1", "--format=%B")];
    await change("two.txt");
    await change("three.txt");
    seen.chosen = [await run({ filePaths: ["two.txt"] }), git("status", "--porcelain=v1")];
    seen.feature = [await run({ featureBranch: true }), git("log", "-1", "--format=%D %B")];
    const forms = [base, base.replaceAll("\\", "/")].map((dir) => JSON.stringify(dir).slice(1, -1));
    let text = JSON.stringify(seen);
    for (const form of forms) text = text.replaceAll(form, "<base>");
    output = JSON.parse(
      text
        .replace(/[0-9a-f]{40}/g, "<sha>")
        .replace(/(Committed|Pushed) [0-9a-f]{7}/g, "$1 <short>")
        .replace(/\[([^\]" ]+) [0-9a-f]{7,}\]/g, "[$1 <short>]"),
    );
  } else if (scenario === "git-stacked-pr") {
    const git = (...args) =>
      NodeChildProcess.execFileSync("git", args, {
        cwd: repoDir,
        env,
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
        windowsHide: true,
      });
    const run = async (action, extra = {}) => {
      const events = [];
      const exit = await rpc(
        "git.runStackedAction",
        { actionId: "action-1", cwd: repoDir, action, ...extra },
        events,
      );
      return { exit: exit._tag, events };
    };
    const change = (name) => NodeFSP.writeFile(NodePath.join(repoDir, name), `${name}\n`);
    const commit = async (name) => {
      await change(name);
      git("add", name);
      git("commit", "-m", `add ${name}`);
    };
    const seen = {};
    git("branch", "-M", "main");
    git("init", "--bare", "-b", "main", NodePath.join(base, "remote.git"));
    git("remote", "add", "origin", "git@github.com:acme/widgets.git");
    await NodeFSP.mkdir(NodePath.join(repoDir, ".github"));
    await change(".github/pull_request_template.md");
    git("add", ".github");
    git("commit", "-m", "add template");
    git("push", "-u", "origin", "main");
    seen.onBase = await run("create_pr");
    git("switch", "-c", "feature/x");
    await change("one.txt");
    seen.created = await run("commit_push_pr", { commitMessage: "feat: one" });
    seen.existing = await run("create_pr");
    git("switch", "-c", "feature/y");
    await commit("two.txt");
    seen.pushedFirst = await run("create_pr");
    git("switch", "--detach");
    seen.detached = await run("create_pr");
    seen.posted = forge.posted;
    output = JSON.parse(
      JSON.stringify(seen)
        .replace(/[0-9a-f]{40}/g, "<sha>")
        .replace(/(Committed|Pushed) [0-9a-f]{7}/g, "$1 <short>"),
    );
    forge.close();
  } else if (scenario === "vcs-worktree") {
    const wt = await rpc("vcs.createWorktree", {
      cwd: repoDir,
      refName: "HEAD",
      newRefName: "wt-branch",
      path: null,
    });
    NodeAssert.default.equal(wt._tag, "Success", JSON.stringify(wt));
    NodeAssert.default.ok(wt.value.worktree.path);
    const removed = await rpc("vcs.removeWorktree", {
      cwd: repoDir,
      path: wt.value.worktree.path,
      force: true,
    });
    NodeAssert.default.equal(removed._tag, "Success", JSON.stringify(removed));
    output = {
      refName: wt.value.worktree.refName,
      removed: true,
    };
  }

  if (native) {
    const log = await NodeFSP.readFile(fallback, "utf8").catch((error) => {
      if (error.code !== "ENOENT") throw error;
      return "";
    });
    NodeAssert.default.equal(log, "", `Rust fell back to Node: ${log}`);
  }

  console.log(JSON.stringify(output));
} finally {
  socket?.close();
  if (child && child.exitCode === null && child.signalCode === null) {
    const exited = NodeEvents.once(child, "exit");
    child.kill();
    await exited;
  }
  await NodeFSP.rm(base, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
