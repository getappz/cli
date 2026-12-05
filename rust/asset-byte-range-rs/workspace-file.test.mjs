import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtemp, mkdir, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";

const addon = createRequire(import.meta.url)(resolve(process.argv[2]));
const directory = await mkdtemp(join(tmpdir(), "t3-workspace-io-"));
try {
  const file = join(directory, "text");
  await writeFile(file, "\uFEFFA🙂B");
  const clipped = await addon.readWorkspaceFile(file, 6);
  assert.equal(clipped.text, "A");
  assert.equal(clipped.truncated, true);
  assert.equal(clipped.size, 9);
  assert.equal((await addon.writeWorkspaceFile(file, "edited")).replaced, true);
  assert.equal(await readFile(file, "utf8"), "\uFEFFedited");
  await writeFile(file, Uint8Array.of(0xe0, 0x80));
  assert.equal((await addon.readWorkspaceFile(file, 512)).status, "binary");
  if (process.platform !== "win32") {
    const link = join(directory, "link");
    await symlink(file, link);
    assert.equal((await addon.writeWorkspaceFile(link, "changed")).operation, "write-file");
    assert.deepEqual(await readFile(file), Buffer.from([0xe0, 0x80]));
    const fifo = join(directory, "fifo");
    execFileSync("mkfifo", [fifo]);
    assert.equal((await addon.readWorkspaceFile(fifo, 512)).status, "notFile");
  }
  const nested = join(directory, "new", "file");
  assert.equal((await addon.writeWorkspaceFile(nested, "new")).replaced, false);
  assert.equal(await readFile(nested, "utf8"), "new");
  const folder = join(directory, "folder");
  await mkdir(folder);
  assert.equal((await addon.readWorkspaceFile(folder, 512)).status, "notFile");
  console.log("Native workspace file checks passed");
} finally {
  assert.equal(dirname(resolve(directory)), resolve(tmpdir()));
  assert.ok(basename(directory).startsWith("t3-workspace-io-"));
  await rm(directory, { recursive: true, force: true });
}
