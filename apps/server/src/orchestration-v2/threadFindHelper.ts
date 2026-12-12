// The Rust server runs this under Node for reads it does not port: in-thread find, so match
// positions come from the markdown pipeline clients highlight with, and a native subagent's
// recorded children. Newline-delimited JSON on stdin and stdout.
import * as NodeReadline from "node:readline";

import * as NodeCrypto from "@effect/platform-node/NodeCrypto";
import * as NodePathService from "@effect/platform-node/NodePath";
import {
  OrchestrationV2GetNativeChildWorkInput,
  OrchestrationV2GetNativeChildWorkResult,
  OrchestrationV2SearchThreadInput,
  OrchestrationV2SearchThreadResult,
} from "@t3tools/contracts";
import * as NodeSqliteClient from "@t3tools/shared/nodeSqliteClient";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as ManagedRuntime from "effect/ManagedRuntime";
import * as Path from "effect/Path";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";

import * as ProjectionStore from "./ProjectionStore.ts";
import { readNativeChildWork } from "./readNativeChildWork.ts";

const Request = Schema.Struct({
  id: Schema.Number,
  // Absent for in-thread find.
  method: Schema.optionalKey(Schema.Literal("nativeChildWork")),
  // Absent to cancel the request with this id.
  input: Schema.optionalKey(Schema.Unknown),
});
const decodeRequest = Schema.decodeUnknownSync(Schema.fromJsonString(Request));
const decodeInput = Schema.decodeUnknownEffect(OrchestrationV2SearchThreadInput);
const encodeResult = Schema.encodeEffect(OrchestrationV2SearchThreadResult);
const decodeChildInput = Schema.decodeUnknownEffect(OrchestrationV2GetNativeChildWorkInput);
const encodeChildResult = Schema.encodeEffect(OrchestrationV2GetNativeChildWorkResult);

// The database sits in the state directory, beside the providers' native records.
const database = process.argv[2]!;
const runtime = ManagedRuntime.make(
  Layer.mergeAll(
    ProjectionStore.layer.pipe(
      Layer.provide(NodeSqliteClient.layer({ filename: database, readonly: true })),
      Layer.provide(NodeCrypto.layerDigest),
    ),
    NodeCrypto.layerDigest,
    NodePathService.layer,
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

const childWork = Effect.fn("ThreadFindHelper.childWork")(function* (id: number, input: unknown) {
  const store = yield* ProjectionStore.ProjectionStoreV2;
  const result = yield* readNativeChildWork(
    yield* decodeChildInput(input),
    (yield* Path.Path).dirname(database),
    store.getThreadRecords,
  );
  send({ id, frame: yield* encodeChildResult(result) });
});

for await (const line of NodeReadline.createInterface({ input: process.stdin })) {
  const { id, method, input } = decodeRequest(line);
  if (input === undefined) {
    running.get(id)?.abort();
    continue;
  }
  const abort = new AbortController();
  running.set(id, abort);
  void runtime
    .runPromise(method === undefined ? search(id, input) : childWork(id, input), {
      signal: abort.signal,
    })
    .then(
      () => send({ id, done: true }),
      (error: unknown) => send({ id, error: String(error) }),
    )
    .finally(() => running.delete(id));
}
await runtime.dispose();
