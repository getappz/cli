import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";
import { holdOwnership, probeOwnership } from "../../../apps/server/src/nativeOwnership.ts";

const cli = NodePath.resolve(process.argv[2]);
const root = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-owner-parity-"));
const file = NodePath.join(root, "server-owner.sqlite");
const busy = (err) => err.errcode === 5;
try {
  NodeAssert.default.equal(probeOwnership(cli, file), false);
  const original = new NodeSqlite.DatabaseSync(file);
  try {
    original.exec("BEGIN EXCLUSIVE");
    NodeAssert.default.equal(probeOwnership(cli, file), true);
    await NodeAssert.default.rejects(holdOwnership(cli, file), busy);
    original.exec("ROLLBACK");
    const close = await holdOwnership(cli, file);
    try {
      NodeAssert.default.throws(() => original.exec("BEGIN EXCLUSIVE"), busy);
      NodeAssert.default.equal(probeOwnership(cli, file), true);
    } finally {
      await close();
    }
    original.exec("BEGIN EXCLUSIVE; ROLLBACK");
  } finally {
    original.close();
  }

  const helper = new URL("../../../apps/server/src/nativeOwnership.ts", import.meta.url);
  const host = NodeChildProcess.spawn(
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
    NodeAssert.default.match(String((await NodeEvents.once(host.stdout, "data"))[0]), /ready/);
    NodeAssert.default.equal(probeOwnership(cli, file), true);
  } finally {
    const stopped = NodeEvents.once(host, "close");
    host.kill("SIGKILL");
    await stopped;
  }
  for (let i = 0; i < 30 && probeOwnership(cli, file); i++) await NodeTimersPromises.setTimeout(30);
  NodeAssert.default.equal(probeOwnership(cli, file), false);
  await (
    await holdOwnership(cli, file)
  )();
} finally {
  NodeFS.rmSync(root, { recursive: true, force: true });
}
