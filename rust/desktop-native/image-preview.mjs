import {
  PROVIDER_SEND_TURN_MAX_IMAGE_BYTES,
  PROVIDER_SEND_TURN_SUPPORTED_IMAGE_MIME_TYPES,
} from "../../packages/contracts/src/chatAttachment.ts";

const path = /^\/api\/assets\/(?!\.{1,2}\/)[\w.-]+\/(?!(?:\.|%2[eE]){1,2}$)[^/\\?#\s]+$/u;

export async function readImage({ image, rpc, origin, signal, transport = fetch }) {
  if (
    !image ||
    !PROVIDER_SEND_TURN_SUPPORTED_IMAGE_MIME_TYPES.includes(image.mimeType) ||
    !Number.isSafeInteger(image.sizeBytes) ||
    image.sizeBytes < 0 ||
    image.sizeBytes > PROVIDER_SEND_TURN_MAX_IMAGE_BYTES
  ) {
    throw Error("Image unavailable.");
  }
  const { relativeUrl } = await rpc("assets.createUrl", {
    resource: { _tag: "attachment", attachmentId: image.id, disposition: "inline" },
  });
  if (typeof relativeUrl !== "string" || relativeUrl.length > 4096 || !path.test(relativeUrl))
    throw Error("Invalid asset URL.");
  const url = new URL(relativeUrl, origin);
  if (url.origin !== new URL(origin).origin || !url.pathname.startsWith("/api/assets/"))
    throw Error("Invalid asset origin.");
  const response = await transport(url, {
    redirect: "error",
    signal: AbortSignal.any([signal, AbortSignal.timeout(15_000)]),
  });
  if (!response.ok || !response.body) {
    await response.body?.cancel();
    throw Error("Could not retrieve the image.");
  }
  const limit = image.sizeBytes || PROVIDER_SEND_TURN_MAX_IMAGE_BYTES;
  const chunks = [];
  let size = 0;
  const reader = response.body.getReader();
  try {
    if (Number(response.headers.get("Content-Length")) > limit)
      throw Error("Image exceeds the expected size.");
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      size += value.byteLength;
      if (size > limit) throw Error("Image exceeds the expected size.");
      chunks.push(value);
    }
  } finally {
    await reader.cancel().catch(() => {});
  }
  if (!size || (image.sizeBytes > 0 && size !== image.sizeBytes)) throw Error("Incomplete image.");
  signal.throwIfAborted();
  return Buffer.concat(chunks, size).toString("base64");
}
