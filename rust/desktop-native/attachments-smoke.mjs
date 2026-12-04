import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";

const assert = NodeAssert;
const { randomUUID } = NodeCrypto;
const { readFile, readdir, rename, unlink, writeFile } = NodeFSP;
const { join } = NodePath;

// A real 1×1 PNG. The fixture has its own fresh base-dir and attachments directory.
const png = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGO44CAAAAMEASF+OJWwAAAAAElFTkSuQmCC",
  "base64",
);

export async function verifyAttachments({ launch, threadId, projectId, home, messages }) {
  const attachmentDir = join(home, "userdata", "attachments");
  const saved = join(home, "userdata", "attachments-test-backup");
  const baseline = await messages(threadId);
  const priorFiles = await readdir(attachmentDir);
  const author = launch(true);
  const reader = launch(false);
  const draft = {
    draftId: randomUUID(),
    text: "Desktop image attachment smoke",
    images: [{ name: "desktop-pixel.png", data: png.toString("base64") }],
  };
  async function send(bridge, value) {
    const requestId = randomUUID();
    bridge.send("send", value, threadId, requestId);
    const result = await bridge.next("sendResult", (event) => event.requestId === requestId);
    assert.equal(result.threadId, threadId);
    return result;
  }
  try {
    for (const [bridge, canUpload] of [
      [author, true],
      [reader, false],
    ]) {
      assert.equal((await bridge.next("ready")).canUpload, canUpload);
      await bridge.next("workspace");
      bridge.send("select", threadId);
      await bridge.next("workspace", (value) => value.selectedThreadId === threadId);
      await bridge.next("approvals", (value) => value.length === 0);
    }
    assert.equal((await send(reader, draft)).ok, false);
    assert.deepEqual(await readdir(attachmentDir), priorFiles);
    assert.deepEqual(await messages(threadId), baseline);

    // Make the server's actual upload fail. Move the isolated directory back even if the check fails.
    await rename(attachmentDir, saved);
    try {
      await writeFile(attachmentDir, "Temporarily block image storage", { flag: "wx" });
      try {
        const failed = await send(author, draft);
        assert.equal(failed.ok, false);
        assert.match(failed.error, /image message was not confirmed/i);
        assert.deepEqual(await messages(threadId), baseline);
      } finally {
        await unlink(attachmentDir);
      }
    } finally {
      await rename(saved, attachmentDir);
    }

    // A deliberate retry uses the same draft identity with a fresh reply correlation.
    const accepted = await send(author, draft);
    assert.equal(accepted.ok, true, accepted.error);
    const projected = (await messages(threadId)).find((message) => message.text === draft.text);
    assert.ok(projected, "the server projection contains the accepted image message");
    assert.equal(projected.role, "user");
    assert.equal(projected.attachments.length, 1);
    const [image] = projected.attachments;
    assert.equal(image.type, "image");
    assert.equal(image.name, draft.images[0].name);
    assert.equal(image.mimeType, "image/png");
    assert.equal(image.sizeBytes, png.length);
    // The server copies a pending upload into its thread claim and sweeps the retry source later.
    const committed = (await readdir(attachmentDir)).filter(
      (file) => file.endsWith(".png") && !file.startsWith("pending-") && !priorFiles.includes(file),
    );
    assert.deepEqual(committed, [`${image.id}.png`]);
    assert.deepEqual(await readFile(join(attachmentDir, committed[0])), png);
    await reader.next("chat", (items) =>
      items.some(
        (item) =>
          item.id === projected.id &&
          item.attachments?.some((attachment) => attachment.id === image.id),
      ),
    );
    const view = async (messageId) => {
      const requestId = randomUUID();
      reader.send("readImage", { messageId, attachmentId: image.id }, threadId, requestId);
      return reader.next("imageResult", (result) => result.requestId === requestId);
    };
    const unseen = await view("message-not-in-transcript");
    assert.ok(unseen.error);
    assert.equal(unseen.data, undefined);
    const loaded = await view(projected.id);
    assert.equal(loaded.error, undefined);
    assert.deepEqual(Buffer.from(loaded.data, "base64"), png);

    author.send("threadOptions", { projectId });
    const options = await author.next("threadOptions", (value) => value.projectId === projectId);
    const model = options.models.find((item) => item.instanceId === "native-replay");
    assert.ok(model, "fixture advertises Replay");
    const launchDraft = {
      projectId,
      requestId: randomUUID(),
      instanceId: model.instanceId,
      model: model.model,
      prompt: "",
      images: draft.images,
    };
    author.send("createThread", launchDraft);
    const created = await author.next(
      "threadCreated",
      (value) => value.requestId === launchDraft.requestId,
    );
    assert.ok(created.threadId, created.error);
    assert.equal(created.projectId, projectId);
    const firstMessages = await messages(created.threadId);
    const initial = firstMessages.find((message) => message.role === "user");
    assert.ok(initial);
    assert.match(initial.text, /User attached one or more files/);
    assert.equal(initial.attachments.length, 1);
    assert.equal(initial.attachments[0].name, draft.images[0].name);
    assert.equal(initial.attachments[0].sizeBytes, png.length);
  } finally {
    await Promise.all([reader.stop(), author.stop()]);
  }
}
