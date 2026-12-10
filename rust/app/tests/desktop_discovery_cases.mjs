import * as NodeAssert from "node:assert/strict";
import * as NodeEvents from "node:events";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";

export async function desktopDiscoveryCases(rpc, listenerScanDisabled) {
  const listeners = [];
  const requests = [];
  async function listen(label) {
    const server = NodeHttp.createServer(({ url }, response) => {
      requests.push([label, url]);
      if (url === "/redirect") {
        response.writeHead(302, { location: "/redirect-target" }).end();
      } else if (url === "/api") {
        response.writeHead(200, { "content-type": "application/json" }).end("{}");
      } else {
        response
          .writeHead(200, { "content-type": "text/html; charset=utf-8" })
          .end("<title>Preview</title>");
      }
    });
    listeners.push(server);
    server.listen(0, "127.0.0.1");
    await NodeEvents.once(server, "listening");
    return server.address().port;
  }

  try {
    const terminal = await rpc("subscribeTerminalMetadata", {}, true);
    NodeAssert.equal(terminal.type, "snapshot");
    NodeAssert.deepEqual(terminal.terminals, []);
    NodeAssert.ok(typeof terminal.managerId === "string" && terminal.managerId.length > 0);
    NodeAssert.equal(
      (await rpc("subscribeTerminalMetadata", {}, true)).managerId,
      terminal.managerId,
    );

    const [preview, redirect, api, unconfigured] = await Promise.all(
      ["preview", "redirect", "api", "unconfigured"].map(listen),
    );
    const loopback = (port, path) => `http://127.0.0.1:${port}${path}`;
    const previewUrl = loopback(preview, "/preview");
    const redirectUrl = loopback(redirect, "/redirect");
    const snapshot = await rpc(
      "subscribeDiscoveredLocalServers",
      {
        configuredUrls: [
          loopback(preview, "/api"),
          previewUrl,
          previewUrl,
          redirectUrl,
          loopback(api, "/api"),
        ],
      },
      true,
    );
    NodeAssert.equal(snapshot.configuredUrlProbing, true);
    NodeAssert.ok(Number.isFinite(Date.parse(snapshot.scannedAt)));
    const fixturePorts = [preview, redirect, api, unconfigured];
    const servers = snapshot.servers.filter(({ port }) => fixturePorts.includes(port));
    NodeAssert.deepEqual(servers.map(({ url }) => url).sort(), [previewUrl, redirectUrl].sort());
    for (const server of servers) {
      NodeAssert.equal(server.terminal, null);
      NodeAssert.equal(server.agent ?? null, null);
      if (listenerScanDisabled) {
        NodeAssert.equal(server.host, "127.0.0.1");
        NodeAssert.equal(server.pid, null);
        NodeAssert.equal(server.processName, null);
      } else {
        NodeAssert.equal(server.host, "localhost");
        NodeAssert.equal(server.pid, process.pid);
        NodeAssert.ok(server.processName);
        if (NodePath.extname(process.execPath).toLowerCase() === ".exe") {
          NodeAssert.equal(server.processName, NodePath.basename(process.execPath, ".exe"));
        }
      }
    }
    NodeAssert.ok(requests.some(([label, url]) => label === "api" && url === "/api"));
    NodeAssert.ok(
      requests.every(([label, url]) => label !== "unconfigured" && url !== "/redirect-target"),
    );
    return [
      "empty-terminal-snapshot-with-stable-manager-id",
      "configured-html-after-ineligible-same-port-url",
      "configured-redirect-without-following",
      "exclude-json-and-unconfigured-listeners",
      listenerScanDisabled ? "configured-probing-without-os-scan" : "configured-listener-owner",
    ];
  } finally {
    await Promise.all(listeners.map((server) => new Promise((done) => server.close(done))));
  }
}
