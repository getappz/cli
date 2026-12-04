import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { sendWithImages } from "./attachments.mjs";

const png = Buffer.from("89504e470d0a1a0a", "hex");
const webp = Buffer.from("RIFF....WEBP");
const attachment = { name: "image.png", data: png.toString("base64") };
const threadId = "existing-thread";
const origin = "https://test.example.dev";

function arrangement({
  uploadUrl = "/api/attachments/upload/signed-1",
  guard = () => {},
  uploadOk = true,
  rpcFailure = false,
} = {}) {
  const calls = [];
  const transfers = [];
  const rpc = async (method, payload) => {
    calls.push({ method, payload });
    if (method === "attachments.createUploadUrl")
      return { attachmentId: `image-${calls.length}`, relativeUrl: uploadUrl };
    if (method === "orchestration.dispatchCommand" && rpcFailure)
      throw Error("Unconfirmed dispatch.");
  };
  const send = (overrides) =>
    sendWithImages({
      threadId,
      origin,
      canOperate: true,
      value: { text: "", draftId: "draft-unique", images: [attachment] },
      guard,
      rpc,
      transport: async (url, options) => {
        transfers.push({ url, options });
        return { ok: uploadOk };
      },
      ...overrides,
    });
  return { calls, transfers, send };
}

NodeTest.test(
  "native attachments use same-origin signed uploads and dispatch only durable metadata",
  async () => {
    const { calls, transfers, send } = arrangement();
    await send({
      value: {
        text: "",
        draftId: "draft-unique",
        images: [attachment, { name: "pasted.webp", data: webp.toString("base64") }],
      },
    });
    NodeAssert.deepEqual(
      calls.map(({ method }) => method),
      [
        "attachments.createUploadUrl",
        "attachments.createUploadUrl",
        "orchestration.dispatchCommand",
      ],
    );
    NodeAssert.deepEqual(transfers[0].options.body, png);
    NodeAssert.equal(transfers[0].url.origin, origin);
    NodeAssert.equal(transfers[0].options.redirect, "error");
    NodeAssert.equal(transfers[0].options.method, "POST");
    NodeAssert.equal(transfers[0].options.headers["Content-Type"], "image/png");
    const message = calls.at(-1).payload;
    NodeAssert.equal(message.threadId, threadId);
    NodeAssert.equal(message.commandId, "native-image-command-draft-unique");
    NodeAssert.equal(message.messageId, "native-image-message-draft-unique");
    NodeAssert.equal(
      message.text,
      "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]",
    );
    NodeAssert.deepEqual(message.attachments, [
      {
        type: "image",
        name: "image.png",
        mimeType: "image/png",
        sizeBytes: png.length,
        id: "image-1",
      },
      {
        type: "image",
        name: "pasted.webp",
        mimeType: "image/webp",
        sizeBytes: webp.length,
        id: "image-2",
      },
    ]);
  },
);

NodeTest.test(
  "rejects readonly sessions, unsupported images and excessive counts before minting",
  async () => {
    const { calls, transfers, send } = arrangement();
    await NodeAssert.rejects(send({ canOperate: false }), /cannot send/);
    await NodeAssert.rejects(
      send({ value: { text: "", draftId: "x", images: [{ name: "fake.png", data: "aGVsbG8=" }] } }),
      /Choose/,
    );
    await NodeAssert.rejects(
      send({
        value: {
          text: "",
          draftId: "x",
          images: Array.from({ length: 101 }, () => ({ ...attachment })),
        },
      }),
      /number/,
    );
    NodeAssert.deepEqual(calls, []);
    NodeAssert.deepEqual(transfers, []);
  },
);

NodeTest.test(
  "drops pending uploads on failed transfer, rejected URL or changed thread",
  async () => {
    for (const options of [
      { uploadUrl: "https://other.example/upload" },
      { uploadUrl: "/api/attachments/upload/.." },
      { uploadOk: false },
      {
        guard: () => {
          throw Error("Selected thread changed.");
        },
      },
    ]) {
      const { calls, send } = arrangement(options);
      await NodeAssert.rejects(send());
      NodeAssert.deepEqual(calls, [
        {
          method: "attachments.createUploadUrl",
          payload: {
            name: "image.png",
            type: "image",
            mimeType: "image/png",
            sizeBytes: png.length,
          },
        },
        { method: "attachments.delete", payload: { attachmentId: "image-1" } },
      ]);
    }
  },
);

NodeTest.test(
  "preserves upload referenced by an uncertain dispatch and retries its command identity",
  async () => {
    const { calls, send } = arrangement({ rpcFailure: true });
    await NodeAssert.rejects(send());
    await NodeAssert.rejects(send());
    NodeAssert.deepEqual(
      calls.map(({ method }) => method),
      [
        "attachments.createUploadUrl",
        "orchestration.dispatchCommand",
        "attachments.createUploadUrl",
        "orchestration.dispatchCommand",
      ],
    );
    NodeAssert.equal(calls[1].payload.commandId, calls[3].payload.commandId);
    NodeAssert.equal(calls[1].payload.messageId, calls[3].payload.messageId);
  },
);
