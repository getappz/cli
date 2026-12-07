import * as NodeAssert from "node:assert/strict";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import { NativeSqliteWorker } from "../../../packages/shared/src/nativeSqliteWorker.ts";

const cli = NodePath.resolve(process.argv[2]);
process.env.PATH = "";
const directory = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-query-parity-"));
const reference = new NodeSqlite.DatabaseSync(NodePath.join(directory, "reference.sqlite"));
const native = new NativeSqliteWorker(
  cli,
  NodePath.join(directory, "native.sqlite"),
  "writer",
  false,
);
NodeAssert.default.equal((await NodeEvents.once(native, "message"))[0].type, "ready");
let id = 0;

async function query(sql, params = [], options = {}) {
  const request = {
    id: ++id,
    sql,
    params,
    cached: true,
    values: false,
    raw: false,
    safeIntegers: false,
    savepoints: [],
    ...options,
  };
  const received = new Promise((resolve, reject) => {
    const rows = [];
    let batches = 0;
    const reply = (message) => {
      if (message.id !== request.id) return;
      if (Array.isArray(message.rows)) {
        batches++;
        for (const row of message.rows) rows.push(row);
      }
      if (message.more) return;
      native.off("message", reply);
      if (message.error) reject(Object.assign(new Error(message.error.message), message.error));
      else resolve({ data: Array.isArray(message.rows) ? rows : message.rows, batches });
    };
    native.on("message", reply);
  });
  native.postMessage(request);
  let expected;
  try {
    for (const savepoint of request.savepoints) reference.exec(savepoint);
    const statement = reference.prepare(sql);
    if (statement.columns().length) {
      statement.setReadBigInts(request.safeIntegers);
      statement.setReturnArrays(request.values);
      expected = structuredClone(statement.all(...params));
    } else {
      statement.setReadBigInts(!request.raw || request.safeIntegers);
      const result = statement.run(...params);
      expected = request.raw ? result : [];
    }
  } catch (error) {
    await NodeAssert.default.rejects(received, (actual) => {
      NodeAssert.default.equal(actual.code, error.code);
      NodeAssert.default.equal(actual.errcode, error.errcode);
      return true;
    });
    return;
  }
  const { data, batches } = await received;
  NodeAssert.default.deepEqual(data, expected, sql);
  return batches;
}

try {
  await query("PRAGMA journal_mode=WAL");
  await query("CREATE TABLE rows (id INTEGER PRIMARY KEY, payload BLOB UNIQUE)");
  await query("BEGIN IMMEDIATE");
  await query(
    "INSERT INTO rows VALUES (?,?) RETURNING id, payload",
    [9223372036854775807n, Uint8Array.of(0, 128, 255)],
    { safeIntegers: true },
  );
  await query("SELECT * FROM rows", [], { values: true, safeIntegers: true });
  await query("SELECT * FROM rows");
  await query("UPDATE rows SET id=id WHERE 0", [], { raw: true, safeIntegers: true });
  await query("INSERT INTO rows VALUES(1,?)", [Uint8Array.of(0, 128, 255)]);
  await query("INSERT INTO rows VALUES(2,?)", [new ArrayBuffer(7)], {
    savepoints: ["SAVEPOINT nested"],
  });
  await query("ROLLBACK TO nested");
  await query("COMMIT");
  await query("ALTER TABLE rows ADD COLUMN extra TEXT");
  await query("SELECT * FROM rows", [], { safeIntegers: true });
  await query('SELECT :name AS "__proto__", ? AS same, ? AS same, typeof(?), ?1', [
    { name: "a\0b" },
    "first",
    "last",
    5,
  ]);
  await query("SELECT :first, @second, $third", [
    { first: true, "@second": undefined, $third: -Infinity },
  ]);
  await query("SELECT :x, $x", [{ x: 1 }]);
  await query("SELECT ?", [1n << 70n]);
  await query("SELECT ?", [1, 2]);
  await query("SELECT ?", [Buffer.from("🍐")], { cached: false, values: true });
  await query("SELECT 1 AS n; SELECT 2");
  await query("SELECT 'x;y' AS value; SELECT * FROM missing_table");
  await query("-- nothing to prepare");
  await query("PRAGMA writable_schema=ON");
  await query("PRAGMA writable_schema");
  await query("SELECT * FROM missing_table");
  NodeAssert.default.ok(
    (await query(
      "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<17001) SELECT x FROM n",
    )) > 1,
  );
  NodeAssert.default.ok(
    (await query("SELECT zeroblob(5000000) AS b UNION ALL SELECT zeroblob(5000000)")) > 1,
  );
  const reader = new NativeSqliteWorker(
    cli,
    NodePath.join(directory, "native.sqlite"),
    "reader",
    true,
  );
  NodeAssert.default.equal((await NodeEvents.once(reader, "message"))[0].type, "ready");
  reader.postMessage({
    id: 1,
    sql: "WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM n) SELECT max(x) FROM n",
    params: [],
    savepoints: [],
    cached: false,
    safeIntegers: false,
    raw: false,
    values: false,
  });
  await new Promise((resolve) => setTimeout(resolve, 30));
  await reader.terminate();
  await query("PRAGMA wal_checkpoint(TRUNCATE)");
} finally {
  reference.close();
  const exited = NodeEvents.once(native, "exit");
  native.postMessage({ type: "close" });
  NodeAssert.default.deepEqual(await exited, [0]);
  NodeFS.rmSync(directory, { recursive: true, force: true });
}
