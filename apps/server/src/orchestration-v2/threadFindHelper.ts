// The Rust server runs this under Node for in-thread find, so match positions come from the
// markdown pipeline clients highlight with. Newline-delimited JSON on stdin and stdout.
import * as NodeReadline from "node:readline";

import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import {
  OrchestrationV2SearchThreadInput,
  OrchestrationV2SearchThreadResult,
} from "@t3tools/contracts";
import * as NodeSqliteClient from "@t3tools/shared/nodeSqliteClient";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as ManagedRuntime from "effect/ManagedRuntime";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";

import * as ProjectionStore from "./ProjectionStore.ts";

const Request = Schema.Struct({
  id: Schema.Number,
  // Absent to cancel the request with this id.
  input: Schema.optionalKey(Schema.Unknown),
});
const decodeRequest = Schema.decodeUnknownSync(Schema.fromJsonString(Request));
const decodeInput = Schema.decodeUnknownEffect(OrchestrationV2SearchThreadInput);
const encodeResult = Schema.encodeEffect(OrchestrationV2SearchThreadResult);

const runtime = ManagedRuntime.make(
  ProjectionStore.layer.pipe(
    Layer.provide(NodeSqliteClient.layer({ filename: process.argv[2]!, readonly: true })),
    Layer.provide(NodeCrypto.layerDigest),
  ),
);
const running = new Map<number, AbortController>();
const send = (message: object) => process.stdout.write(`${JSON.stringify(message)}\n`);

const search = Effect.fn("ThreadFindHelper.search")(function* (id: number, input: unknown) {
  const store = yield* ProjectionStore.ProjectionStoreV2;
  yield* store
    .searchThreadStream(yield* decodeInput(input))
    .pipe(
      Stream.runForEach((result) =>
        encodeResult(result).pipe(Effect.map((frame) => send({ id, frame }))),
      ),
    );
});

for await (const line of NodeReadline.createInterface({ input: process.stdin })) {
  const { id, input } = decodeRequest(line);
  if (input === undefined) {
    running.get(id)?.abort();
    continue;
  }
  const abort = new AbortController();
  running.set(id, abort);
  void runtime
    .runPromise(search(id, input), { signal: abort.signal })
    .then(
      () => send({ id, done: true }),
      (error: unknown) => send({ id, error: String(error) }),
    )
    .finally(() => running.delete(id));
}
await runtime.dispose();
