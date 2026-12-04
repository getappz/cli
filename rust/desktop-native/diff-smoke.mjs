import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeUtil from "node:util";

const assert = NodeAssert;
const { execFile } = NodeChildProcess;
const { randomUUID } = NodeCrypto;
const { writeFile } = NodeFSP;
const { join } = NodePath;
const { promisify } = NodeUtil;

// The integration runner owns this fresh fixture directory and its Replay thread.
export async function checkpointFixture(home) {
  const cwd = join(home, "project");
  const path = join(cwd, "checkpoint-proof.txt");
  const git = (...args) =>
    promisify(execFile)(
      "git",
      [
        "-c",
        "commit.gpgsign=false",
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        ...args,
      ],
      { cwd, windowsHide: true },
    );
  await git("init", "--quiet");
  await writeFile(path, "checkpoint baseline\n");
  await git("add", "--", "checkpoint-proof.txt");
  await git("commit", "--quiet", "-m", "Checkpoint baseline");
  return {
    modify: () => writeFile(path, "checkpoint response\n"),
    async verify(readOnly, threadId) {
      // Reselect to get a fresh projection if capture happened before the assistant reply settled.
      readOnly.send("select", null);
      await readOnly.next("workspace", (workspace) => workspace.selectedThreadId === null);
      readOnly.send("select", threadId);
      await readOnly.next("workspace", (workspace) => workspace.selectedThreadId === threadId);
      const [turnCount] = await readOnly.next("diffTurns", (turns) => turns.length > 0);
      for (const scope of ["turn", "thread"]) {
        const requestId = randomUUID();
        readOnly.send(
          "readDiff",
          { scope, turnCount, ignoreWhitespace: false },
          threadId,
          requestId,
        );
        const result = await readOnly.next("diffResult", (value) => value.requestId === requestId);
        assert.equal(result.error, undefined);
        assert.match(result.diff, /diff --git a\/checkpoint-proof\.txt b\/checkpoint-proof\.txt/);
        assert.match(result.diff, /^-checkpoint baseline$/m);
        assert.match(result.diff, /^\+checkpoint response$/m);
      }
    },
  };
}
