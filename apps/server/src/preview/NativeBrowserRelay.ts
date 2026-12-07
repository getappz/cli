import { createCdpRelayConnection } from "@t3tools/shared/previewCdpRelay";

let sequence = 0;

export function makeNativeBrowserRelay(
  sendNative: (message: string) => void,
  write: (message: string) => void,
  close: () => void,
) {
  const pending = new Map<
    number,
    {
      readonly accept: (result: unknown) => void;
      readonly reject: (error: Error) => void;
    }
  >();
  let disposed = false;
  let targetTitle = "";
  let targetUrl = "about:blank";
  const send = (
    method: string,
    params: Record<string, unknown>,
    sessionId?: string,
    _owner?: string,
    received?: () => void,
  ) => {
    if (disposed) return Promise.reject(new Error("WebView2 relay closed"));
    // WebView2 owns download behavior and rejects this legacy CDP method.
    if (method === "Page.setDownloadBehavior" && params["behavior"] === "default") {
      return Promise.resolve({});
    }
    const id = ++sequence;
    return new Promise<unknown>((resolve, reject) => {
      const deadline = AbortSignal.timeout(15_000);
      const expire = () => {
        pending.delete(id);
        reject(new Error(`WebView2 did not answer ${method}`));
      };
      deadline.addEventListener("abort", expire, { once: true });
      pending.set(id, {
        accept: (value) => {
          deadline.removeEventListener("abort", expire);
          received?.();
          resolve(value);
        },
        reject: (error) => {
          deadline.removeEventListener("abort", expire);
          reject(error);
        },
      });
      sendNative(JSON.stringify({ id, method, params, sessionId }));
    });
  };
  const relay = createCdpRelayConnection(
    {
      send,
      receivesScreencast: (owner) => owner === undefined,
      ackScreencastFrame: (sessionId) => {
        void send("Page.screencastFrameAck", { sessionId }).catch(() => {});
      },
      targetId: async () => {
        const reply = (await send("Target.getTargetInfo", {})) as {
          targetInfo: { targetId: string; title: string; url: string };
        };
        targetTitle = reply.targetInfo.title;
        targetUrl = reply.targetInfo.url;
        return reply.targetInfo.targetId;
      },
      title: () => targetTitle,
      url: () => targetUrl,
      userAgent: () => "",
      announceManualAttach: true,
      setDownloadDirectory: () => {},
    },
    write,
    close,
  );
  return {
    receive: relay.receive,
    receiveNative(message: string) {
      const reply = JSON.parse(message) as {
        id?: number;
        result?: unknown;
        error?: { message: string };
        method?: string;
        params?: unknown;
        sessionId?: string;
      };
      if (reply.id !== undefined) {
        const request = pending.get(reply.id);
        pending.delete(reply.id);
        if (reply.error) request?.reject(new Error(reply.error.message));
        else request?.accept(reply.result);
      } else if (reply.method) {
        relay.event(reply.method, reply.params, reply.sessionId);
      }
    },
    dispose() {
      disposed = true;
      for (const request of pending.values()) request.reject(new Error("WebView2 relay closed"));
      pending.clear();
    },
  };
}
