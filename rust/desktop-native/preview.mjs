import * as NodeBuffer from "node:buffer";
import {
  createPreviewStreamClient,
  PREVIEW_STREAM_BASE_PATH,
} from "../../packages/client-runtime/src/preview/serverBrowserStream.ts";

const MAX_JPEG_BYTES = 3 * 1024 * 1024;
const inputTypes = new Set([
  "takeControl",
  "releaseControl",
  "dialog",
  "mouse",
  "wheel",
  "key",
  "text",
  "navigate",
  "history",
  "reload",
  "stopLoading",
  "selectMenu",
]);

function webUrl(value) {
  if (typeof value !== "string" || value.length > 2048) throw Error("Enter an HTTP or HTTPS URL.");
  const url = URL.parse(value.trim());
  if (!url || !["http:", "https:"].includes(url.protocol) || url.username || url.password)
    throw Error("Enter an HTTP or HTTPS URL.");
  return url.href;
}

export function previewWorkspace({
  origin,
  threadId,
  signal,
  scopes,
  emit,
  request,
  rpc,
  connect = createPreviewStreamClient,
}) {
  const canRead = scopes.includes("orchestration:read");
  const canOperate = scopes.includes("preview:operate");
  let view;
  let streamSequence = 0;

  function live(owner) {
    return view === owner && !signal.aborted;
  }

  function event(owner, kind, value) {
    if (live(owner)) emit(kind, { viewId: owner.id, ...value });
  }

  function detach(owner) {
    const active = owner.active;
    owner.active = undefined;
    active?.socket?.stop();
  }

  function hide() {
    if (!view) return;
    const previous = view;
    view = undefined;
    previous.abort.abort();
    detach(previous);
  }

  signal.addEventListener("abort", hide, { once: true });

  function publish(owner) {
    event(owner, "previewTabs", { tabs: [...owner.tabs.values()], canOperate, busy: owner.busy });
  }

  const serverTab = (item) => item?.threadId === threadId && item.runtime === "server";

  async function refresh(owner) {
    if (!live(owner)) return;
    if (owner.refreshing) {
      owner.dirty = true;
      return;
    }
    owner.refreshing = true;
    try {
      do {
        owner.dirty = false;
        const { sessions } = await rpc("preview.list", { threadId }, undefined, owner.abort.signal);
        if (!live(owner)) return;
        owner.tabs = new Map(sessions.filter(serverTab).map((item) => [item.tabId, item]));
        publish(owner);
      } while (owner.dirty);
    } catch {
      event(owner, "previewError", { message: "Could not list previews on this server." });
    } finally {
      owner.refreshing = false;
    }
  }

  async function attach(owner, tabId) {
    if (!owner.tabs.has(tabId)) return;
    detach(owner);
    const active = { streamId: ++streamSequence, tabId, retry: true };
    owner.active = active;
    event(owner, "previewActive", { streamId: active.streamId, tabId });

    async function start() {
      const attempt = {};
      active.attempt = attempt;
      function current() {
        return live(owner) && owner.active === active && active.attempt === attempt;
      }
      function send(kind, value) {
        if (current()) event(owner, kind, { streamId: active.streamId, ...value });
      }
      function lost(message) {
        if (!current()) return;
        active.control = undefined;
        active.jpeg = undefined;
        send("previewStatus", { connected: false, message });
      }
      try {
        const response = await request("/api/auth/websocket-ticket/media", {});
        const { ticket } = await response.json();
        if (!current()) return;
        if (typeof ticket !== "string" || !ticket) return lost("Preview access was refused.");
        const wsBase = new URL(PREVIEW_STREAM_BASE_PATH, origin);
        wsBase.protocol = wsBase.protocol === "https:" ? "wss:" : "ws:";
        active.socket = connect(
          {
            access: {
              httpBase: new URL(PREVIEW_STREAM_BASE_PATH, origin).href,
              wsBase: wsBase.href,
              query: { wsTicket: ticket },
              credentials: false,
            },
            threadId,
            tabId,
            maxWidth: 1600,
            maxHeight: 1200,
            interactive: canOperate,
          },
          {
            onFrame(jpeg) {
              if (!current() || jpeg.byteLength > MAX_JPEG_BYTES) return;
              const bytes = new Uint8Array(jpeg);
              if (bytes[0] === 255 && bytes[1] === 216) active.jpeg = bytes;
            },
            onViewport: (viewport) => send("previewViewport", viewport),
            onControl(value) {
              if (!current()) return;
              active.control = value;
              send("previewControl", { ...value, canOperate: canOperate && value.canOperate });
            },
            onSelectMenu: (menu) => send("previewMenu", { menu }),
            onClipboard(text) {
              if (canOperate && active.control?.controller === "you" && text.length <= 262144)
                send("previewClipboard", { text });
            },
            onConnectedChange(connected) {
              if (!connected) return lost("Reconnecting preview…");
              if (!current()) return;
              active.retry = true;
              send("previewStatus", { connected: true });
            },
            onUnauthorized() {
              if (!current()) return;
              lost("Preview access was refused.");
              if (!active.retry) return;
              active.retry = false;
              active.socket?.stop();
              void start();
            },
            onGone() {
              lost("This preview is no longer available.");
              if (current()) void refresh(owner);
            },
            onHostSetup(setup) {
              lost(
                setup?.need === "sandbox"
                  ? "The server host must configure its browser sandbox."
                  : "The server host is missing browser dependencies.",
              );
            },
          },
        );
      } catch {
        lost("Could not connect to the preview on this server.");
      }
    }
    await start();
  }

  return async function preview(value) {
    if (signal.aborted || typeof value?.viewId !== "string" || !value.viewId) return;
    const { action, viewId, tabId, streamId, generation, input } = value;
    if (action === "view") {
      hide();
      const owner = { id: viewId, tabs: new Map(), abort: new AbortController() };
      view = owner;
      if (!canRead)
        return event(owner, "previewError", { message: "Preview requires orchestration:read." });
      rpc(
        "subscribePreviewEvents",
        {},
        (change) => {
          if (live(owner) && change.threadId === threadId) void refresh(owner);
        },
        owner.abort.signal,
      ).catch(() => {});
      return refresh(owner);
    }

    const owner = view;
    if (!owner || owner.id !== viewId || !canRead) return;
    if (action === "hide") return hide();
    if (action === "list") return refresh(owner);
    if (action === "attach") return attach(owner, tabId);
    if (action === "open" || action === "closeTab") {
      if (!canOperate)
        return event(owner, "previewError", {
          message: "Changing previews requires preview:operate.",
        });
      if (owner.busy || (action === "closeTab" && !owner.tabs.has(tabId))) return;
      let url;
      if (action === "open") {
        try {
          url = webUrl(value.url);
        } catch (error) {
          return event(owner, "previewError", { message: error.message });
        }
      }
      owner.busy = true;
      publish(owner);
      try {
        if (action === "open") {
          const item = await rpc("preview.open", { threadId, runtime: "server", url });
          if (!live(owner)) return;
          if (!serverTab(item)) throw Error("Browser is not hosted by this server.");
          owner.tabs.set(item.tabId, item);
          await attach(owner, item.tabId);
        } else {
          await rpc("preview.close", { threadId, tabId });
          if (!live(owner)) return;
          if (owner.active?.tabId === tabId) {
            detach(owner);
            event(owner, "previewActive", { tabId: null });
          }
          owner.tabs.delete(tabId);
        }
      } catch {
        event(owner, "previewError", { message: "The server could not change this preview." });
      } finally {
        owner.busy = false;
        publish(owner);
      }
      return;
    }
    const active = owner.active;
    if (!active || active.streamId !== streamId) return;
    if (action === "frame") {
      const jpeg = active.jpeg;
      active.jpeg = undefined;
      return event(owner, "previewFrame", {
        streamId,
        jpeg: jpeg ? NodeBuffer.Buffer.from(jpeg).toString("base64") : null,
      });
    }
    if (action !== "input" || !canOperate || !inputTypes.has(input?.type)) return;
    const control = active.control;
    if (!control?.canOperate || control.generation !== generation) return;
    if (input.type !== "takeControl" && control.controller !== "you") return;
    if (input.type === "navigate") {
      try {
        webUrl(input.url);
      } catch (error) {
        return event(owner, "previewError", { message: error.message });
      }
    }
    active.socket?.send(input);
  };
}
