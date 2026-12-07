import { expect, it } from "vite-plus/test";

import { makeNativeBrowserRelay } from "./NativeBrowserRelay.ts";

it("exposes one native target and forwards page commands to its debugger", async () => {
  let receive: (message: string) => void;
  const output = new Map<
    number,
    ReturnType<typeof Promise.withResolvers<Record<string, unknown>>>
  >();
  const send = (id: number, method: string, params = {}, sessionId?: unknown) => {
    const reply = Promise.withResolvers<Record<string, unknown>>();
    output.set(id, reply);
    relay.receive(JSON.stringify({ id, method, params, sessionId }));
    return reply.promise;
  };
  const commands: string[] = [];
  const attachments = Promise.withResolvers<Record<string, unknown>>();
  const pageEvents: unknown[] = [];
  const relay = makeNativeBrowserRelay(
    (line) => {
      const { id, method } = JSON.parse(line);
      commands.push(method);
      const result =
        method === "Target.getTargetInfo"
          ? {
              targetInfo: {
                targetId: "native-page",
                title: "Fixture",
                url: "http://127.0.0.1:3000/",
              },
            }
          : { result: { type: "number", value: 42 } };
      receive(JSON.stringify({ id, result }));
    },
    (line) => {
      const { id, result, method, params, sessionId } = JSON.parse(line);
      if (method === "Target.attachedToTarget") attachments.resolve(params);
      if (method === "Page.loadEventFired") pageEvents.push(sessionId);
      output.get(id)?.resolve(result);
    },
    () => {},
  );
  receive = relay.receiveNative;
  try {
    const targets = await send(1, "Target.getTargets");
    expect(targets.targetInfos).toMatchObject([{ targetId: "native-page", title: "Fixture" }]);
    const { sessionId } = await send(2, "Target.attachToTarget", { targetId: "native-page" });
    expect(await attachments.promise).toMatchObject({ sessionId });
    relay.receiveNative(
      JSON.stringify({ method: "Page.loadEventFired", params: { timestamp: 1 } }),
    );
    expect(pageEvents).toEqual([sessionId]);
    expect(await send(3, "Runtime.evaluate", { expression: "42" }, sessionId)).toEqual({
      result: { type: "number", value: 42 },
    });
    expect(commands).toEqual(["Target.getTargetInfo", "Target.getTargetInfo", "Runtime.evaluate"]);
  } finally {
    relay.dispose();
  }
});
