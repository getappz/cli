// Paired Node/Rust cases for `delegate_task` with a linked environment as its target: the task runs
// as a thread there, its result wakes the parent here, and a cancel or Stop here reaches it. The
// linked environment is Node, or the Rust binary with PEER=rust. Needs git and rustc.
//
//   node rust/app/tests/linked_delegation_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTest from "node:test";

import { signIn, withParent } from "./fixtures/paired_parent.mjs";
import { buildFixtureCodex, waitFor, withServer } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node linked_delegation_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-linked-delegation-"));
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();

/** Settings for a server whose workspace is a checkout of the same repository as its peer's. */
const settings = (home) => {
  const workspace = NodePath.join(home, "workspace");
  const git = (...args) =>
    NodeChildProcess.execFileSync("git", args, { cwd: workspace, stdio: "ignore" });
  git("init", "--quiet", "--initial-branch=main");
  git("config", "user.email", "test@example.invalid");
  git("config", "user.name", "Test");
  git("config", "commit.gpgsign", "false");
  git("commit", "--quiet", "--allow-empty", "-m", "initial");
  git("remote", "add", "origin", "https://GitHub.com/Acme/Linked.git");
  return {
    linkedEnvironmentsEnabled: true,
    providerInstances: {
      codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
    },
  };
};

const bodyOf = (result) => {
  const text = result.content?.[0]?.text ?? "";
  return result.structuredContent ?? (text.startsWith("{") ? JSON.parse(text) : {});
};

/** The linked environment behind a route that can drop, as a machine that goes to sleep does. */
async function routeTo(origin) {
  let up = true;
  const open = new Set();
  const server = NodeNet.createServer((client) => {
    if (!up) return client.destroy();
    const onward = NodeNet.connect(Number(new URL(origin).port), "127.0.0.1");
    for (const [socket, other] of [
      [client, onward],
      [onward, client],
    ]) {
      open.add(socket);
      socket.on("error", () => {});
      socket.on("close", () => {
        open.delete(socket);
        other.destroy();
      });
      socket.pipe(other);
    }
  }).listen(0, "127.0.0.1");
  await NodeEvents.once(server, "listening");
  return {
    origin: "http://127.0.0.1:" + server.address().port,
    down: () => {
      up = false;
      for (const socket of open) socket.destroy();
    },
    up: () => {
      up = true;
    },
    close: () => server.close(),
  };
}

/** Links the parent to the peer and gives what both cases read. */
async function linkPeer({ agent, db, ui }, peer, there) {
  peer.route.up();
  const linked = await ui("peerLinks.link", {
    url: peer.route.origin,
    pairingCode: peer.pairingCode(),
    access: "full-access",
  });
  NodeAssert.equal(linked._tag, "Success", JSON.stringify(linked));

  const row = (id) =>
    JSON.parse(
      db
        .prepare(
          "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE subagent_id=?",
        )
        .get(id).payload_json,
    );
  const runsThere = (id) =>
    there
      .prepare(
        "SELECT status FROM orchestration_v2_projection_runs WHERE thread_id=? ORDER BY ordinal",
      )
      .all(row(id).remoteChild.threadId)
      .map(({ status }) => status);
  const woken = (id) =>
    db
      .prepare(
        `SELECT payload_json FROM orchestration_v2_projection_messages
          WHERE thread_id='parent' AND json_type(payload_json,'$.delegatedCompletion')='object'`,
      )
      .all()
      .some(({ payload_json }) =>
        JSON.parse(payload_json).delegatedCompletion.taskIds.includes(id),
      );
  const outcome = (result) => {
    if (result.rpcError) return "rejected";
    const body = bodyOf(result);
    if (result.isError)
      return body.code === undefined ? "rejected" : { code: body.code, message: body.message };
    if (body.workState === undefined) return { status: body.status };
    return {
      status: body.status,
      workState: body.workState,
      summary: body.summary,
      childThreadId: body.childThreadId,
      there: body.remoteChild?.environmentId === peer.environmentId,
      link: /^\[.*\]\(t3-thread:\/\/v2\/.+\/.+\)$/.test(body.link ?? ""),
      provider: body.providerInstanceId,
      model: body.model,
    };
  };
  const delegate = (args) =>
    agent.call("delegate_task", { target: { environmentId: peer.environmentId }, ...args });
  const taskId = (result) => {
    const id = bodyOf(result).taskId;
    NodeAssert.ok(id, JSON.stringify(result));
    return id;
  };
  const running = (id) =>
    waitFor(
      () => runsThere(id).at(-1) === "running",
      () => "The task did not start there: " + JSON.stringify(runsThere(id)),
    );
  /** Waits until the stop has reached the thread there and that is recorded here. */
  const ended = (id) =>
    waitFor(
      () => row(id).remoteChild.stoppedThere === true && runsThere(id).at(-1) === "interrupted",
      () => "Not stopped: " + JSON.stringify([row(id), runsThere(id)]),
    );
  const recorded = (id) =>
    waitFor(
      () => row(id).status !== "running",
      () => "Still running here: " + JSON.stringify(row(id)),
    );
  return { row, runsThere, woken, outcome, delegate, taskId, running, ended, recorded };
}

async function cases(parent, peer) {
  const { agent, db, ui } = parent;
  const seen = {};
  using there = new NodeSqlite.DatabaseSync(peer.database, { readOnly: true });
  there.exec("PRAGMA busy_timeout=5000");
  const { row, runsThere, woken, outcome, delegate, taskId, running, ended, recorded } =
    await linkPeer(parent, peer, there);

  // The linked environment lists its own providers, and a driver there is picked from that list.
  const listed = bodyOf(
    await agent.call("orchestrator_capabilities", { environmentId: peer.environmentId }),
  );
  seen.capabilities = (listed.providers ?? [])
    .filter((provider) => provider.driverKind === "codex")
    .map(({ providerInstanceId, canRunChildTask }) => ({ providerInstanceId, canRunChildTask }));
  seen.byDriver = outcome(
    await delegate({
      task: "Report back [answer]",
      target: { environmentId: peer.environmentId, driverKind: "codex" },
      mode: "wait",
      timeoutMs: 45_000,
      clientRequestId: "by-driver",
    }),
  );
  seen.worktree = outcome(await delegate({ task: "x", isolation: "worktree" }));
  seen.unlinked = outcome(
    await agent.call("delegate_task", { task: "x", target: { environmentId: "elsewhere" } }),
  );

  seen.waited = outcome(
    await delegate({
      task: "Report back [answer]",
      title: "Waited",
      mode: "wait",
      timeoutMs: 45_000,
      clientRequestId: "waited",
    }),
  );

  const started = taskId(
    await delegate({ task: "Report later [answer]", clientRequestId: "later" }),
  );
  await waitFor(
    () => woken(started),
    () => "The parent was not woken: " + JSON.stringify(row(started)),
  );
  seen.later = outcome(await agent.call("task_status", { taskId: started }));
  seen.backlink = JSON.parse(
    there
      .prepare("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?")
      .get(row(started).remoteChild.threadId).payload_json,
  ).delegatedFrom?.threadId;

  // A send to a finished task's thread there is a new task here, once however often it is retried.
  const followUp = async () =>
    bodyOf(
      await agent.call("t3_thread_send", {
        environmentId: peer.environmentId,
        threadId: row(started).remoteChild.threadId,
        message: "Report again [answer]",
        clientRequestId: "again",
      }),
    );
  // Until the thread there has captured its finished turn, it takes a send as arriving during that
  // turn and queues it. Send after that, so both get the one answer.
  const captured = () =>
    there
      .prepare(
        `SELECT json_extract(payload_json,'$.checkpointId') AS id
           FROM orchestration_v2_projection_runs WHERE thread_id=? ORDER BY ordinal DESC LIMIT 1`,
      )
      .get(row(started).remoteChild.threadId).id;
  await waitFor(captured, () => "The turn there was not captured");
  const sent = await followUp();
  NodeAssert.ok(sent.taskId, JSON.stringify(sent));
  await waitFor(
    () => woken(sent.taskId),
    () => "The parent was not woken: " + JSON.stringify(row(sent.taskId)),
  );
  seen.followed = {
    delivery: sent.delivery,
    ...outcome(await agent.call("task_status", { taskId: sent.taskId })),
    childThreadId: undefined,
    replayed: (await followUp()).taskId === sent.taskId,
    task: (({ driver, title, prompt, completionWake }) => ({
      driver,
      title,
      prompt,
      completionWake,
    }))(row(sent.taskId)),
  };

  // A cancel of a finished task still stops its thread there, and leaves its result.
  seen.cancelFinished = outcome(await agent.call("task_cancel", { taskId: started }));

  // A follow-up still queued there shares the thread with the running one, so cancelling it
  // cancels only its own run.
  const send = async (message, extra) => {
    const body = bodyOf(
      await agent.call("t3_thread_send", {
        environmentId: peer.environmentId,
        threadId: row(started).remoteChild.threadId,
        message,
        clientRequestId: message,
        ...extra,
      }),
    );
    NodeAssert.ok(body.taskId, JSON.stringify(body));
    return body.taskId;
  };
  const lastRuns = (id, expected) =>
    waitFor(
      () => runsThere(id).slice(-expected.length).join() === expected.join(),
      () => "Expected " + expected.join() + ": " + JSON.stringify([row(id), runsThere(id)]),
    );
  const busy = await send("Hold the thread");
  await running(busy);
  const waiting = await send("Never runs", { mode: "queue" });
  await lastRuns(waiting, ["running", "queued"]);
  seen.cancelQueued = outcome(await agent.call("task_cancel", { taskId: waiting }));
  await lastRuns(waiting, ["running", "cancelled"]);
  seen.busy = outcome(await agent.call("task_status", { taskId: busy })).status;
  await agent.call("task_cancel", { taskId: busy });
  await lastRuns(busy, ["interrupted", "cancelled"]);

  // With the linked machine out of reach, a task ends here at once and is stopped there later.
  const held = taskId(await delegate({ task: "Hold", clientRequestId: "held" }));
  await running(held);
  peer.route.down();
  seen.cancel = outcome(
    await agent.call("task_cancel", { taskId: held, reason: "no longer needed" }),
  );
  seen.cancelled = outcome(await agent.call("task_status", { taskId: held }));
  peer.route.up();
  await ended(held);

  const stopped = taskId(await delegate({ task: "Hold for a Stop", clientRequestId: "stopped" }));
  await running(stopped);
  const { run_id: runId } = db
    .prepare(
      "SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id='parent' AND status='running'",
    )
    .get();
  peer.route.down();
  const stop = await ui("orchestration.dispatchCommand", {
    type: "run.interrupt",
    commandId: "stop",
    threadId: "parent",
    runId,
    holdQueue: true,
    reason: "enough",
  });
  seen.stop = stop._tag;
  await recorded(stopped);
  const { status, result, completionDelivery } = row(stopped);
  peer.route.up();
  await ended(stopped);
  seen.stopped = {
    status,
    result,
    delivery: completionDelivery?.state,
    there: runsThere(stopped),
  };
  // A finished task keeps its result, and the Stop still reaches its thread there.
  const finished = [started, held];
  await waitFor(
    () =>
      finished.every((id) => {
        const { stopCount, stoppedThere } = row(id).remoteChild;
        return stopCount === 1 && stoppedThere === true;
      }),
    () => "No stop for finished tasks: " + JSON.stringify(finished.map((id) => row(id))),
  );
  seen.restopped = finished.map((id) => ({ status: row(id).status, result: row(id).result }));
  return seen;
}

/** A restart of the parent loses neither a task it follows nor a stop it still owes. */
async function restartCases(parent, peer) {
  const { agent, restart } = parent;
  using there = new NodeSqlite.DatabaseSync(peer.database, { readOnly: true });
  there.exec("PRAGMA busy_timeout=5000");
  const { row, runsThere, delegate, taskId, running, ended, recorded } = await linkPeer(
    parent,
    peer,
    there,
  );

  const followed = taskId(await delegate({ task: "Hold", clientRequestId: "followed" }));
  await running(followed);
  const owed = taskId(await delegate({ task: "Hold too", clientRequestId: "owed" }));
  await running(owed);
  peer.route.down();
  await agent.call("task_cancel", { taskId: owed });
  await restart();
  peer.route.up();
  await ended(owed);

  // The followed task ends there, and the restarted parent records it.
  const { threadId } = row(followed).remoteChild;
  const { run_id: runId } = there
    .prepare("SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=?")
    .get(threadId);
  const ui = await peer.signIn();
  const interrupted = await ui("orchestration.dispatchCommand", {
    type: "run.interrupt",
    commandId: "there:" + followed,
    threadId,
    runId,
    holdQueue: true,
  });
  NodeAssert.equal(interrupted._tag, "Success", JSON.stringify(interrupted));
  await recorded(followed);
  const ending = (id) => ({
    status: row(id).status,
    result: row(id).result?.split(" It could not")[0],
    // Both wake the parent. Rust steers the wake into the turn this fixture has running, so it has
    // landed there, where Node queues a turn for it and still reads `claimed`.
    delivery: row(id).completionDelivery?.state.replace(/^(claimed|delivered)$/, "woken"),
    stoppedThere: row(id).remoteChild.stoppedThere,
    there: runsThere(id),
  });
  return { followed: ending(followed), owed: ending(owed) };
}

const peerBinary = process.env.PEER === "rust" ? NodePath.resolve(binary) : undefined;
await withServer(peerBinary, { scratch, settings }, async (server) => {
  const descriptor = await (await fetch(server.origin + "/.well-known/t3/environment")).json();
  using db = new NodeSqlite.DatabaseSync(NodePath.join(server.state, "statev2.sqlite"), {
    readOnly: true,
  });
  db.exec("PRAGMA busy_timeout=5000");
  const peer = {
    database: NodePath.join(server.state, "statev2.sqlite"),
    origin: server.origin,
    environmentId: descriptor.environmentId,
    route: await routeTo(server.origin),
    signIn: () => signIn(server),
    pairingCode: () =>
      server
        .cli("pair")
        .match(/^Token: (.+)$/m)[1]
        .trim(),
  };

  for (const [name, native] of [
    ["node", undefined],
    ["rust", NodePath.resolve(binary)],
  ]) {
    if (selected && selected !== name) continue;
    await NodeTest.test(name + " linked delegation", { timeout: 300_000 }, () =>
      withParent(native, { scratch, settings, scopes: ["access:write"] }, async (parent) => {
        const seen = await cases(parent, peer);
        outcomes.set(name, seen);
        if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
        NodeAssert.equal(seen.waited.summary, "the report");
        NodeAssert.ok(seen.capabilities.length > 0, "No providers listed for the linked machine");
        NodeAssert.equal(seen.byDriver.summary, "the report");
        NodeAssert.equal(seen.later.status, "completed");
        NodeAssert.equal(seen.followed.delivery, "started");
        NodeAssert.equal(seen.cancelled.status, "cancelled");
        NodeAssert.equal(seen.stop, "Success");
        NodeAssert.equal(seen.stopped.delivery, "disposed");
        NodeAssert.equal(seen.stopped.result, "Stopped with its parent: enough");
      }),
    );
    await NodeTest.test(name + " linked delegation across a restart", { timeout: 300_000 }, () =>
      withParent(native, { scratch, settings, scopes: ["access:write"] }, async (parent) => {
        const seen = await restartCases(parent, peer);
        outcomes.set(name + " restart", seen);
        if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
        NodeAssert.equal(seen.owed.status, "cancelled");
        NodeAssert.equal(seen.followed.status, "interrupted");
      }),
    );
  }
  peer.route.close();
});

NodeTest.test("Node and Rust decided alike", { skip: selected !== undefined }, () => {
  NodeAssert.deepEqual(outcomes.get("rust"), outcomes.get("node"));
  NodeAssert.deepEqual(outcomes.get("rust restart"), outcomes.get("node restart"));
});

// Not an `after` hook: it would run between the two servers, with the second one still to start.
await NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
