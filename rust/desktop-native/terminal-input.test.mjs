import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { terminalWriter } from "./terminal-input.mjs";

const active = () => true;

NodeTest.test(
  "ordinary keys dispatch immediately; split input waits for all keys and each chunk acknowledgement",
  async () => {
    const sent = [];
    const dispatched = Array.from({ length: 6 }, () => Promise.withResolvers());
    const write = terminalWriter((input) => {
      const ack = Promise.withResolvers();
      sent.push({ input, ack });
      dispatched[sent.length - 1].resolve();
      return ack.promise;
    });
    const keys = [write("a", active), write(["b"], active)];
    const split = write(["first", "middle", "last"], active);
    const after = write("enter", active);
    NodeAssert.deepEqual(
      sent.map((s) => s.input),
      [{ data: "a" }, { data: "b" }],
    );
    sent[1].ack.resolve();
    await keys[1];
    NodeAssert.equal(sent.length, 2);
    sent[0].ack.resolve();
    await Promise.all(keys);
    for (const [index, phase] of ["start", "continue", "end"].entries()) {
      await dispatched[index + 2].promise;
      NodeAssert.equal(sent.length, index + 3);
      NodeAssert.equal(sent[index + 2].input.plainWrite, phase);
      sent[index + 2].ack.resolve();
    }
    await split;
    await dispatched[5].promise;
    NodeAssert.deepEqual(sent[5].input, { data: "enter" });
    sent[5].ack.resolve();
    await after;
  },
);

NodeTest.test(
  "interrupted bracketed input closes before subsequent keys and never retries user payload",
  async () => {
    const sent = [];
    const write = terminalWriter(async (input) => {
      sent.push(input);
      if (sent.length <= 2) throw Error("lost acknowledgement");
    });
    const first = "\x1b[200~hello\x1b[20";
    await NodeAssert.rejects(write([first, "1~"], active));
    await write("next", active);
    NodeAssert.deepEqual(sent, [
      { data: first, bracketedPaste: "start" },
      { data: "\x1b[201~", bracketedPaste: "abort" },
      { data: "\x1b[201~", bracketedPaste: "abort" },
      { data: "next" },
    ]);
  },
);

NodeTest.test(
  "switching terminals drops pending input from the old view and releases its own held frame",
  async () => {
    const a = [],
      b = [];
    const first = Promise.withResolvers();
    const writeA = terminalWriter(async (input) => {
      a.push(input);
      if (a.length === 1) await first.promise;
    });
    const writeB = terminalWriter(async (input) => {
      b.push(input);
    });
    let selected = true;
    const split = writeA(["part one", "part two"], () => selected);
    const queued = writeA("old key", () => selected);
    selected = false;
    await writeB("new key", active);
    first.resolve();
    await Promise.all([split, queued]);
    NodeAssert.deepEqual(a, [
      { data: "part one", plainWrite: "start" },
      { data: "", plainWrite: "abort" },
    ]);
    NodeAssert.deepEqual(b, [{ data: "new key" }]);
  },
);
