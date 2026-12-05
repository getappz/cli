import { listensOnLoopback, normalizeHostname } from "@t3tools/shared/hostClassification";
import * as HostProcess from "@t3tools/shared/HostProcess";
import * as NetService from "@t3tools/shared/Net";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as FileSystem from "effect/FileSystem";
import * as CliError from "effect/cli/CliError";

import { queryWindowsTcpListeners } from "../process/windowsTcpListeners.ts";
import * as ProcessRunner from "../processRunner.ts";

const KERNEL_RELEASE_PATH = "/proc/sys/kernel/osrelease";
const WINDOWS_NETSTAT_PATH = String.raw`C:\Windows\System32\netstat.exe`;
const FALLBACK_ATTEMPTS = 8;

const windowsListenersForHost = Effect.gen(function* () {
  const fs = yield* FileSystem.FileSystem;
  const processRunner = yield* ProcessRunner.ProcessRunner;

  // Services started by systemd lack WSL_DISTRO_NAME and WSL_INTEROP; the kernel release does not.
  // Hosts without this file (macOS, Windows) are not WSL.
  const isWsl = fs.readFileString(KERNEL_RELEASE_PATH).pipe(
    Effect.map((release) => release.toLowerCase().includes("microsoft")),
    Effect.orElseSucceed(() => false),
  );

  const readWindowsHostListeners = Effect.gen(function* () {
    // The automount root is configurable, so `/mnt/c` is not guaranteed.
    const netstat = yield* processRunner.run({
      command: "wslpath",
      args: ["-u", WINDOWS_NETSTAT_PATH],
      timeout: Duration.seconds(5),
    });
    const netstatPath = netstat.stdout.trim();
    if ((netstat.code !== null && netstat.code !== 0) || netstatPath.length === 0) {
      return null;
    }
    const listeners = yield* queryWindowsTcpListeners(processRunner, netstatPath);
    if (listeners === null) return null;
    return new Set(listeners.map((listener) => listener.port));
  }).pipe(Effect.orElseSucceed(() => null));

  return Effect.fn("automaticPort.windowsListeners")(function* (host: string | undefined) {
    // Windows localhost forwarding reaches only WSL listeners on loopback or a wildcard address.
    if (!listensOnLoopback(host) || !(yield* isWsl)) {
      return null;
    }
    const windows = yield* readWindowsHostListeners;
    if (windows === null) {
      yield* Effect.logWarning(
        "Could not list Windows TCP listeners from WSL; Windows may be unable to reach the selected port. Pass --port to choose one.",
      );
      return null;
    }
    return windows;
  });
});

const windowsBusy = () =>
  new CliError.UserError({
    cause:
      "Windows is already using every port T3 Code tried. Pass --port or set T3CODE_PORT to a port Windows is not using.",
  });

const selectWithNode = Effect.fn("automaticPort.selectWithNode")(function* (
  net: NetService.NetServiceShape,
  preferred: number,
  host: string | undefined,
  windows: Set<number> | null,
) {
  if (!windows) return yield* net.findAvailablePort(preferred, host);
  // Linux and Windows ephemeral ranges overlap, so fallback ports can collide too.
  for (let attempt = 0; attempt < FALLBACK_ATTEMPTS; attempt += 1) {
    const candidate = attempt === 0 && !windows.has(preferred) ? preferred : 0;
    const port = yield* net.findAvailablePort(candidate, host);
    if (!windows.has(port)) return port;
  }
  return yield* windowsBusy();
});

export const make = Effect.gen(function* () {
  const net = yield* NetService.NetService;
  const listeners = yield* windowsListenersForHost;
  return Effect.fn("automaticPort.select")(function* (preferred: number, host: string | undefined) {
    return yield* selectWithNode(net, preferred, host, yield* listeners(host));
  });
});

export const makeNativeSelector = Effect.gen(function* () {
  const cli = (yield* HostProcess.Environment).T3CODE_RUST_SERVE_PORT_CLI;
  if (!cli) return undefined;
  const runner = yield* ProcessRunner.ProcessRunner;
  const net = yield* NetService.NetService;
  const listeners = yield* windowsListenersForHost;
  return Effect.fn("automaticPort.native")(function* (
    sources: readonly [number | undefined, number | undefined, number | undefined],
    mode: string,
    preferred: number,
    host: string | undefined,
  ) {
    const automatic = mode === "web" && sources.every((value) => value === undefined);
    const windows = automatic ? yield* listeners(host) : null;
    const result = yield* runner
      .run({
        command: cli,
        args: [
          "__serve-port",
          ...sources.map((value) => value?.toString() ?? ""),
          mode,
          String(preferred),
          ...(host === undefined ? [] : [normalizeHostname(host)]),
        ],
        stdin: windows ? [...windows].join(" ") : "",
        timeout: Duration.seconds(5),
      })
      .pipe(Effect.orElseSucceed(() => undefined));
    if (result?.code === 0) {
      if (result.stdout === "windows-busy") return yield* windowsBusy();
      const port = Number(result.stdout);
      if (Number.isInteger(port) && port > 0 && port <= 65535) return port;
    }
    return automatic ? yield* selectWithNode(net, preferred, host, windows) : undefined;
  });
});
