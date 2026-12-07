import type { TraceSink } from "@t3tools/shared/observability";
import * as Context from "effect/Context";
import * as Schema from "effect/Schema";
// @effect-diagnostics-next-line nodeBuiltinImport:off -- libuv exposes the inherited descriptor as a Node stream.
import type * as NodeStream from "node:stream";

export class NativeHttpTrace extends Context.Service<NativeHttpTrace, Pick<TraceSink, "push">>()(
  "t3/observability/NativeHttpTrace",
) {}

const trace = Schema.Struct({
  traceId: Schema.String.check(Schema.isPattern(/^[a-f0-9]{32}$/)),
  spanId: Schema.String.check(Schema.isPattern(/^[a-f0-9]{16}$/)),
  start: Schema.String.check(Schema.isPattern(/^\d{1,20}$/)),
  end: Schema.String.check(Schema.isPattern(/^\d{1,20}$/)),
  path: Schema.Literals([
    "/api/auth/websocket-ticket",
    "/api/auth/websocket-ticket/rpc",
    "/api/auth/websocket-ticket/media",
    "/ws",
  ]),
  status: Schema.Literals([401, 426]),
});

const decode = Schema.decodeUnknownSync(
  Schema.fromJsonString(Schema.Array(trace).check(Schema.isMaxLength(64))),
);

// A separate inherited stream carries bounded batches. Closing it disables the native path.
export function collectNativeHttpTraces(
  stream: NodeStream.Readable,
  sink: Pick<TraceSink, "push">,
) {
  let partial = "";
  stream.setEncoding("utf8");
  stream.on("error", () => stream.destroy());
  stream.on("data", (chunk: string) => {
    const lines = (partial + chunk).split("\n");
    partial = lines.pop() ?? "";
    try {
      if (partial.length > 32_768) throw new Error("Oversized native trace batch");
      for (const line of lines) {
        if (line.length > 32_768) throw new Error("Oversized native trace batch");
        for (const span of decode(line)) {
          const method = span.path === "/ws" ? "GET" : "POST";
          sink.push({
            type: "effect-span",
            name: method,
            kind: "server",
            traceId: span.traceId,
            spanId: span.spanId,
            sampled: true,
            startTimeUnixNano: span.start,
            endTimeUnixNano: span.end,
            durationMs: Number(BigInt(span.end) - BigInt(span.start)) / 1e6,
            // Only canonical paths cross the process boundary. Queries and headers can hold credentials.
            attributes: {
              "http.request.method": method,
              "url.path": span.path,
              "http.route": span.path,
              "http.response.status_code": span.status,
            },
            events: [],
            links: [],
            exit: { _tag: "Success" },
          });
        }
      }
    } catch {
      stream.destroy();
    }
  });
}
