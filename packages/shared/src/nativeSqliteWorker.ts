// @effect-diagnostics nodeBuiltinImport:off -- The SQLite transport uses dedicated process pipes.
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeNet from "node:net";

interface Query {
  readonly id: number;
  readonly sql: string;
  readonly params: ReadonlyArray<unknown>;
  readonly savepoints: ReadonlyArray<string>;
  readonly safeIntegers: boolean;
  readonly values: boolean;
  readonly raw: boolean;
  readonly cached: boolean;
}

function encode(query: Query): Buffer {
  const parts: Buffer[] = [];
  const byte = (n: number) => parts.push(Buffer.from([n]));
  const u32 = (n: number) => {
    const b = Buffer.allocUnsafe(4);
    b.writeUInt32LE(n);
    parts.push(b);
  };
  const sized = (b: Buffer) => {
    u32(b.length);
    parts.push(b);
  };
  const text = (s: string) => sized(Buffer.from(s));
  const scalar = (v: unknown, index: number) => {
    if (v === null || v === undefined) {
      byte(0);
      return;
    }
    if (typeof v === "number") {
      byte(1);
      const b = Buffer.allocUnsafe(8);
      b.writeDoubleLE(v);
      parts.push(b);
      return;
    }
    if (typeof v === "bigint" || typeof v === "boolean") {
      const number = BigInt(v);
      if (BigInt.asIntN(64, number) !== number)
        throw Object.assign(new RangeError("BigInt value is too large to bind."), {
          code: "ERR_INVALID_ARG_VALUE",
        });
      byte(2);
      const b = Buffer.allocUnsafe(8);
      b.writeBigInt64LE(number);
      parts.push(b);
      return;
    }
    if (typeof v === "string") {
      byte(3);
      text(v);
      return;
    }
    if (ArrayBuffer.isView(v)) {
      byte(4);
      sized(Buffer.from(v.buffer, v.byteOffset, v.byteLength));
      return;
    }
    if (v instanceof ArrayBuffer || v instanceof SharedArrayBuffer) {
      byte(4);
      sized(Buffer.from(v));
      return;
    }
    throw Object.assign(
      new TypeError(`Provided value cannot be bound to SQLite parameter ${index}.`),
      { code: "ERR_INVALID_ARG_TYPE" },
    );
  };
  u32(query.id);
  byte(
    Number(query.safeIntegers) |
      (Number(query.values) << 1) |
      (Number(query.raw) << 2) |
      (Number(query.cached) << 3),
  );
  text(query.sql);
  u32(query.savepoints.length);
  for (const sql of query.savepoints) text(sql);
  u32(query.params.length);
  for (const [index, v] of query.params.entries()) {
    if (
      index === 0 &&
      v !== null &&
      typeof v === "object" &&
      !ArrayBuffer.isView(v) &&
      !(v instanceof ArrayBuffer) &&
      !(v instanceof SharedArrayBuffer)
    ) {
      const entries = Object.entries(v);
      byte(5);
      u32(entries.length);
      for (const [key, value] of entries) {
        text(key);
        scalar(value, index + 1);
      }
    } else scalar(v, index + 1);
  }
  const length = parts.reduce((n, p) => n + p.length, 0);
  const header = Buffer.allocUnsafe(4);
  header.writeUInt32LE(length);
  return Buffer.concat([header, ...parts], length + 4);
}

function decode(body: Buffer) {
  let offset = 0;
  const byte = () => body.readUInt8(offset++);
  const u32 = () => {
    const n = body.readUInt32LE(offset);
    offset += 4;
    return n;
  };
  const data = () => {
    const n = u32();
    const start = offset;
    offset += n;
    if (offset > body.length) throw new Error("Truncated SQLite reply");
    return body.subarray(start, offset);
  };
  const cell = () => {
    switch (byte()) {
      case 0:
        return null;
      case 1: {
        const n = body.readDoubleLE(offset);
        offset += 8;
        return n;
      }
      case 2: {
        const n = body.readBigInt64LE(offset);
        offset += 8;
        return n;
      }
      case 3:
        return data().toString("utf8");
      case 4:
        return new Uint8Array(data());
      default:
        throw new Error("Invalid SQLite column value");
    }
  };
  const type = byte();
  if (type === 0) return JSON.parse(body.toString("utf8", offset));
  const id = u32();
  if (type === 2) return { id, rows: { changes: cell(), lastInsertRowid: cell() } };
  if (type !== 1) throw new Error("Unknown SQLite message");
  const flags = byte();
  const width = u32();
  if (!width) throw new Error("Missing SQLite columns");
  const names = Array.from({ length: width }, () => data().toString("utf8"));
  const rows = [];
  while (offset < body.length) {
    const values = names.map(cell);
    rows.push(flags & 2 ? values : Object.fromEntries(names.map((name, i) => [name, values[i]])));
  }
  return { id, rows, more: Boolean(flags & 1) };
}

export class NativeSqliteWorker extends NodeEvents.EventEmitter {
  private readonly child;
  private readonly exited: Promise<number>;

  constructor(
    cli: string,
    filename: string,
    role: "reader" | "writer",
    readOnly: boolean,
    busyTimeoutMs?: number,
  ) {
    super();
    this.child = NodeChildProcess.spawn(
      cli,
      [
        "__sqlite-worker",
        filename,
        role === "writer" && readOnly ? "readonly-writer" : role,
        ...(busyTimeoutMs === undefined ? [] : [String(busyTimeoutMs)]),
      ],
      {
        stdio: ["pipe", "pipe", "inherit"],
        windowsHide: true,
      },
    );
    // Frames can span pipe chunks. Copy each byte once, including multi-megabyte blobs.
    const header = Buffer.allocUnsafe(4);
    let buffer = header;
    let filled = 0;
    this.child.stdout.on("data", (chunk: Buffer) => {
      try {
        let start = 0;
        while (start < chunk.length) {
          const n = chunk.copy(buffer, filled, start, start + buffer.length - filled);
          filled += n;
          start += n;
          if (filled !== buffer.length) continue;
          if (buffer === header) {
            const size = header.readUInt32LE();
            if (!size) throw new Error("Empty SQLite frame");
            buffer = Buffer.allocUnsafe(size);
          } else {
            this.emit("message", decode(buffer));
            buffer = header;
          }
          filled = 0;
        }
      } catch (error) {
        this.emit("error", error);
        this.child.kill("SIGKILL");
      }
    });
    this.child.on("error", (error) => this.emit("error", error));
    this.child.stdin.on("error", (error) => this.emit("error", error));
    this.exited = new Promise((resolve) =>
      this.child.once("close", (code) => {
        this.emit("exit", code ?? 1);
        resolve(code ?? 1);
      }),
    );
  }

  postMessage(message: Query | { readonly type: "close" }) {
    if ("type" in message) {
      this.child.stdin.end(Buffer.alloc(4));
      return;
    }
    try {
      this.child.stdin.write(encode(message));
    } catch (cause) {
      const error = cause instanceof Error ? cause : new Error(String(cause));
      queueMicrotask(() =>
        this.emit("message", {
          id: message.id,
          error: {
            operation: "execute",
            message: error.message,
            code: "code" in error ? error.code : undefined,
          },
        }),
      );
    }
  }
  ref() {
    this.child.ref();
    for (const stream of [this.child.stdout, this.child.stdin])
      if (stream instanceof NodeNet.Socket) stream.ref();
  }
  unref() {
    this.child.unref();
    for (const stream of [this.child.stdout, this.child.stdin])
      if (stream instanceof NodeNet.Socket) stream.unref();
  }
  terminate() {
    this.child.kill("SIGKILL");
    return this.exited;
  }
}
