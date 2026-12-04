# T3 Code native desktop prototype

From this worktree, use Node 26.13.1 and pnpm 12.14.0 on PATH.

```powershell
pnpm install --frozen-lockfile
pnpm run build:desktop
cargo run --release --locked --manifest-path rust/desktop-native/Cargo.toml
```

Send a message in Chat to play the existing showcase ACP recording. Open the Terminal tab, select **Open terminal**, and click the terminal surface to give it keyboard focus. Type a command, resize the dock, and close the session with **Close terminal**. Drag either tab to split the workspace.

In Replay mode each launch creates its own temporary T3 home, project, thread and loopback port. The Node sidecar starts the compiled server when available and falls back to the server source. It authenticates with a browser session cookie and a single-use WebSocket ticket. Closing the native window closes its pipe and ends the fixture server tree on Windows. The temporary state stays on disk for inspection. Replay runs from a checkout.

## Connect to an existing T3 server

Set `T3_NATIVE_SERVER_URL` to the server origin and `T3_NATIVE_SESSION_TOKEN` to a short-lived bearer issued by that server. HTTPS is required for remote hosts. A loopback development server can use HTTP. For example, from a shell configured for the intended local server:

```powershell
$env:T3_NATIVE_SERVER_URL = 'http://127.0.0.1:3773'
$env:T3_NATIVE_SESSION_TOKEN = (t3 auth session issue --label native --ttl 1h --scope orchestration:read --token-only)
try {
    cargo run --release --locked --manifest-path rust/desktop-native/Cargo.toml
} finally {
    Remove-Item Env:T3_NATIVE_SESSION_TOKEN, Env:T3_NATIVE_SERVER_URL
}
```

Choose an existing project and thread in the workspace selector. The example grants read access. To send messages or open a terminal, ask the server to issue the corresponding `orchestration:operate` or `terminal:operate` scope as well. Drafts stay with their thread while the client is open. After a lost connection, select **Reconnect** to request a new WebSocket ticket and restore the thread if it is still accessible. Native-owned terminals survive ordinary thread switches; terminal IDs are held by the sidecar and are lost if that process disconnects. External connections use the server's existing providers and leave its process running when the window closes.

With `orchestration:operate`, select **New thread**, choose an existing project and ready provider/model, enter a title, then select **Create thread**. New threads use the project folder and Approval required permissions.

## Portable Windows x64 development bundle

Build the ZIP from a Windows x64 checkout with PowerShell 7 and Rust. The script respects Cargo's configured target directory, including `CARGO_TARGET_DIR`.

```powershell
pwsh -File rust/desktop-native/package-windows.ps1
```

The archive is `.t3/t3-desktop-native-windows-x64.zip`. Extract it anywhere and keep `desktop-runtime/` beside `t3-desktop-native.exe`. The target machine needs Node 26.13.1 on PATH and access to an existing T3 server. The bundle contains the native client, runtime JavaScript and licenses. It is unsigned and designed for development testing.

Launch `t3-desktop-native.exe`, enter **Server URL** and **Session token**, and select **Connect**. The masked token stays in memory. To auto-connect from PowerShell, set `T3_NATIVE_SERVER_URL` and `T3_NATIVE_SESSION_TOKEN` as shown above, run `./t3-desktop-native.exe` from the extraction directory, and clear the variables after exit. Credentials and local data stay outside the archive. Replay requires the checkout and its backend.

To verify a relocated runtime against an isolated synthetic server, extract the ZIP to a path outside the checkout and run from the checkout:

```powershell
node rust/desktop-native/external-workspace.test.mjs --bundled-runtime "C:/Temp/t3-native/desktop-runtime/backend.mjs"
```

## Verification

```powershell
cargo test --locked --manifest-path rust/desktop-native/Cargo.toml
cargo tree --locked --manifest-path rust/desktop-native/Cargo.toml -d
node --test rust/desktop-native/connection.test.mjs rust/desktop-native/transcript.test.mjs rust/desktop-native/terminal-input.test.mjs rust/desktop-native/native-thread.test.mjs
node rust/desktop-native/external-workspace.test.mjs
node rust/desktop-native/live.test.mjs
rust-anything build rust/desktop-native/terminal-write
rust-anything diff rust/desktop-native/terminal-write
rust-anything gate rust/desktop-native/terminal-write
cargo run --release --locked --manifest-path rust/desktop-native/Cargo.toml -- --benchmark
```

The live test checks multiple distinct assistant transcript updates, the recorded ending, terminal resize acknowledgement, evaluated shell output, session close, and release of the fixture port. The Windows command assumes the default PowerShell terminal. The native benchmark opens and redraws the dock, replays the conversation, updates its scroll offset for 100 frames, and evaluates the same command in a terminal. Its frame samples measure CPU time spent inside the UI callback. GPU presentation and input-to-display latency require separate instrumentation.

Craft is pinned to `dfd48d5e` and its egui fork to `399fc6e0`, with egui/eframe 0.37.0 and wgpu 30.0.2. The client uses Craft's shell and dock tabs, virtualized transcript rows and the vt100 screen parser. Rust Anything generated the verification bridge for `chunkTerminalWrite`. The native input path uses the same Rust implementation directly. All 226 original cases matched, including long strings and non-BMP characters at the split point. The N-API microbenchmark measured 54 ns per TypeScript call and 12,116 ns across the Rust bridge. The native client does not pay that bridge cost.

## Remaining gaps

Replay mode creates a fresh conversation each launch. Existing-server mode browses previously created projects and threads. The terminal renders ANSI colors, shows the cursor, and supports drag-to-copy. Clipboard input follows the Ghostty plain and bracketed paste encoding. Split writes wait for each chunk acknowledgement and recover the paste boundary after interruption. Assistant replies render headings, lists, inline styles and fenced code with a copy button. User prompts stay literal. The sidecar reads the initial thread subscription snapshot and applies later message changes by ID. It still sends the complete text row list to Rust on each coalesced update. Rich tool cards, IME, full keyboard parity, production installers and terminal recovery after a transport failure remain open.

## Windows measurements

Measurements below describe the first prototype at `4b9acf9b`. One local sample per client, using the same compiled T3 server version in separate temporary homes. Both clients showed the showcase recording and produced 427404 in a real terminal. From the worktree root, run `node apps/desktop/scripts/ensure-electron-runtime.mjs` then `node rust/desktop-native/electron-benchmark.mjs` for the Electron workload.

| Measurement                             |               Native release |                                                  Electron 44.10.1 |
| --------------------------------------- | ---------------------------: | ----------------------------------------------------------------: |
| Launch to usable UI                     | 4.83 s to authenticated Chat |                                         10.13 s to project picker |
| Idle tree working set, including server |                    734.9 MiB |                                                         961.2 MiB |
| Idle CPU, 5 s sample, one core = 100%   |                        14.6% |                                                              3.1% |
| Streaming median / p95                  |   0.62 / 1.00 ms UI callback | 6.10 / 6.20 ms animation-frame interval during load and streaming |
| Scrolling median / p95                  |   0.63 / 1.05 ms UI callback |                           6.10 / 6.30 ms animation-frame interval |

The native startup sample includes fixture authentication and thread creation. Electron starts at the project picker and creates the fixture afterward. The idle samples were separate launches. CPU sums processes present at both ends of the sample. The two frame timers cover different parts of the rendering pipeline. Neither measures GPU presentation.

The release executable is 29,209,600 bytes, plus a 7,949-byte Node sidecar. The Electron runtime directory is 384,948,258 bytes plus 8,752,010 bytes of desktop build output excluding maps. These figures exclude installers, dependencies and the shared backend. Both measured setups use the compiled JavaScript backend. Its server-side `.mjs` files total 26,315,727 bytes before dependencies. The separate Rust server front-door debug executable inspected during baseline work was 1,606,656 bytes.
