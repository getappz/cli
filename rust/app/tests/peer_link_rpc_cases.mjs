import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeHttp from "node:http";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";

// peerLinks.list, peerLinks.link and peerLinks.unlink against one loopback peer. The peer is
// Node unless T3_PARITY_LINKED_PEER names a Rust binary; only the server under test changes.
export async function peerLinkRpcCases({ base, env, origin, repo, rpc, start, success }) {
  const peerBase = NodePath.join(base, "peer");
  const peerNative = process.env.T3_PARITY_LINKED_PEER || null;
  const peerEnv = {
    ...env,
    T3CODE_HOME: peerBase,
    HOME: peerBase,
    USERPROFILE: peerBase,
    RUST_ANYTHING_FALLBACK_LOG: NodePath.join(peerBase, "node-fallback.log"),
  };
  await NodeFSP.mkdir(NodePath.join(peerBase, "workspace"), { recursive: true });
  await NodeFSP.mkdir(NodePath.join(peerBase, "userdata"));
  await NodeFSP.writeFile(
    NodePath.join(peerBase, "userdata", "settings.json"),
    JSON.stringify({ linkedEnvironmentsEnabled: true }),
  );
  // Answers every request with a 404, as a web server that is not T3 Code would.
  const plain = NodeHttp.createServer((_request, response) => response.writeHead(404).end());
  plain.listen(0, "127.0.0.1");
  await NodeEvents.once(plain, "listening");
  const plainOrigin = `http://127.0.0.1:${plain.address().port}`;
  const closed = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(closed, "listening");
  const closedOrigin = `http://127.0.0.1:${closed.address().port}`;
  await new Promise((done) => closed.close(done));
  const peer = {};
  const output = [];
  try {
    await start(
      {
        base: peerBase,
        workspace: NodePath.join(peerBase, "workspace"),
        env: peerEnv,
        native: peerNative,
      },
      peer,
      false,
    );
    const { environmentId: peerId } = await (
      await fetch(peer.origin + "/.well-known/t3/environment")
    ).json();
    const names = [
      [peer.origin, "<peer>"],
      [origin, "<self>"],
      [plainOrigin, "<plain>"],
      [closedOrigin, "<closed>"],
      [peerId, "<peer-id>"],
    ];
    const scrub = (value) =>
      JSON.parse(
        names.reduce(
          (text, [from, to]) => text.split(from).join(to),
          JSON.stringify(value, (key, v) =>
            ["linkedAt", "expiresAt", "lastReachedAt"].includes(key) && v !== null
              ? (NodeAssert.ok(Number.isFinite(Date.parse(v)), `${key} must be a timestamp`),
                "<timestamp>")
              : v,
          ),
        ),
      );
    const call = async (label, tag, payload) => {
      const exit = await rpc(tag, payload);
      const result =
        exit._tag === "Success"
          ? { value: exit.value }
          : (() => {
              const { cause: _cause, ...error } = exit.cause?.[0]?.error ?? {};
              NodeAssert.ok(error._tag, `${label}: ${JSON.stringify(exit)}`);
              return { error };
            })();
      output.push({ case: label, ...scrub(result) });
      return result;
    };
    const pairingCode = () => {
      const paired = NodeChildProcess.execFileSync(
        peerNative ?? process.execPath,
        [...(peerNative ? [] : ["apps/server/src/bin.ts"]), "pair", "--base-dir", peerBase],
        { cwd: repo, env: peerEnv, encoding: "utf8", timeout: 45_000, windowsHide: true },
      );
      const code = /^Token: (.+)$/m.exec(paired)?.[1];
      NodeAssert.ok(code, paired);
      return code;
    };
    const link = (url, extra = {}) => ({
      url,
      pairingCode: "AAAA-BBBB-CCCC",
      access: "read-only",
      ...extra,
    });

    await call("empty list", "peerLinks.list", {});
    await call("not http", "peerLinks.link", link("ftp://example.invalid/peer"));
    await call("plain http elsewhere", "peerLinks.link", link("http://example.invalid:8080/x"));
    await call("not T3 Code", "peerLinks.link", link(plainOrigin));
    await call("nothing listening", "peerLinks.link", link(closedOrigin));
    await call(
      "expected environment on loopback",
      "peerLinks.link",
      link(peer.origin, { expectedEnvironmentId: peerId, expectedLabel: "Peer machine" }),
    );
    await call("self", "peerLinks.link", link(origin));
    await call("unknown pairing code", "peerLinks.link", link(peer.origin));
    const linked = await call(
      "link",
      "peerLinks.link",
      link(peer.origin, { pairingCode: pairingCode(), alternateUrls: [`${peer.origin}/`] }),
    );
    NodeAssert.ok(
      Date.parse(linked.value.expiresAt) > Date.parse(linked.value.linkedAt),
      JSON.stringify(linked),
    );
    await call("listed", "peerLinks.list", {});
    await call("unlink", "peerLinks.unlink", { environmentId: peerId });
    await call("unlink again", "peerLinks.unlink", { environmentId: peerId });
    await call("empty again", "peerLinks.list", {});
    await success("peerLinks.names", {});
  } finally {
    plain.close();
    if (peer.child && peer.child.exitCode === null && peer.child.signalCode === null) {
      const exited = NodeEvents.once(peer.child, "exit");
      peer.child.kill();
      await exited;
    }
  }
  return output;
}
