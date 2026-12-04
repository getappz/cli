import {
  PROVIDER_SEND_TURN_MAX_ATTACHMENTS,
  PROVIDER_SEND_TURN_MAX_IMAGE_BYTES,
} from "../../packages/contracts/src/chatAttachment.ts";
import { ATTACHMENT_ONLY_BOOTSTRAP_PROMPT } from "../../packages/shared/src/composerContextReferences.ts";

export const imageMessageText = (text) => text.trim() || ATTACHMENT_ONLY_BOOTSTRAP_PROMPT;

const MAX_TOTAL_BYTES = 80 * 1024 * 1024;
const uploadPath = /^\/api\/attachments\/upload\/(?!\.{1,2}$)[\w.-]+$/u;

function imageType(bytes) {
  if (bytes.subarray(0, 8).toString("hex") === "89504e470d0a1a0a") return "image/png";
  if (bytes.subarray(0, 3).toString("hex") === "ffd8ff") return "image/jpeg";
  if (["GIF87a", "GIF89a"].includes(bytes.subarray(0, 6).toString("ascii"))) return "image/gif";
  if (bytes.toString("latin1", 0, 4) === "RIFF" && bytes.toString("latin1", 8, 12) === "WEBP")
    return "image/webp";
  return null;
}

export function checkedImages(value) {
  if (!Array.isArray(value) || !value.length || value.length > PROVIDER_SEND_TURN_MAX_ATTACHMENTS)
    throw Error("Invalid number of images.");
  let total = 0;
  return value.map(({ name, data }) => {
    if (typeof name !== "string" || name.trim() !== name || !name.length || name.length > 255)
      throw Error("Invalid image filename.");
    if (
      typeof data !== "string" ||
      data.length > Math.ceil(PROVIDER_SEND_TURN_MAX_IMAGE_BYTES / 3) * 4
    )
      throw Error("An image exceeds the 10 MiB limit.");
    const bytes = Buffer.from(data, "base64");
    total += bytes.length;
    if (
      data !== bytes.toString("base64") ||
      bytes.length > PROVIDER_SEND_TURN_MAX_IMAGE_BYTES ||
      total > MAX_TOTAL_BYTES
    )
      throw Error("Images exceed the upload limits or contain invalid data.");
    const mimeType = imageType(bytes);
    if (!mimeType) throw Error("Choose a PNG, JPEG, GIF, or WebP image.");
    return { metadata: { type: "image", name, mimeType, sizeBytes: bytes.length }, bytes };
  });
}

export async function uploadImages(
  { checked, rpc, origin, guard = () => {}, transport = fetch },
  dispatch,
) {
  const attachments = [];
  let dispatchStarted = false;
  try {
    for (const { metadata, bytes } of checked) {
      const { attachmentId, relativeUrl } = await rpc("attachments.createUploadUrl", metadata);
      attachments.push({ ...metadata, id: attachmentId });
      if (typeof relativeUrl !== "string" || !uploadPath.test(relativeUrl))
        throw Error("The server returned an invalid image upload URL.");
      const result = await transport(new URL(relativeUrl, origin), {
        method: "POST",
        headers: { "Content-Type": metadata.mimeType },
        body: bytes,
        redirect: "error",
        signal: AbortSignal.timeout(30_000),
      });
      if (!result.ok) throw Error("Image upload failed.");
    }
    guard();
    dispatchStarted = true;
    return await dispatch(attachments);
  } catch (error) {
    if (!dispatchStarted)
      await Promise.allSettled(
        attachments.map(({ id }) => rpc("attachments.delete", { attachmentId: id })),
      );
    throw error;
  }
}

export async function sendWithImages({
  value,
  threadId,
  rpc,
  origin,
  canOperate,
  guard,
  transport = fetch,
}) {
  if (!canOperate) throw Error("This session cannot send images.");
  const { text, images, draftId } = value;
  if (typeof text !== "string" || typeof draftId !== "string" || !/^[\w-]{1,128}$/u.test(draftId))
    throw Error("Invalid image message.");
  const checked = checkedImages(images);
  return uploadImages({ checked, rpc, origin, guard, transport }, (attachments) => {
    return rpc("orchestration.dispatchCommand", {
      type: "message.dispatch",
      commandId: `native-image-command-${draftId}`,
      threadId,
      messageId: `native-image-message-${draftId}`,
      text: imageMessageText(text),
      attachments,
      dispatchMode: { type: "queue_after_active" },
      createdBy: "user",
      creationSource: "server",
    });
  });
}
