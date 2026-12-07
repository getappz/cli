// @effect-diagnostics nodeBuiltinImport:off -- A pipe keeps the Rust ownership transaction alive.
import * as NodeChildProcess from "node:child_process";
import * as NodeNet from "node:net";

export function probeOwnership(cli: string, filename: string): boolean {
  return (
    NodeChildProcess.execFileSync(cli, ["__probe-ownership", filename], {
      encoding: "utf8",
      windowsHide: true,
      timeout: 5000,
    }).trim() === "true"
  );
}

export function holdOwnership(cli: string, filename: string): Promise<() => Promise<void>> {
  return new Promise((resolve, reject) => {
    const child = NodeChildProcess.spawn(cli, ["__hold-ownership", filename], {
      stdio: ["pipe", "pipe", "inherit"],
      windowsHide: true,
    });
    let held = false;
    let closing = false;
    let reply = "";
    child.on("error", reject);
    child.stdin.on("error", () => {}); // An early child exit also reports through close.
    const exited = new Promise<void>((done) =>
      child.once("close", (code) => {
        if (held && !closing) {
          // Serving after losing the exclusive transaction can corrupt a home shared with another server.
          process.stderr.write(
            "The SQLite ownership process exited unexpectedly. Stopping the server.\n",
          );
          process.kill(process.pid, "SIGTERM");
        }
        if (!held) reject(new Error("SQLite ownership process exited with code " + code));
        done();
      }),
    );
    child.stdout.on("data", (chunk: Buffer) => {
      reply += chunk.toString("utf8");
      if (!reply.includes("\n") || held) return;
      if (reply.trim() !== "held") {
        child.stdin.end();
        reject(
          reply.trim() === "busy"
            ? Object.assign(new Error("SQLite ownership is busy"), { errcode: 5 })
            : new Error("Invalid SQLite ownership response"),
        );
        return;
      }
      held = true;
      child.unref();
      for (const pipe of [child.stdin, child.stdout])
        if (pipe instanceof NodeNet.Socket) pipe.unref();
      resolve(() => {
        closing = true;
        child.ref();
        child.stdin.end();
        return exited;
      });
    });
  });
}
