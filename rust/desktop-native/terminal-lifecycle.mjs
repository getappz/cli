import * as NodeAssert from "node:assert/strict";
import * as NodeOS from "node:os";

async function terminalList(rpc) {
  const abort = new AbortController();
  const snapshot = Promise.withResolvers();
  const stream = rpc(
    "subscribeTerminalMetadata",
    {},
    (event) => {
      if (event.type === "snapshot") snapshot.resolve(event.terminals);
    },
    abort.signal,
  );
  try {
    return await Promise.race([snapshot.promise, stream]);
  } finally {
    abort.abort();
  }
}

async function waitOutput(bridge, expected) {
  let output = "";
  await bridge.next("output", (chunk) => {
    output += chunk;
    return output.includes(expected);
  });
}

export async function verifyTerminalLifecycle({ fixture, launch, rpc, firstThread, secondThread }) {
  // oxlint-disable-next-line t3code/no-global-process-runtime -- This live test sends commands to the platform default shell.
  const win = NodeOS.platform() === "win32";
  const size = { rows: 24, cols: 80 };
  fixture.send("open", size, firstThread);
  await fixture.next("snapshot");
  const before = await terminalList(rpc);
  NodeAssert.equal(before.length, 1, "the original client owns its own shell");
  const bridge = launch();
  try {
    await bridge.next("ready");
    await bridge.next("workspace");
    bridge.send("select", firstThread);
    await bridge.next("workspace");
    bridge.send("open", size, firstThread);
    await bridge.next("snapshot");

    bridge.send(
      "write",
      win
        ? "$nativeTest=71234; echo ($nativeTest * 2)\r"
        : "nativeTest=71234; echo $((nativeTest * 2))\r",
      firstThread,
    );
    await waitOutput(bridge, "142468");
    bridge.send("select", secondThread);
    await bridge.next("workspace");
    bridge.send("open", size, secondThread);
    await bridge.next("snapshot");
    const running = await terminalList(rpc);
    NodeAssert.equal(
      running.length,
      3,
      "both native shells and the unrelated client shell are running",
    );
    bridge.send("select", firstThread);
    await bridge.next("workspace");
    await bridge.next("snapshot");
    bridge.send(
      "write",
      win ? ["echo ($nativeTest", " * 6)\r"] : ["echo $((nativeTest", " * 6))\r"],
      firstThread,
    );
    await waitOutput(bridge, "427404");
  } finally {
    NodeAssert.deepEqual(await bridge.stop(), [0, null]);
  }
  const remaining = await terminalList(rpc);
  NodeAssert.deepEqual(
    remaining.map(({ terminalId, pid }) => [terminalId, pid]),
    before.map(({ terminalId, pid }) => [terminalId, pid]),
    "exit closes only this client's two shells",
  );
  fixture.send("close", null, firstThread);
  await fixture.next("closed");
  await verifyMultipleTerminals({ fixture, launch, rpc, firstThread, secondThread, windows: win });
}

async function verifyMultipleTerminals({
  fixture,
  launch,
  rpc,
  firstThread,
  secondThread,
  windows,
}) {
  const size = { rows: 24, cols: 80 };
  fixture.send("open", size, firstThread);
  await fixture.next("snapshot");
  const [foreign] = await terminalList(rpc);
  NodeAssert.ok(foreign);
  const author = launch();
  const created = [];
  let authorStopped = false;
  let reconnect;

  const write = (bridge, terminal, data) =>
    bridge.send(
      "terminalWrite",
      { terminalId: terminal.terminalId, expectedPid: terminal.pid, data },
      firstThread,
    );
  async function output(bridge, terminal, text) {
    let merged = "";
    await bridge.next("terminalOutput", ({ terminalId, data }) => {
      if (terminalId !== terminal.terminalId) return false;
      merged += data;
      return merged.includes(text);
    });
  }
  async function selectFirst(bridge) {
    bridge.send("select", firstThread);
    await bridge.next("workspace", (value) => value.selectedThreadId === firstThread);
    return bridge.next("terminalDirectory", ({ terminals }) =>
      terminals.some(({ terminalId }) => terminalId === foreign.terminalId),
    );
  }
  async function attach(bridge, type, requestId, terminal) {
    bridge.send(
      type,
      { ...size, ...(terminal ? { terminalId: terminal.terminalId } : {}) },
      firstThread,
      requestId,
    );
    const snapshot = await bridge.next(
      "terminalSnapshot",
      (value) => value.requestId === requestId,
    );
    const settled = await bridge.next(
      "terminalActionResult",
      (value) => value.requestId === requestId,
    );
    NodeAssert.equal(settled.ok, true, settled.error);
    NodeAssert.equal(snapshot.status, "running");
    return snapshot;
  }
  try {
    await author.next("ready");
    await author.next("workspace");
    const seen = await selectFirst(author);
    NodeAssert.equal(
      seen.terminals.find(({ terminalId }) => terminalId === foreign.terminalId).owned,
      false,
    );

    const first = await attach(author, "terminalNew", "new-a");
    created.push(first.terminalId);
    write(
      author,
      first,
      windows
        ? ["$nativeSlot=71; echo ($nativeSlot * 603)\r"]
        : ["nativeSlot=71; echo $((nativeSlot * 603))\r"],
    );
    await output(author, first, "42813");
    const second = await attach(author, "terminalNew", "new-b");
    created.push(second.terminalId);
    write(
      author,
      second,
      windows
        ? ["$nativeSlot=92; echo ($nativeSlot * 601)\r"]
        : ["nativeSlot=92; echo $((nativeSlot * 601))\r"],
    );
    await output(author, second, "55292");
    NodeAssert.notEqual(second.pid, first.pid);

    const reopened = await attach(author, "terminalSelect", "return-a", first);
    NodeAssert.equal(reopened.pid, first.pid);
    write(
      author,
      reopened,
      windows ? ["echo ($nativeSlot", " * 617)\r"] : ["echo $((nativeSlot", " * 617))\r"],
    );
    await output(author, reopened, "43807");
    author.send(
      "terminalWrite",
      {
        terminalId: second.terminalId,
        expectedPid: second.pid,
        data: ["stale input"],
      },
      firstThread,
      "stale-inactive",
    );
    NodeAssert.equal(
      (await author.next("terminalActionResult", (value) => value.requestId === "stale-inactive"))
        .ok,
      false,
    );

    author.send("select", secondThread);
    await author.next("workspace", (value) => value.selectedThreadId === secondThread);
    await selectFirst(author);
    NodeAssert.equal(
      (await author.next("terminalSnapshot", (value) => value.terminalId === first.terminalId)).pid,
      first.pid,
    );

    const authorExit = await author.stop();
    authorStopped = true;
    NodeAssert.deepEqual(authorExit, [0, null]);
    const surviving = await terminalList(rpc);
    for (const terminal of [first, second]) {
      NodeAssert.ok(
        surviving.some(
          ({ terminalId, pid }) => terminalId === terminal.terminalId && pid === terminal.pid,
        ),
      );
    }

    reconnect = launch();
    await reconnect.next("ready");
    await reconnect.next("workspace");
    const discovered = await selectFirst(reconnect);
    NodeAssert.equal(
      discovered.terminals.find(({ terminalId }) => terminalId === first.terminalId).owned,
      false,
    );
    const afterReconnect = await attach(reconnect, "terminalReconnect", "reconnect-a", first);
    NodeAssert.equal(afterReconnect.pid, first.pid);
    NodeAssert.match(afterReconnect.history, /43807/);
    const running = await terminalList(rpc);
    NodeAssert.equal(running.length, 3);

    reconnect.send("terminalClose", { terminalId: second.terminalId }, firstThread, "close-b");
    NodeAssert.equal(
      (await reconnect.next("terminalActionResult", (value) => value.requestId === "close-b")).ok,
      true,
    );
    NodeAssert.ok(
      (await terminalList(rpc)).some(
        ({ terminalId, pid }) => terminalId === first.terminalId && pid === first.pid,
      ),
    );
  } finally {
    if (reconnect) NodeAssert.deepEqual(await reconnect.stop(), [0, null]);
    if (!authorStopped) NodeAssert.deepEqual(await author.stop(), [0, null]);
    const live = await terminalList(rpc);
    for (const { threadId, terminalId } of live) {
      if (threadId === firstThread && created.includes(terminalId))
        await rpc("terminal.close", { threadId, terminalId, deleteHistory: true });
    }
    const remaining = await terminalList(rpc);
    NodeAssert.deepEqual(
      remaining.map(({ terminalId, pid }) => [terminalId, pid]),
      [[foreign.terminalId, foreign.pid]],
    );
    fixture.send("close", null, firstThread);
    await fixture.next("closed");
  }
}
