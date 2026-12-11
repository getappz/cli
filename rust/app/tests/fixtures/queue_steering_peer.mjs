import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";

const { responses } = JSON.parse(
  NodeFS.readFileSync(
    new URL(
      "../../../../apps/server/src/provider/testFixtures/codexMultiAgentWire.json",
      import.meta.url,
    ),
  ),
);
const trace = (event) =>
  NodeFS.appendFileSync(process.env.T3_CODEX_TURN_TRACE, JSON.stringify(event) + "\n");
const write = (value) => process.stdout.write(JSON.stringify(value) + "\n");
const sessions = new Map();
// Runs once the fixture creates the named gate file.
const released = (name, run) => {
  const file = `${process.env.T3_CODEX_TURN_GATE}.${name}`;
  if (NodeFS.existsSync(file)) return run();
  const watcher = NodeFS.watch(NodePath.dirname(file), () => {
    if (!NodeFS.existsSync(file)) return;
    watcher.close();
    run();
  });
};
for await (const line of NodeReadline.createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  const reply = (result) => write({ id, result });
  const notify = (method, args) =>
    write({ method, params: { threadId: params.threadId, ...args } });
  switch (method) {
    case "initialize":
      reply({
        userAgent: "codex-cli/0.159.0",
        codexHome: process.cwd(),
        platformFamily: "unix",
        platformOs: "linux",
      });
      break;
    case "account/read":
      reply({ account: { type: "apiKey" }, requiresOpenaiAuth: false });
      break;
    case "thread/start":
    case "thread/resume": {
      const session = params.threadId ?? NodeCrypto.randomUUID();
      const mcp = params.config?.["mcp_servers.t3-code"] ?? params.config?.["mcp_servers.t3"];
      sessions.set(session, { mcp });
      reply({ ...responses.threadStart, thread: { ...responses.threadStart.thread, id: session } });
      break;
    }
    case "turn/start": {
      const turn = { ...responses.turnStart.turn, id: NodeCrypto.randomUUID() };
      const prompt = params.input.find(({ type }) => type === "text")?.text;
      const session = sessions.get(params.threadId);
      session.turn = turn;
      trace({ method, prompt, turnId: turn.id, mcp: session.mcp });
      const marker = (kind) => prompt?.match(new RegExp(`\\[${kind}:(\\w+)\\]`))?.[1];
      session.holdInterrupt = marker("interrupt");
      const begin = () => {
        reply({ turn });
        notify("turn/started", { turn });
        const finish = marker("finish");
        if (finish)
          released(finish, () =>
            notify("turn/completed", { turn: { ...turn, status: "completed" } }),
          );
      };
      const start = marker("start");
      if (start) released(start, begin);
      else begin();
      if (prompt?.endsWith("queue fixture caller")) {
        const gate = process.env.T3_CODEX_TURN_GATE;
        const watcher = NodeFS.watch(NodePath.dirname(gate), () => {
          if (!NodeFS.existsSync(gate)) return;
          watcher.close();
          notify("turn/completed", { turn: { ...turn, status: "completed" } });
          notify("thread/status/changed", { status: { type: "idle" } });
        });
      } else if (prompt?.endsWith("reject promotion")) {
        notify("turn/completed", { turn: { ...turn, status: "completed" } });
      }
      break;
    }
    case "turn/steer": {
      const turn = sessions.get(params.threadId).turn;
      const text = params.input.find(({ type }) => type === "text")?.text;
      trace({ method, ...params, text });
      if (params.expectedTurnId !== turn.id || text.endsWith("reject promotion")) {
        write({ id, error: { code: -32602, message: "fixture rejected steer" } });
      } else {
        reply({ turnId: turn.id });
      }
      break;
    }
    case "turn/interrupt": {
      const { turn, holdInterrupt } = sessions.get(params.threadId);
      const interrupted = () =>
        notify("turn/completed", { turn: { ...turn, status: "interrupted" } });
      trace({ method, ...params });
      reply({});
      if (holdInterrupt) released(holdInterrupt, interrupted);
      else interrupted();
      break;
    }
    case "thread/unsubscribe":
      reply({ status: "unsubscribed" });
      notify("thread/closed", {});
      break;
    default:
      if (id !== undefined) reply({ data: [] });
  }
}
