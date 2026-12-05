import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { setTimeout } from "node:timers/promises";
import { holdOwnership, probeOwnership } from "../../../apps/server/src/nativeOwnership.ts";

const cli = resolve(process.argv[2]);
const root = mkdtempSync(join(tmpdir(), "t3-owner-parity-"));
const file = join(root, "server-owner.sqlite");
const busy = (err) => err.errcode === 5;
try {
  assert.equal(probeOwnership(cli, file), false);
  const original = new DatabaseSync(file);
  try {
    original.exec("BEGIN EXCLUSIVE");
    assert.equal(probeOwnership(cli, file), true);
    await assert.rejects(holdOwnership(cli, file), busy);
    original.exec("ROLLBACK");
    const close = await holdOwnership(cli, file);
    try {
      assert.throws(() => original.exec("BEGIN EXCLUSIVE"), busy);
      assert.equal(probeOwnership(cli, file), true);
    } finally {
      await close();
    }
    original.exec("BEGIN EXCLUSIVE; ROLLBACK");
  } finally {
    original.close();
  }

  const helper = new URL("../../../apps/server/src/nativeOwnership.ts", import.meta.url);
  const host = spawn(
    process.execPath,
    [
      "--import",
      new URL("./forbid-node-sqlite.mjs", import.meta.url).href,
      "--input-type=module",
      "-e",
      `const {holdOwnership} = await import(${JSON.stringify(helper.href)});
      await holdOwnership(process.argv[1],process.argv[2]); console.log('ready'); setInterval(()=>{},60000);`,
      cli,
      file,
    ],
    { stdio: ["ignore", "pipe", "inherit"], windowsHide: true },
  );
  try {
    assert.match(String((await once(host.stdout, "data"))[0]), /ready/);
    assert.equal(probeOwnership(cli, file), true);
  } finally {
    const stopped = once(host, "close");
    host.kill("SIGKILL");
    await stopped;
  }
  for (let i = 0; i < 30 && probeOwnership(cli, file); i++) await setTimeout(30);
  assert.equal(probeOwnership(cli, file), false);
  await (
    await holdOwnership(cli, file)
  )();
} finally {
  rmSync(root, { recursive: true, force: true });
}
