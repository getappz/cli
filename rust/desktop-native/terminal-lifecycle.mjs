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
    // oxlint-disable-next-line t3code/no-global-process-runtime -- This live test sends commands to the platform default shell.
    const win = NodeOS.platform() === "win32";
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
}
