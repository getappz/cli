import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { readImage } from "./image-preview.mjs";
import { transcriptStream } from "./transcript.mjs";

const assert = NodeAssert;
const { test } = NodeTest;
const sample = Buffer.from("89504e470d0a1a0a", "hex");
const image = {
  id: "locked-id",
  name: "image.png",
  mimeType: "image/png",
  sizeBytes: sample.length,
};

function arrange(overrides) {
  const calls = [];
  const request = (options) =>
    readImage({
      origin: "https://server.example.test",
      signal: new AbortController().signal,
      image,
      rpc: async (method, input) => {
        calls.push({ method, input });
        return { relativeUrl: "/api/assets/signed-ticket/image.png" };
      },
      transport: async (url, opts) => {
        calls.push({ url: url.href, opts });
        return new Response(sample);
      },
      ...overrides,
      ...options,
    });
  return { calls, request };
}

test("reads a transcript attachment through a same-origin signed asset without a bearer", async () => {
  const { request, calls } = arrange();
  assert.equal(await request(), sample.toString("base64"));
  assert.deepEqual(calls[0], {
    method: "assets.createUrl",
    input: { resource: { _tag: "attachment", attachmentId: image.id, disposition: "inline" } },
  });
  assert.equal(calls[1].url, "https://server.example.test/api/assets/signed-ticket/image.png");
  assert.equal(calls[1].opts.redirect, "error");
  assert.equal(calls[1].opts.headers, undefined);
});

test("rejects missing, unsupported, foreign and oversized image reads", async () => {
  const { request, calls } = arrange();
  await assert.rejects(request({ image: undefined }), /unavailable/);
  await assert.rejects(request({ image: { ...image, mimeType: "image/svg+xml" } }), /unavailable/);
  for (const relativeUrl of ["https://foreign.example/image.png", "/api/assets/signed/%2e%2e"]) {
    await assert.rejects(request({ rpc: async () => ({ relativeUrl }) }), /Invalid asset URL/);
  }
  assert.deepEqual(calls, []);
  await assert.rejects(
    request({
      transport: async () => new Response(Buffer.concat([sample, sample])),
    }),
    /exceeds/,
  );
});

test("attachment changes follow the selected transcript projection even when text does not change", async () => {
  const abort = new AbortController();
  const sent = [];
  const receive = transcriptStream("selected-thread", abort.signal, (rows) => sent.push(rows));
  const message = { id: "message", role: "user", text: "Unchanged", streaming: false };
  receive({
    kind: "snapshot",
    snapshotSequence: 1,
    projection: { thread: { id: "selected-thread" }, messages: [message] },
  });
  await Promise.resolve();
  const event = {
    threadId: "selected-thread",
    type: "message.updated",
    payload: { ...message, attachments: [{ ...image, type: "image" }] },
  };
  receive({ kind: "event", sequence: 2, event });
  await Promise.resolve();
  assert.deepEqual(receive.image(message.id, image.id), image);
  assert.deepEqual(sent.at(-1)[0].attachments, [image]);
  assert.equal(receive.image("other-message", image.id), undefined);
  receive({ kind: "event", sequence: 3, event: { ...event, payload: message } });
  await Promise.resolve();
  assert.equal(receive.image(message.id, image.id), undefined);
  assert.equal(sent.at(-1)[0].attachments, undefined);
});
