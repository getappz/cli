import * as HostProcess from "@t3tools/shared/HostProcess";
import { query, type SDKUserMessage } from "@anthropic-ai/claude-agent-sdk";
import * as NodeEvents from "node:events";
import * as NodeStreamConsumers from "node:stream/consumers";
import { describe, expect, it, vi } from "vite-plus/test";
import * as SpawnWorker from "../process/SpawnWorker.ts";
import { spawnClaudeWindowsProcess } from "./claudeProcess.ts";

describe.runIf(HostProcess.Platform.defaultValue() === "win32")(
  "Windows Claude CLI transport",
  () => {
    if (process.env.T3CODE_TEST_REQUIRE_NATIVE_CLAUDE === "1") {
      vi.spyOn(SpawnWorker, "spawnPiped").mockImplementation(() => {
        throw new Error("unexpected Node worker launch");
      });
    }

    it("delivers exact argv and the SDK's graceful stdin EOF before the process exits", async () => {
      const args = ["", "space and 水", "ends with \\", 'double"quote'];
      const script = `
      let input = "";
      process.stdin.setEncoding("utf8").on("data", chunk => input += chunk).on("end", () => {
        process.stdout.write(JSON.stringify([input, process.argv.slice(1), process.env.FIXTURE]));
        process.stderr.write("final diagnostic");
        process.exitCode = 7;
      });
    `;
      const child = spawnClaudeWindowsProcess({
        command: process.execPath,
        args: ["-e", script, "--", ...args],
        env: { FIXTURE: "value" },
        signal: new AbortController().signal,
      });
      const exit = NodeEvents.EventEmitter.once(child, "exit");
      const stdout = NodeStreamConsumers.text(child.stdout);
      const stderr = NodeStreamConsumers.text(child.stderr);
      child.stdin.end("fixture 🐟");
      expect(await exit).toEqual([7, null]);
      expect(JSON.parse(await stdout)).toEqual(["fixture 🐟", args, "value"]);
      expect(await stderr).toBe("final diagnostic");
    });

    it("terminates a pending SDK launch when its forwarded signal aborts", async () => {
      const controller = new AbortController();
      const child = spawnClaudeWindowsProcess({
        command: process.execPath,
        args: ["-e", "setInterval(() => {}, 1000)"],
        env: {},
        signal: controller.signal,
      });
      const exit = NodeEvents.EventEmitter.once(child, "exit");
      controller.abort();
      await exit;
      expect(child.killed).toBe(true);
      expect(child.pid).toBeDefined();
      expect(() => process.kill(child.pid!, 0)).toThrow();
    });

    it("emits a spawn error for a missing executable", async () => {
      const child = spawnClaudeWindowsProcess({
        command: process.execPath + ".missing.exe",
        args: [],
        env: {},
        signal: new AbortController().signal,
      });
      const [error] = await NodeEvents.EventEmitter.once(child, "error");
      expect(error).toBeInstanceOf(Error);
      expect(child.pid).toBeUndefined();
    });

    it("exchanges the SDK initialization request with a synthetic CLI over native pipes", async () => {
      const script = `
      require("node:readline").createInterface({input: process.stdin}).on("line", line => {
        const frame = JSON.parse(line);
        if (frame.request?.subtype !== "initialize") return;
        const response = { subtype: "success", request_id: frame.request_id,
          response: { commands: [], models: [], agents: [], output_style: "fixture" } };
        process.stdout.write(JSON.stringify({ type: "control_response", response }) + "\\n");
      });
    `;
      const controller = new AbortController();
      let finish!: () => void;
      const finished = new Promise<void>((resolve) => {
        finish = resolve;
      });
      const q = query({
        // oxlint-disable-next-line require-yield -- initialization does not require any user input.
        prompt: (async function* (): AsyncGenerator<SDKUserMessage> {
          await finished;
        })(),
        options: {
          pathToClaudeCodeExecutable: process.execPath,
          abortController: controller,
          env: {},
          spawnClaudeCodeProcess: (options) =>
            spawnClaudeWindowsProcess({
              ...options,
              command: process.execPath,
              args: ["-e", script],
              env: {},
            }),
        },
      });
      try {
        expect(await q.initializationResult()).toMatchObject({ output_style: "fixture" });
      } finally {
        finish();
        q.close();
      }
    });
  },
);
