import * as NodeAssert from "node:assert/strict";
import * as NodeBuffer from "node:buffer";
import * as NodeEvents from "node:events";
import * as NodeHttp from "node:http";
import * as NodeTimersPromises from "node:timers/promises";

const assert = NodeAssert;

export async function verifyPreview({ thread, reader, operator }) {
  const page = NodeHttp.createServer((request, response) => {
    response.writeHead(200, { "content-type": "text/html" });
    response.end(
      request.url === "/second"
        ? "<title>Second preview page</title><body>Native browser second page</body>"
        : "<title>Native preview fixture</title><body>Native browser first page</body>",
    );
  }).listen(0, "127.0.0.1");
  await NodeEvents.once(page, "listening");
  const local = "http://127.0.0.1:" + page.address().port;
  function send(bridge, action, extra) {
    bridge.send("preview", { action, viewId: "fixture", ...extra }, thread);
  }
  try {
    for (const bridge of [reader, operator]) {
      await bridge.next("ready");
      await bridge.next("workspace");
      bridge.send("select", thread);
      await bridge.next("workspace", (value) => value.selectedThreadId === thread);
      send(bridge, "view");
      assert.deepEqual((await bridge.next("previewTabs")).tabs, []);
    }
    send(reader, "open", { url: local });
    assert.match((await reader.next("previewError")).message, /preview:operate/);

    send(operator, "open", { url: local });
    const active = await operator.next("previewActive");
    const { tabId, streamId } = active;
    assert.ok(tabId);
    assert.equal((await operator.next("previewStatus")).connected, true);
    const control = await operator.next("previewControl");
    assert.equal(control.canOperate, true);
    if (control.controller !== "you")
      send(operator, "input", {
        streamId,
        generation: control.generation,
        input: { type: "takeControl" },
      });
    const owned =
      control.controller === "you"
        ? control
        : await operator.next("previewControl", (state) => state.controller === "you");

    let bytes;
    for (let attempt = 0; attempt < 40 && !bytes; attempt++) {
      send(operator, "frame", { streamId });
      const { jpeg } = await operator.next("previewFrame");
      if (jpeg) bytes = NodeBuffer.Buffer.from(jpeg, "base64");
      else await NodeTimersPromises.setTimeout(150);
    }
    assert.ok(bytes?.length > 512, "the real browser provides a JPEG frame");
    assert.equal(bytes.readUInt16BE(), 0xffd8);
    send(operator, "input", {
      streamId,
      generation: owned.generation,
      input: { type: "navigate", url: local + "/second" },
    });
    await operator.next("previewTabs", ({ tabs }) =>
      tabs.some((tab) => tab.tabId === tabId && tab.navStatus.title === "Second preview page"),
    );

    send(reader, "list");
    await reader.next("previewTabs", ({ tabs }) => tabs.some((tab) => tab.tabId === tabId));
    send(reader, "attach", { tabId });
    assert.equal((await reader.next("previewActive")).tabId, tabId);
    assert.equal((await reader.next("previewControl")).canOperate, false);
    send(operator, "closeTab", { tabId });
    await operator.next("previewActive", (value) => value.tabId === null);
  } finally {
    page.closeAllConnections();
    await new Promise((resolve, reject) =>
      page.close((error) => (error ? reject(error) : resolve())),
    );
  }
}
