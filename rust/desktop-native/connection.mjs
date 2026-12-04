import { createHash } from "node:crypto";
import * as NodeEvents from "node:events";

export function composerDraftScope(origin, session, localHome) {
  if (session?.authenticated !== true) return null;
  const identity = localHome
    ? ["managed", localHome]
    : typeof session.sessionId === "string" && session.sessionId.trim()
      ? ["remote", new URL(origin).origin, session.sessionId]
      : null;
  return identity
    ? createHash("sha256")
        .update(JSON.stringify(["t3-native/composer-drafts/v1", ...identity]))
        .digest("hex")
    : null;
}

export function existingConnection(env) {
  const { T3_NATIVE_SERVER_URL: raw, T3_NATIVE_SESSION_TOKEN: token } = env;
  if (raw === undefined && token === undefined) return null;
  if (!raw || !token?.trim())
    throw Error("Set both T3_NATIVE_SERVER_URL and T3_NATIVE_SESSION_TOKEN");
  if (/[^!-~]/.test(token.trim())) throw Error("Invalid session token format");
  let url;
  try {
    url = new URL(raw);
  } catch {
    throw Error("Invalid T3_NATIVE_SERVER_URL");
  }
  const loopback = ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
  if (
    (url.protocol !== "https:" && !(loopback && url.protocol === "http:")) ||
    url.username ||
    url.password ||
    url.pathname !== "/" ||
    url.search ||
    url.hash
  ) {
    throw Error("Use an HTTPS origin or a loopback HTTP origin for T3_NATIVE_SERVER_URL");
  }
  return { origin: url.origin, headers: { authorization: "Bearer " + token.trim() } };
}

export function http(origin, headers) {
  return async (path, body) => {
    const res = await fetch(origin + path, {
      method: body === undefined ? "GET" : "POST",
      redirect: "error",
      headers: {
        "x-t3-orchestration-protocol": "2",
        ...headers,
        ...(body === undefined ? {} : { "content-type": "application/json" }),
      },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(15000),
    });
    if (!res.ok) throw Error(path + " returned HTTP " + res.status);
    return res;
  };
}

export async function openRpc(origin, request, disconnected) {
  const { ticket } = await (await request("/api/auth/websocket-ticket/rpc", {})).json();
  const url = new URL("/ws", origin);
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
  url.searchParams.set("orchestrationProtocol", "2");
  url.searchParams.set("wsTicket", ticket);
  const ws = new WebSocket(url);
  try {
    await NodeEvents.once(ws, "open", { signal: AbortSignal.timeout(15000) });
  } catch {
    ws.close();
    throw Error("WebSocket connection failed");
  }
  let seq = 0;
  const pending = new Map();
  ws.onmessage = ({ data }) => {
    const msg = JSON.parse(data);
    const call = pending.get(msg.requestId);
    if (!call) return;
    if (msg._tag === "Chunk") {
      msg.values.forEach((value) => call.chunk?.(value));
      ws.send(JSON.stringify({ _tag: "Ack", requestId: msg.requestId }));
    }
    if (msg._tag === "Exit") {
      pending.delete(msg.requestId);
      if (msg.exit._tag === "Success") call.resolve(msg.exit.value);
      else call.reject(Error(JSON.stringify(msg.exit)));
    }
  };
  ws.onclose = () => {
    for (const call of pending.values()) call.reject(Error("Disconnected"));
    pending.clear();
    disconnected();
  };
  return function rpc(tag, payload, chunk, signal) {
    const requestId = String(++seq);
    let onAbort;
    const result = new Promise((resolve, reject) => {
      if (ws.readyState !== WebSocket.OPEN) throw Error("Disconnected");
      if (signal?.aborted) return resolve();
      ws.send(JSON.stringify({ _tag: "Request", id: requestId, tag, payload, headers: [] }));
      pending.set(requestId, { resolve, reject, chunk });
      if (!signal) return;
      onAbort = () => {
        if (!pending.delete(requestId)) return;
        if (ws.readyState === WebSocket.OPEN)
          ws.send(JSON.stringify({ _tag: "Interrupt", requestId }));
        resolve();
      };
      signal.addEventListener("abort", onAbort, { once: true });
    });
    return onAbort ? result.finally(() => signal.removeEventListener("abort", onAbort)) : result;
  };
}
