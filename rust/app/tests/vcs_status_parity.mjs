// Paired Node/Rust cases for subscribeVcsStatus, subscribeVcsBranch and vcs.refreshStatus over a
// disposable repository with a local bare remote. No provider runs. It compiles stand-ins for
// `gt`, `glab` and `az`, so it needs `rustc`, and answers for Bitbucket's API itself.
//
//   node rust/app/tests/vcs_status_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeHttp from "node:http";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTest from "node:test";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";
import * as NodeUtil from "node:util";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node rust/app/tests/vcs_status_parity.mjs <Rust binary> [node|rust]");
// T3_NODE_SOURCE points at a checkout with installed packages when this one has none.
const root =
  process.env.T3_NODE_SOURCE ?? NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const scopes = ["orchestration:read", "orchestration:operate"];
const devCredential = "vcs-status-parity-disposable-credential";
// Both servers see the same folders at the same paths, built afresh for each.
const workspace = NodePath.join(
  await NodeFSP.realpath(NodeOS.tmpdir()),
  "t3-vcs-parity-" + process.pid,
);
const project = NodePath.join(workspace, "project");
// Opt-in live read: T3_LIVE_PR=owner/repo:branch with GH_TOKEN, a branch a pull request came from.
const [liveRepository, liveBranch] = process.env.T3_LIVE_PR?.split(":") ?? [];
const liveToken = liveRepository ? process.env.GH_TOKEN : undefined;
const plain = NodePath.join(workspace, "plain");

// Forgejo and Gitea sign-ins for reserved hosts: fj's key file, and a stand-in for `gt`.
const signIns = NodePath.join(workspace, "sign-ins");
const gtSource = `
fn main() {
    let args = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    match args.as_str() {
        "version" => println!("gt version 2.0.0"),
        "auth status --json host,user,active" => println!(
            r#"[{{"host":"https://gt.invalid/forge","user":"a","active":true}},{{"host":"https://gtssh.invalid","user":"a","active":true}}]"#
        ),
        "config get ssh_host --host https://gtssh.invalid" => println!("gtalias.invalid"),
        "config get ssh_host --host https://gt.invalid/forge" => println!(),
        _ => std::process::exit(1),
    }
}
`;
const fjKeys = {
  hosts: {
    "fj.invalid": { type: "Application", token: "fixture" },
    "fj.invalid:3000": { type: "Application", token: "fixture" },
  },
  aliases: { "fjalias.invalid": "fj.invalid" },
};
// A remote, and the server its sign-in names.
const signedInRemotes = [
  ["https://fj.invalid/group/project.git", "https://fj.invalid"],
  ["http://fj.invalid:3000/group/project.git", "http://fj.invalid:3000"],
  ["git@fjalias.invalid:group/project.git", "https://fj.invalid"],
  ["https://gt.invalid/forge/group/project.git", "https://gt.invalid/forge"],
  ["ssh://git@gtalias.invalid/group/project.git", "https://gtssh.invalid"],
];

async function buildGt() {
  await NodeFSP.mkdir(signIns);
  const code = NodePath.join(signIns, "gt.rs");
  await NodeFSP.writeFile(code, gtSource);
  const built = NodePath.join(signIns, NodePath.delimiter === ";" ? "gt.exe" : "gt");
  NodeChildProcess.execFileSync("rustc", ["--edition", "2021", "-o", built, code], {
    stdio: "inherit",
    windowsHide: true,
  });
}

/** Stores the fj sign-ins everywhere fj may keep them under a fixture home. */
async function writeFjKeys(home) {
  for (const directory of [
    "AppData/Roaming/forgejo-cli/forgejo-cli/data",
    "Library/Application Support/forgejo-cli.forgejo-cli",
    ".local/share/forgejo-cli",
  ]) {
    await NodeFSP.mkdir(NodePath.join(home, directory), { recursive: true });
    await NodeFSP.writeFile(NodePath.join(home, directory, "keys.json"), JSON.stringify(fjKeys));
  }
}

function git(cwd, ...args) {
  NodeChildProcess.execFileSync(
    "git",
    ["-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", ...args],
    { cwd, stdio: "ignore", windowsHide: true },
  );
}

async function seed() {
  await NodeFSP.rm(workspace, { recursive: true, force: true, maxRetries: 4 });
  await NodeFSP.mkdir(project, { recursive: true });
  await NodeFSP.mkdir(plain);
  await buildGt();
  git(workspace, "init", "-q", "--bare", "-b", "main", "origin.git");
  git(project, "init", "-q", "-b", "main");
  git(project, "config", "core.autocrlf", "false");
  await NodeFSP.writeFile(NodePath.join(project, "a.txt"), "one\n");
  git(project, "add", "-A");
  git(project, "commit", "-qm", "first");
  git(project, "remote", "add", "origin", NodePath.join(workspace, "origin.git"));
  git(project, "push", "-qu", "origin", "main");
}

// `glab` and `az` stand-ins: each logs its arguments and prints the answer the case wrote.
const fakes = NodePath.join(workspace, "fakes");
const fakeSource = `
use std::io::Write;
fn main() {
    let exe = std::env::current_exe().unwrap();
    let name = exe.file_stem().unwrap().to_string_lossy().into_owned();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let log = exe.with_file_name(format!("{name}.log"));
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(log).unwrap();
    writeln!(log, "{}", args.join("\\t")).unwrap();
    let kind = match args.first().map(String::as_str) {
        Some("api") => "api",
        Some("mr") | Some("repos") if args.iter().any(|arg| arg == "list") => "list",
        _ => std::process::exit(1),
    };
    match std::fs::read(exe.with_file_name(format!("{name}.{kind}.json"))) {
        Ok(answer) => std::io::stdout().write_all(&answer).unwrap(),
        Err(_) => std::process::exit(1),
    }
}
`;

async function buildFakes() {
  await NodeFSP.mkdir(fakes, { recursive: true });
  const code = NodePath.join(fakes, "fake.rs");
  await NodeFSP.writeFile(code, fakeSource);
  const suffix = NodePath.delimiter === ";" ? ".exe" : "";
  const built = NodePath.join(fakes, "glab" + suffix);
  NodeChildProcess.execFileSync("rustc", ["--edition", "2021", "-o", built, code], {
    stdio: "inherit",
    windowsHide: true,
  });
  await NodeFSP.copyFile(built, NodePath.join(fakes, "az" + suffix));
}

/** The environment's PATH with the fakes first and no real `az` batch file left on it. */
async function fakePath(path) {
  const kept = [];
  for (const directory of path.split(NodePath.delimiter)) {
    const real = await NodeFSP.access(NodePath.join(directory, "az.cmd")).then(
      () => true,
      () => false,
    );
    if (!real) kept.push(directory);
  }
  return [fakes, ...kept].join(NodePath.delimiter);
}

// A stand-in for Bitbucket's API: one branch's own merged pull request, and a fork's newer one.
const bitbucketAsked = [];
const bitbucketPull = (id, repository) => ({
  id,
  title: "request " + id,
  state: id === 11 ? "MERGED" : "OPEN",
  updated_on: `2026-02-${id}T10:00:00.123456+00:00`,
  links: { html: { href: "https://bitbucket.org/ws/app/pull-requests/" + id } },
  source: {
    branch: { name: "on-bitbucket" },
    commit: { hash: "0123456789ab" },
    repository: { full_name: repository },
  },
  destination: { branch: { name: "main" }, repository: { full_name: "ws/app" } },
});
const bitbucket = NodeHttp.createServer((request, response) => {
  const url = new URL(request.url, "http://stand-in");
  if (!url.pathname.endsWith("/pullrequests")) return void response.writeHead(404).end();
  bitbucketAsked.push({
    path: url.pathname,
    query: [...url.searchParams].map((pair) => pair.join("=")).sort(),
    authorization: request.headers.authorization,
  });
  response.writeHead(200, { "content-type": "application/json" });
  response.end(
    JSON.stringify({ values: [bitbucketPull(12, "them/app"), bitbucketPull(11, "ws/app")] }),
  );
}).listen(0, "127.0.0.1");
await NodeEvents.once(bitbucket, "listening");
NodeTest.after(() => {
  bitbucket.closeAllConnections();
  bitbucket.close();
});

/** `pr` for a branch on GitLab, from a GitLab fork, on Azure DevOps and on Bitbucket. */
async function forgeScenario(client) {
  const answers = [];
  const answer = (name, value) =>
    NodeFSP.writeFile(NodePath.join(fakes, name + ".json"), JSON.stringify(value));
  // Nothing leaves the machine: every fetch is refused at once.
  git(project, "config", "http.proxy", "http://127.0.0.1:1");
  git(project, "config", "credential.helper", "");
  const check = async (step, branch, remote, url) => {
    if (remote === "origin") git(project, "remote", "set-url", "origin", url);
    else git(project, "remote", "add", remote, url);
    git(project, "switch", "-qc", branch, "main");
    git(project, "commit", "-qm", step, "--allow-empty");
    // As if pushed: a branch no remote has is never looked up.
    git(project, "update-ref", `refs/remotes/${remote}/${branch}`, "HEAD");
    git(project, "branch", "-q", `--set-upstream-to=${remote}/${branch}`);
    // Node keeps a folder's forge for five seconds.
    await NodeTimersPromises.setTimeout(5_500);
    const exit = await client.call("vcs.refreshStatus", { cwd: project });
    NodeAssert.equal(exit._tag, "Success", step + ": " + JSON.stringify(exit));
    NodeAssert.ok(exit.value.pr, step + " found no pull request: " + JSON.stringify(exit.value));
    answers.push({ step, pr: exit.value.pr });
  };
  const merge = (number, branch, state, more = {}) => ({
    iid: number,
    title: "request " + number,
    web_url: "https://gitlab.com/group/sub/project/-/merge_requests/" + number,
    source_branch: branch,
    target_branch: "main",
    state,
    updated_at: "2026-02-0" + number + "T10:00:00.123Z",
    source_project_id: 1,
    target_project_id: 1,
    ...more,
  });

  await answer("glab.list", [
    merge(3, "on-gitlab", "merged"),
    merge(2, "on-gitlab", "opened", { draft: true }),
  ]);
  await check("gitlab", "on-gitlab", "origin", "https://gitlab.com/group/sub/project.git");

  await answer("glab.api", { path_with_namespace: "me/project" });
  await answer("glab.list", [
    merge(4, "from-fork", "opened", { source_project_id: 2 }),
    merge(5, "from-fork", "opened"),
  ]);
  await check("gitlab fork", "from-fork", "fork", "https://gitlab.com/me/project.git");
  git(project, "remote", "remove", "fork");

  await answer("az.list", [
    {
      pullRequestId: 9,
      title: "request 9",
      status: "active",
      sourceRefName: "refs/heads/on/azure",
      targetRefName: "refs/heads/main",
      creationDate: "2026-02-09T10:00:00.1234567+00:00",
      forkSource: null,
      repository: { name: "app", project: { name: "proj" } },
      url: "https://dev.azure.com/org/_apis/git/repositories/r/pullRequests/9",
    },
  ]);
  await check("azure", "on/azure", "origin", "https://org@dev.azure.com/org/proj/_git/app");

  bitbucketAsked.length = 0;
  await check("bitbucket", "on-bitbucket", "origin", "https://bitbucket.org/ws/app.git");
  answers.push({
    step: "bitbucket calls",
    asked: [...new Set(bitbucketAsked.map((call) => JSON.stringify(call)))].sort(),
  });

  // What each server asked, without order or repeats.
  for (const name of ["glab", "az"]) {
    const log = await NodeFSP.readFile(NodePath.join(fakes, name + ".log"), "utf8");
    const asked = log
      .split("\n")
      .filter((line) => /^(mr\tlist|repos\tpr\tlist|api\tprojects)/.test(line))
      .map((line) => line.split("\t").sort().join(" "));
    answers.push({ step: name + " calls", asked: [...new Set(asked)].sort() });
    await NodeFSP.rm(NodePath.join(fakes, name + ".log"));
  }
  return answers;
}

async function withServer(native, run, granted = scopes, faked = false) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-vcs-"));
  await writeFjKeys(home);
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([key]) =>
      /^(PATH|SYSTEMROOT|WINDIR|SYSTEMDRIVE|COMSPEC|PATHEXT|TEMP|TMP|TMPDIR)$/i.test(key),
    ),
  );
  const pathName = Object.keys(env).find((name) => name.toUpperCase() === "PATH");
  env[pathName] = signIns + NodePath.delimiter + env[pathName];
  Object.assign(env, {
    HOME: home,
    USERPROFILE: home,
    T3CODE_HOME: home,
    T3CODE_TELEMETRY_ENABLED: "false",
    T3CODE_DEV_AUTH_TOKEN: devCredential,
    RUST_ANYTHING_FALLBACK_LOG: NodePath.join(home, "fallback.log"),
    CI: "1",
    // A GitHub Enterprise sign-in for one reserved host, so neither server can reach it.
    GH_HOST: "ghe.invalid",
    GH_ENTERPRISE_TOKEN: "parity-enterprise-token",
    ...(liveToken ? { GH_TOKEN: liveToken } : {}),
  });
  if (faked) {
    const key = Object.keys(env).find((name) => name.toUpperCase() === "PATH");
    env[key] = await fakePath(env[key]);
    env.T3CODE_BITBUCKET_API_BASE_URL = `http://127.0.0.1:${bitbucket.address().port}/2.0`;
    env.T3CODE_BITBUCKET_ACCESS_TOKEN = "stand-in-access-token";
  }
  const argv = ["serve", "--host", "127.0.0.1", "--port", String(port), "--base-dir", home];
  argv.push("--no-browser", "--dev-url", "http://127.0.0.1:1");
  const child = NodeChildProcess.spawn(
    native ?? process.execPath,
    native ? argv : [source, ...argv],
    { cwd: root, env, stdio: ["ignore", "pipe", "pipe"], windowsHide: true },
  );
  const closed = NodeEvents.once(child, "close");
  void closed.catch(() => {});
  let output = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8").on("data", (chunk) => {
      output = (output + chunk).slice(-4096);
    });
  }
  const request = (path, options) =>
    fetch(origin + path, { signal: AbortSignal.timeout(10_000), ...options });
  try {
    const deadline = Date.now() + 300_000;
    for (;;) {
      await Promise.race([
        NodeTimersPromises.setTimeout(100),
        closed.then(([code, signal]) => {
          throw new Error(`Fixture server exited (${code ?? signal})\n${output}`);
        }),
      ]);
      try {
        const response = await request("/.well-known/t3/environment", {
          signal: AbortSignal.timeout(1000),
        });
        await response.body?.cancel();
        if (response.ok) break;
        throw new Error("Readiness response: " + response.status);
      } catch (error) {
        if (Date.now() >= deadline) {
          throw new Error("Fixture server did not start\n" + output, { cause: error });
        }
      }
    }
    const browser = await request("/api/auth/browser-session", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        credential: native
          ? NodeChildProcess.execFileSync(
              native,
              ["pair", "--base-dir", home, ...granted.flatMap((scope) => ["--scope", scope])],
              { cwd: root, env, encoding: "utf8", timeout: 30_000, windowsHide: true },
            )
              .match(/^Token: (.+)$/m)[1]
              .trim()
          : devCredential,
      }),
    });
    NodeAssert.equal(browser.status, 200, await browser.text());
    await run({
      state: NodePath.join(home, "userdata"),
      origin,
      request,
      cookie: browser.headers.getSetCookie()[0].split(";", 1)[0],
    });
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await closed.catch(() => {});
    await NodeFSP.rm(home, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
  }
}

async function session({ origin, request, cookie }) {
  const ticketResponse = await request("/api/auth/websocket-ticket/rpc", {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  const socket = new WebSocket(
    origin.replace("http:", "ws:") +
      "/ws?orchestrationProtocol=2&wsTicket=" +
      encodeURIComponent(ticket),
  );
  await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(10_000) });
  const listeners = new Map();
  socket.addEventListener("message", (event) => {
    const frame = JSON.parse(event.data);
    if (frame._tag === "Ping") return socket.send(JSON.stringify({ _tag: "Pong" }));
    if (frame._tag === "Chunk") {
      socket.send(JSON.stringify({ _tag: "Ack", requestId: frame.requestId }));
    }
    listeners.get(frame.requestId)?.(frame);
  });
  let next = 0;
  const send = (tag, payload, listener) => {
    const id = String(++next);
    listeners.set(id, listener);
    socket.send(JSON.stringify({ _tag: "Request", id, tag, headers: [], payload }));
  };
  return {
    close: () => socket.close(),
    call: (tag, payload) =>
      new Promise((resolve, reject) => {
        send(tag, payload, (frame) => frame._tag === "Exit" && resolve(frame.exit));
        void NodeTimersPromises.setTimeout(30_000, undefined, { ref: false }).then(() =>
          reject(new Error(tag + " did not answer")),
        );
      }),
    /** Every value the stream has sent, and the exit if it ended. */
    stream: (tag, payload) => {
      const seen = { values: [], exit: null };
      send(tag, payload, (frame) => {
        if (frame._tag === "Chunk") seen.values.push(...frame.values);
        else seen.exit = frame.exit;
      });
      return seen;
    },
  };
}

/** Waits until `done` holds and the stream has been quiet for a moment. */
async function settled(stream, done, label, timeout = 45_000) {
  const deadline = Date.now() + timeout;
  let count = -1;
  let since = Date.now();
  for (;;) {
    if (stream.values.length !== count) {
      count = stream.values.length;
      since = Date.now();
    }
    if (done() && Date.now() - since > 2_500) return;
    NodeAssert.ok(
      Date.now() < deadline,
      label + " never settled: " + JSON.stringify({ values: stream.values, exit: stream.exit }),
    );
    await NodeTimersPromises.setTimeout(100);
  }
}

// Fields Node adds that Rust does not report yet.
const extra = ["refsRevision", "refsDigest"];

function tidy(half) {
  if (half === null) return null;
  const kept = Object.fromEntries(Object.entries(half).filter(([key]) => !extra.includes(key)));
  if (kept.workingTree) {
    const { rootPath, files, ...totals } = kept.workingTree;
    kept.workingTree = {
      ...totals,
      ...(rootPath ? { rootPath: NodePath.resolve(rootPath) } : {}),
      files: [...files].sort((a, b) => a.path.localeCompare(b.path)),
    };
  }
  return kept;
}

/** What a client holds after the events so far. */
function held(stream) {
  let local = null;
  let remote = null;
  for (const event of stream.values) {
    if (event._tag !== "remoteUpdated") local = event.local;
    if (event._tag !== "localUpdated") remote = event.remote;
  }
  return { local: tidy(local), remote: tidy(remote) };
}

async function scenario(client) {
  const answers = [];
  const branch = client.stream("subscribeVcsBranch", { cwd: project });
  // Alone first: Node shares remote updates with this stream once another asks for them.
  const localOnly = client.stream("subscribeVcsStatus", { cwd: project, includeRemote: false });
  await settled(localOnly, () => localOnly.values.length > 0, "local only");
  const alone = { events: localOnly.values.map((event) => event._tag), held: held(localOnly) };
  const status = client.stream("subscribeVcsStatus", { cwd: project });
  const outside = client.stream("subscribeVcsStatus", { cwd: plain });
  const outsideBranch = client.stream("subscribeVcsBranch", { cwd: plain });

  const record = async (step, done, timeout) => {
    await settled(status, () => done() && branch.values.length > 0, step, timeout);
    answers.push({ step, status: held(status), branch: branch.values.at(-1) });
  };

  await record("open", () => held(status).remote !== null);

  // Someone else pushes. Only the background fetch can see it, after its 30 second interval.
  const refsRevision = () =>
    status.values.findLast((event) => event._tag === "remoteUpdated" && event.remote)?.remote
      .refsRevision ?? -1;
  const revisionBefore = refsRevision();
  // Node only keeps polling a folder a client says it is looking at.
  const active = await client.call("server.reportClientActivity", {
    clientId: "vcs-parity",
    clientKind: "desktop-renderer",
    visible: true,
    focused: true,
    recentlyInteracted: true,
    scopes: [{ type: "vcs-status", cwd: project }],
    observedAt: new Date().toISOString(),
    ttlMs: 60_000,
  });
  NodeAssert.equal(active._tag, "Success", JSON.stringify(active));
  const other = NodePath.join(workspace, "other");
  git(workspace, "clone", "-q", "origin.git", other);
  git(other, "commit", "-qm", "theirs", "--allow-empty");
  git(other, "push", "-q", "origin", "main");
  await record("background fetch", () => held(status).remote?.behindCount === 1, 90_000);
  answers.push({ step: "refs revision", moved: refsRevision() > revisionBefore });
  git(project, "merge", "-q", "--ff-only", "origin/main");
  await record("caught up", () => held(status).remote?.behindCount === 0);
  await settled(outside, () => outside.values.length > 0, "outside status");
  await settled(outsideBranch, () => outsideBranch.values.length > 0, "outside branch");
  answers.push({
    step: "variants",
    snapshot: status.values[0]._tag,
    localOnly: alone,
    outside: held(outside),
    outsideBranch: outsideBranch.values,
  });

  await NodeFSP.writeFile(NodePath.join(project, "a.txt"), "one\ntwo\n");
  await client.call("vcs.refreshStatus", { cwd: project });
  await record("edit and refresh", () => held(status).local?.hasWorkingTreeChanges === true);

  const created = await client.call("vcs.createRef", {
    cwd: project,
    refName: "feature",
    switchRef: true,
  });
  NodeAssert.equal(created._tag, "Success", JSON.stringify(created));
  await record(
    "switch through the server",
    () => held(status).local?.refName === "feature" && held(status).remote !== null,
  );

  git(project, "commit", "-qam", "second");
  await record("commit outside the server", () => held(status).remote?.aheadCount === 1);

  git(project, "switch", "-q", "main");
  await record(
    "switch outside the server",
    () => held(status).local?.refName === "main" && held(status).remote !== null,
  );

  // Committed, staged, modified and untracked lines since the branch left main.
  git(project, "switch", "-q", "feature");
  await NodeFSP.writeFile(NodePath.join(project, "a.txt"), "one\nthree\nfour\n");
  await NodeFSP.writeFile(NodePath.join(project, "new.txt"), "a\nb\n");
  await client.call("vcs.refreshStatus", { cwd: project });
  await record("branch totals", () => held(status).local?.branchChanges?.insertions === 4);
  // A stream that does not fetch gets the totals another stream asked for.
  const late = client.stream("subscribeVcsStatus", { cwd: project, includeRemote: false });
  for (const [step, stream] of [
    ["shared totals", localOnly],
    ["shared totals on open", late],
  ]) {
    await settled(stream, () => held(stream).local?.branchChanges?.insertions === 4, step);
    answers.push({ step, local: held(stream).local });
  }

  git(project, "config", "branch.feature.t3-merge-base", "feature");
  git(project, "add", "-A");
  git(project, "commit", "-qm", "third");
  const refreshed = await client.call("vcs.refreshStatus", { cwd: project });
  answers.push({ step: "refresh answer", status: tidy(refreshed.value) });
  // Each server digests its own snapshot, so only when the value changes is compared.
  const digest = async () =>
    (await client.call("vcs.refreshStatus", { cwd: project })).value.refsDigest;
  const before = await digest();
  NodeAssert.match(before, /^[0-9a-f]{32}$/);
  const unchanged = (await digest()) === before;
  git(project, "branch", "digest-probe");
  answers.push({ step: "refs digest", unchanged, moved: (await digest()) !== before });
  await record("committed totals", () => held(status).local?.hasWorkingTreeChanges === false);
  git(project, "switch", "-q", "main");

  // A reserved name, so neither server can reach the host it recognises.
  git(project, "remote", "set-url", "origin", "https://gitlab.invalid:8443/group/project.git");
  await client.call("vcs.refreshStatus", { cwd: project });
  await record("forge remote", () => held(status).local?.sourceControlProvider?.kind === "gitlab");

  // Hosts no URL rule names: one `gh` holds a sign-in for, one nothing knows.
  for (const host of ["ghe.invalid", "forge.invalid"]) {
    git(project, "remote", "set-url", "origin", `https://${host}/group/project.git`);
    await client.call("vcs.refreshStatus", { cwd: project });
    await record(
      host,
      () => held(status).local?.sourceControlProvider?.baseUrl === `https://${host}`,
    );
  }

  for (const [url, server] of signedInRemotes) {
    git(project, "remote", "set-url", "origin", url);
    await client.call("vcs.refreshStatus", { cwd: project });
    await record(url, () => held(status).local?.sourceControlProvider?.baseUrl === server);
  }

  git(project, "checkout", "-q", "--detach");
  await record("detached head", () => held(status).local?.refName === null);

  if (liveRepository) {
    git(project, "remote", "set-url", "origin", `https://github.com/${liveRepository}.git`);
    git(project, "switch", "-qc", liveBranch, "main");
    // As if pushed: a branch no remote has is never looked up.
    git(project, "update-ref", `refs/remotes/origin/${liveBranch}`, "HEAD");
    git(project, "branch", `--set-upstream-to=origin/${liveBranch}`);
    const live = await client.call("vcs.refreshStatus", { cwd: project });
    NodeAssert.ok(live.value.pr, "no pull request: " + JSON.stringify(live));
    answers.push({ step: "live pull request", pr: live.value.pr });
    await record("live stream", () => held(status).remote?.pr?.number === live.value.pr.number);
  }

  return answers;
}

/** `vcs.refreshStatus` alone, with no stream open, so only the call itself can fetch or pull. */
async function refreshScenario(client) {
  const answers = [];
  const head = (cwd) =>
    NodeChildProcess.execFileSync("git", ["rev-parse", "HEAD"], {
      cwd,
      encoding: "utf8",
      windowsHide: true,
    }).trim();
  const succeed = async (tag, payload) => {
    const exit = await client.call(tag, payload);
    NodeAssert.equal(exit._tag, "Success", tag + ": " + JSON.stringify(exit));
    return exit.value;
  };
  await succeed("projects.mutate", {
    type: "project.create",
    commandId: "vcs-parity-project",
    projectId: "vcs-parity-project",
    title: "VCS parity",
    workspaceRoot: project,
  });
  await succeed("server.updateSettings", { patch: { defaultAutoPull: true } });

  const other = NodePath.join(workspace, "other");
  git(workspace, "clone", "-q", "origin.git", other);
  const push = (message) => {
    git(other, "commit", "-qm", message, "--allow-empty");
    git(other, "push", "-q", "origin", "main");
  };
  let pushedFrom = head(project);
  const refresh = async (step, extra = {}) => {
    const value = await succeed("vcs.refreshStatus", { cwd: project, ...extra });
    answers.push({
      step,
      behind: value.behindCount,
      ahead: value.aheadCount,
      dirty: value.hasWorkingTreeChanges,
      pulled: head(project) !== pushedFrom,
    });
    pushedFrom = head(project);
  };

  push("theirs");
  await refresh("local only", { localOnly: true });
  await NodeFSP.writeFile(NodePath.join(project, "draft.txt"), "x\n");
  await refresh("fetch, dirty tree");
  await NodeFSP.rm(NodePath.join(project, "draft.txt"));
  await refresh("auto-pull");
  NodeAssert.equal(head(project), head(other));
  // Both servers leave a remote alone for 15 seconds after fetching it.
  push("theirs again");
  await refresh("just fetched");

  // A diff Git refuses is counted again at once; untracked files too big to count are not.
  git(project, "switch", "-qc", "feature");
  await NodeFSP.writeFile(NodePath.join(project, "a.txt"), "one\ntwo\n");
  git(project, "commit", "-qam", "second");
  const blob = NodeChildProcess.execFileSync("git", ["rev-parse", "main:a.txt"], {
    cwd: project,
    encoding: "utf8",
    windowsHide: true,
  }).trim();
  const object = NodePath.join(project, ".git", "objects", blob.slice(0, 2), blob.slice(2));
  const totals = async (step) => {
    const exit = await client.call("vcs.refreshStatus", { cwd: project });
    answers.push({
      step,
      outcome: exit._tag,
      insertions: exit.value?.branchChanges?.insertions ?? null,
    });
  };
  await NodeFSP.rename(object, object + ".aside");
  await totals("totals fail");
  await NodeFSP.rename(object + ".aside", object);
  await totals("diff counted again");
  const big = NodePath.join(project, "big.bin");
  await NodeFSP.writeFile(big, "");
  await NodeFSP.truncate(big, 257 * 1024 * 1024);
  await totals("untracked too big");
  await NodeFSP.writeFile(big, "x\ny\n");
  await totals("totals held back");
  git(project, "commit", "-qm", "third", "--allow-empty");
  await totals("held back after a commit");
  await NodeFSP.writeFile(NodePath.join(project, "small.txt"), "z\n");
  await totals("other untracked names");
  return answers;
}

const results = {};
for (const [label, native] of [
  ["node", null],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && selected !== label) continue;
  for (const [name, play, granted, faked] of [
    ["VCS status streams", scenario],
    ["vcs.refreshStatus", refreshScenario, [...scopes, "settings:write"]],
    ["GitLab, Azure DevOps and Bitbucket pull requests", forgeScenario, undefined, true],
  ]) {
    NodeTest.test(label + " " + name, { timeout: 600_000 }, async () => {
      await seed();
      if (faked) await buildFakes();
      await withServer(
        native,
        async (context) => {
          const client = await session(context);
          try {
            (results[label] ??= {})[name] = await play(client);
          } finally {
            client.close();
          }
        },
        granted,
        faked,
      );
      if (process.env.T3_PARITY_PRINT)
        console.log(label, NodeUtil.inspect(results[label][name], { depth: 8, breakLength: 100 }));
    });
  }
}

if (!selected) {
  NodeTest.test("Node and Rust answered alike", () => {
    NodeAssert.ok(results.node && results.rust, "both servers must have run");
    NodeAssert.deepEqual(results.rust, results.node);
  });
}

// A server's fetch can outlive it for a moment, and Windows keeps its folder until it ends.
NodeTest.after(() =>
  NodeFSP.rm(workspace, { recursive: true, force: true, maxRetries: 10, retryDelay: 500 }),
);
