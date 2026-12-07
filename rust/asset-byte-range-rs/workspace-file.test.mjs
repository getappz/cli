import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodeModule from "node:module";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

const addon = NodeModule.createRequire(import.meta.url)(NodePath.resolve(process.argv[2]));
const directory = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-workspace-io-"));
try {
  const file = NodePath.join(directory, "text");
  await NodeFSP.writeFile(file, "\uFEFFA🙂B");
  const clipped = await addon.readWorkspaceFile(file, 6);
  NodeAssert.default.equal(clipped.text, "A");
  NodeAssert.default.equal(clipped.truncated, true);
  NodeAssert.default.equal(clipped.size, 9);
  NodeAssert.default.equal((await addon.writeWorkspaceFile(file, "edited")).replaced, true);
  NodeAssert.default.equal(await NodeFSP.readFile(file, "utf8"), "\uFEFFedited");
  await NodeFSP.writeFile(file, Uint8Array.of(0xe0, 0x80));
  NodeAssert.default.equal((await addon.readWorkspaceFile(file, 512)).status, "binary");
  if (process.platform !== "win32") {
    const link = NodePath.join(directory, "link");
    await NodeFSP.symlink(file, link);
    NodeAssert.default.equal(
      (await addon.writeWorkspaceFile(link, "changed")).operation,
      "write-file",
    );
    NodeAssert.default.deepEqual(await NodeFSP.readFile(file), Buffer.from([0xe0, 0x80]));
    const fifo = NodePath.join(directory, "fifo");
    NodeChildProcess.execFileSync("mkfifo", [fifo]);
    NodeAssert.default.equal((await addon.readWorkspaceFile(fifo, 512)).status, "notFile");
  }
  const nested = NodePath.join(directory, "new", "file");
  NodeAssert.default.equal((await addon.writeWorkspaceFile(nested, "new")).replaced, false);
  NodeAssert.default.equal(await NodeFSP.readFile(nested, "utf8"), "new");
  const folder = NodePath.join(directory, "folder");
  await NodeFSP.mkdir(folder);
  NodeAssert.default.equal((await addon.readWorkspaceFile(folder, 512)).status, "notFile");
  console.log("Native workspace file checks passed");
} finally {
  NodeAssert.default.equal(
    NodePath.dirname(NodePath.resolve(directory)),
    NodePath.resolve(NodeOS.tmpdir()),
  );
  NodeAssert.default.ok(NodePath.basename(directory).startsWith("t3-workspace-io-"));
  await NodeFSP.rm(directory, { recursive: true, force: true });
}
