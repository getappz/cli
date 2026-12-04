# T3 Code native desktop prototype

From this worktree, use Node 26.13.1 and pnpm 12.14.0 on PATH.

```powershell
pnpm install --frozen-lockfile
pnpm run build:desktop
cargo run --release --locked --manifest-path rust/desktop-native/Cargo.toml
```

A normal launch starts the compiled T3 server on loopback and opens your local workspace. It uses the profile in `T3CODE_HOME`, or `~/.t3` by default. Projects and threads survive restarts. Closing the native window stops the server it launched. If another running server owns that profile, close its desktop instance or choose **Connect to server** to use it.

The client gives the server a private launch configuration, verifies its readiness proof, exchanges the desktop bootstrap credential for a bearer session, and requests a WebSocket ticket. **Local workspace** in the status bar means this handshake succeeded. Choose **Add project** to open a folder, then **New thread** to start a conversation with a configured provider.

For an isolated local profile, set `T3_NATIVE_PROFILE_DIR` to a new directory and launch with `--local`. This also bypasses remote environment credentials and saved connections. The directory retains the test workspace after exit.

```powershell
$env:T3_NATIVE_PROFILE_DIR = Join-Path ([IO.Path]::GetTempPath()) ("t3-native-" + [Guid]::NewGuid())
try {
    cargo run --release --locked --manifest-path rust/desktop-native/Cargo.toml -- --local
} finally {
    Remove-Item Env:T3_NATIVE_PROFILE_DIR
}
```

## Replay from a checkout

```powershell
cargo run --release --locked --manifest-path rust/desktop-native/Cargo.toml -- --replay
```

Replay creates a temporary T3 home, project, thread and loopback port. Send a message in Chat to play the showcase ACP recording. **Open terminal** starts a shell. Click the terminal to type and drag either dock tab to split the workspace. The temporary state stays on disk for inspection. The `--benchmark` option also uses Replay.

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

Choose an existing project and thread in the workspace selector. The example grants read access. To send messages or open a terminal, ask the server to issue the corresponding `orchestration:operate` or `terminal:operate` scope as well. The desktop client saves unsent text and new-thread model and permission choices in its local preferences directory. Drafts reopen with the same managed profile or authenticated remote session, project, and thread. Successful sends clear the submitted draft. Unsent images, Replay drafts, and drafts for remote connections without a confirmed session identity stay in memory. After a lost connection, select **Reconnect** to request a new WebSocket ticket and restore the thread if it is still accessible. Named terminal tabs survive thread switches and a client reconnect while the external server keeps their processes alive. Select a tab to restore its screen, or close it explicitly to remove its history. Read-only sessions can observe existing terminals. External connections use the server's existing providers and leave its process running when the window closes.

Use **Add project** to browse folders on the connected server with `filesystem:read`, then open or create the project. Sidebar search includes thread titles and message matches. Choosing a message match takes you to it in Chat. **Changes** reads the selected turn or thread checkpoint diff. Approval and question cards use the same request IDs and response permissions as the server.

Select **Files** with a thread open to browse its server-side worktree. Expand a folder or search by filename, then select a text file to read it. The editor and tree sit side by side when the pane is wide enough. Sessions with `filesystem:read` and `filesystem:write` can edit and select **Save**. Truncated previews and links that resolve outside the workspace are read-only. Unsaved edits stay in memory when switching files or threads. If the server copy changes, reload it to compare versions before saving.

With `orchestration:operate`, open **New thread** from the project sidebar. Compose the first message, choose a ready model, and select **Send**. Opening the composer leaves the server unchanged. The first send creates the thread and its message in one request. New threads use the project folder. The permissions menu uses the project or server default and shows provider-supported modes. Organization and folder restrictions are checked again on send.

## Portable Windows x64 development bundle

Build the ZIP from a Windows x64 checkout with PowerShell 7 and Rust. Run `pnpm install --frozen-lockfile` and `pnpm run build:desktop` to prepare the server and client assets. The script respects Cargo's configured target directory, including `CARGO_TARGET_DIR`.

```powershell
pwsh -File rust/desktop-native/package-windows.ps1
```

The archive is `.t3/t3-desktop-native-windows-x64.zip`. Extract it anywhere and keep `desktop-runtime/` beside `t3-desktop-native.exe`. The ZIP includes the official Windows x64 Node.js 26.13.1 interpreter, the native client bridge, the compiled T3 server and its production dependencies. The desktop client launches the interpreter by its path inside the extracted bundle. The packager caches the upstream Node distribution under `.t3/`, verifies the archive and executable against the official SHA-256 checksums, and includes the upstream license and third-party notices under `licenses/node-runtime/26.13.1/`. [Official Node.js release checksums](https://nodejs.org/dist/v26.13.1/SHASUMS256.txt) It is unsigned and designed for development testing.

Launch `t3-desktop-native.exe` to open your workspace. With no configured remote connection, it runs the bundled local server. Choose **Connect to server**, enter the server origin and session token, and select **Connect** to switch to an existing server. To switch back, open **Edit connection** and select **Use local workspace**. Changing accounts or servers switches the window to that connection’s drafts. Starting `t3-desktop-native.exe --local` explicitly selects the managed local server.

A remote token stays in memory unless you choose **Remember this connection**. Normal packaged startup checks remote environment credentials first, then an explicitly remembered operating-system keyring entry. **Forget saved connection** removes that entry. Set `T3_NATIVE_PROFILE_DIR` to use a separate managed profile. The `--replay` workload runs from a checkout.

To verify the extracted ZIP, pass its runtime path to the checks from the checkout. The managed smoke uses a temporary profile, creates one project, closes the server and verifies the project after relaunch. The existing-server test uses its own Replay fixture.

```powershell
node rust/desktop-native/managed-local-smoke.mjs --bundled-runtime "C:/Temp/t3-native/desktop-runtime/backend.mjs"
node rust/desktop-native/external-workspace.test.mjs --bundled-runtime "C:/Temp/t3-native/desktop-runtime/backend.mjs"
pwsh -File rust/desktop-native/native-window-smoke.ps1 -Executable "C:/Temp/t3-native/t3-desktop-native.exe"
```

## Linux x64 development archive

Build from a Linux x86-64 checkout with a GNU toolchain, Rust, Python 3.11 or later, curl, GNU tar, gzip and xz. Install the repository dependencies and build the server with `pnpm install --frozen-lockfile` and `pnpm run build:desktop`. To package from Debian WSL with an already built Windows checkout, use its existing server assets and installed JS sources. The packaging script installs Linux build tools and runtime externals in its Linux cache.

```sh
python3 rust/desktop-native/package-linux.py
tar -xzf .t3/t3-desktop-native-linux-x64.tar.gz -C /path/to/extraction-directory
/path/to/extraction-directory/t3-desktop-native-linux-x64/t3-desktop-native
```

The script builds the bundled Rust release with one Cargo job, verifies the official Node 26.13.1 archive, and prints the SHA-256 of the finished tarball. Before publishing the tarball in `.t3/`, it extracts a copy, verifies the bundled Node binary and notices, syntax-checks the bridge and runs a real pseudo-terminal. Linux build products and package caches default to a private directory under `/var/tmp`. Set `T3_NATIVE_PACKAGE_CACHE` to reuse a different Linux cache and `CARGO_TARGET_DIR` to reuse an existing Linux Cargo target. [Official Node.js release checksums](https://nodejs.org/dist/v26.13.1/SHASUMS256.txt)

The development build targets a glibc Linux desktop. The x86-64 release built on Debian 13.5 imports `GLIBC_2.39`. Use a compatible glibc or build on the oldest distribution you intend to support. Use a Wayland or X11 display and an available graphics driver, such as Mesa with Vulkan. On Debian the bundled Node uses the system `libatomic1`, `libstdc++6` and `libgcc-s1`. X11 and Xvfb need `libxkbcommon-x11-0` and `libxcb-xkb1`. A desktop Secret Service supports **Remember this connection**. Check `ldd t3-desktop-native` and `ldd desktop-runtime/node` inside the extracted directory for its link-time requirements. Test production distributions on their target glibc and graphics stacks.

## Verification

```powershell
cargo test --locked --manifest-path rust/desktop-native/Cargo.toml
cargo tree --locked --manifest-path rust/desktop-native/Cargo.toml -d
node --test rust/desktop-native/*.test.mjs
node rust/desktop-native/managed-local-smoke.mjs
node rust/desktop-native/external-workspace.test.mjs
node rust/desktop-native/live.test.mjs
rust-anything build rust/desktop-native/terminal-write
rust-anything diff rust/desktop-native/terminal-write
rust-anything gate rust/desktop-native/terminal-write
cargo run --release --locked --manifest-path rust/desktop-native/Cargo.toml -- --benchmark
```

The live test checks multiple distinct assistant transcript updates, the recorded ending, terminal resize acknowledgement, evaluated shell output, session close, and release of the fixture port. The Windows command assumes the default PowerShell terminal. The native benchmark opens and redraws the dock, replays the conversation, updates its scroll offset for 100 frames, and evaluates the same command in a terminal. Its frame samples measure CPU time spent inside the UI callback. GPU presentation and input-to-display latency require separate instrumentation.

Craft is pinned to `dfd48d5e` and its egui fork to `399fc6e0`, with egui/eframe 0.37.0 and wgpu 30.0.2. The client uses Craft's shell and dock tabs, virtualized transcript rows and the vt100 screen parser. Rust Anything generated the verification bridge for `chunkTerminalWrite`. The native input path uses the same Rust implementation directly. All 226 original cases matched, including long strings and non-BMP characters at the split point. The N-API microbenchmark measured 54 ns per TypeScript call and 12,116 ns across the Rust bridge. The native client does not pay that bridge cost.

## Native Settings

Open **Settings** in the sidebar footer. General includes archive and unpin confirmations. **Appearance** can follow the system or use light or dark mode. Selecting a scheme applies and saves it on this device. Replay keeps it in memory, and an explicit `T3_NATIVE_PROFILE_DIR` keeps it with that profile.

In **Project defaults**, choose **This server** or a project. Edit automatic pulls, removal of agent credits on merge, the default pull request merge method, and worktree submodules. **Use server default** clears an individual project override. **Save defaults** writes to the connected server with the active session’s permissions. Cancel drops the draft. A conflict or an unconfirmed save requires a reload. Run `node rust/desktop-native/external-workspace.test.mjs --settings-only` to exercise these operations in a disposable Replay profile.

Appearance still lacks the original theme library and editor, typography, contrast, glass opacity, size and layout controls, math rendering, panel animations and environment identification. Thread and project settings still need model, fallback, effort, permission and workspace defaults, and multi-environment or grouped-checkout editing. Other original Settings routes awaiting native pages include the remaining General controls, Chat, Threads, Diffs, Worktrees, Source Control, Keybindings, Browser, Voice, Connections, Access, Devices, Secrets, Integrations, Scheduled Tasks, Snap Shot, Storage, Maintenance, Diagnostics, Labs, Beta, About and Open Source Licenses. Archived threads already have a separate native view.

## Workspace files

Select a thread, open **Files**, and browse its workspace tree. Markdown files open in source mode. Switch to Preview to render the current draft, copy fenced code, or update a task checkbox. Save applies those edits to the file. Text files can be edited when the server grants `filesystem:write`. Save checks the version originally read so an external edit can be reviewed. A read-only session can browse with `filesystem:read`. The `--files-only` integration test exercises reads, saves, version conflicts and permission denial against a disposable project.

The Linux accessibility smoke requires Xvfb, dbus-run-session, Python D-Bus and Python Xlib. With an extracted build, run the following to open the project picker and Settings through AT-SPI, return to the workspace and close the native window.

```sh
xvfb-run -a dbus-run-session -- python3 rust/desktop-native/native-window-smoke-linux.py /path/to/t3-desktop-native
```

On a fresh server profile with a scratch workspace and an operating session, **Start without a project** opens a draft in **No project**. Cancelling leaves the project available. The first send creates the thread.

Proposed plans appear in the conversation at their original position. Long plans collapse to a Markdown preview. Expand a plan, copy or download it, or choose **Save to workspace** when the server grants file writes. Remote workspace paths resolve against the selected thread’s worktree.

## Desktop parity

The native client supports local and remote workspaces, project creation, thread search and rename, pin and unpin, archive and restore, provider permissions on first send, streamed chat, approval and question responses, image attachments, checkpoint diffs, a text file editor with Markdown preview and multiple interactive terminal tabs. The workspace integration suite exercises these against the T3 server using disposable profiles. The formatter in `approval-text/` carries its Rust Anything comparison cases.

The full Electron workflow still has open areas. These include rich file previews, browser file transfers and Electron profile import, the remaining Settings and provider setup pages, SSH and WSL environments, worktrees, tool cards and rich timeline actions, split terminal groups, keyboard and IME parity, and signed installers, upgrades and rollback. Windows and Linux are the current target platforms. Native accessibility, keyboard behavior and packaging still need broader coverage before a production cutover. macOS is deferred.

## Windows resource comparison on the migrated workspace

On December 5, 2026, Windows 11 on a Ryzen 7 5800H (16 logical processors) ran the original Electron 44.10.1 build and the native release at 7508d580, one at a time. Each maximized window showed the same Replay conversation and README with Files open. Both clients received the same synthetic provider reply. The native process tree includes the Node bridge and the local T3 server.

| Workload                    | Electron working set | Native working set | Electron CPU | Native CPU |
| --------------------------- | -------------------: | -----------------: | -----------: | ---------: |
| Initial idle, 30 seconds    |            1,273 MiB |            687 MiB |        6.23% |      0.56% |
| Replay turn, 20 seconds     |            1,449 MiB |            872 MiB |        8.32% |      1.02% |
| Idle after turn, 20 seconds |            1,439 MiB |            870 MiB |        6.22% |      0.03% |

Working set is the median sum across observed processes and may count shared pages more than once. CPU is the percentage of the machine's total logical CPU capacity. In the initial idle sample, the Windows GPU counters reported median dedicated GPU memory of 59 MiB for Electron and 274 MiB for egui. One disconnected egui window on the same release used 261 MiB resident with no helper processes. Results are specific to these builds and this workload.

For renderer comparisons, [NetPurr's manifest](https://github.com/tmtbe/netpurr/blob/master/Cargo.toml) selects eframe's Glow backend. This client uses wgpu. [Rerun's viewer profiling guide](https://rerun.io/docs/viewer/performance/diagnose-performance) describes subsystem allocation profiling. An equivalent Tauri comparison also needs the [WebView2 process group](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/process-model) and the same local T3 server.

## Windows prototype baseline measurements

Measurements below describe the first prototype at `4b9acf9b`. One local sample per client, using the same compiled T3 server version in separate temporary homes. Both clients showed the showcase recording and produced 427404 in a real terminal. From the worktree root, run `node apps/desktop/scripts/ensure-electron-runtime.mjs` then `node rust/desktop-native/electron-benchmark.mjs` for the Electron workload.

| Measurement                             |               Native release |                                                  Electron 44.10.1 |
| --------------------------------------- | ---------------------------: | ----------------------------------------------------------------: |
| Launch to usable UI                     | 4.83 s to authenticated Chat |                                         10.13 s to project picker |
| Idle tree working set, including server |                    734.9 MiB |                                                         961.2 MiB |
| Idle CPU, 5 s sample, one core = 100%   |                        14.6% |                                                              3.1% |
| Streaming median / p95                  |   0.62 / 1.00 ms UI callback | 6.10 / 6.20 ms animation-frame interval during load and streaming |
| Scrolling median / p95                  |   0.63 / 1.05 ms UI callback |                           6.10 / 6.30 ms animation-frame interval |

The native startup sample includes fixture authentication and thread creation. Electron starts at the project picker and creates the fixture afterward. The idle samples were separate launches. CPU sums processes present at both ends of the sample. The two frame timers cover different parts of the rendering pipeline. Neither measures GPU presentation.

The initial benchmark used a 29,209,600-byte release executable and a 7,949-byte Node sidecar. The current portable distribution also includes the server and its interpreter. The Electron runtime directory is 384,948,258 bytes plus 8,752,010 bytes of desktop build output excluding maps. These figures exclude installers, dependencies and the shared backend. Both measured setups use the compiled JavaScript backend. Its server-side `.mjs` files total 26,315,727 bytes before dependencies. The separate Rust server front-door debug executable inspected during baseline work was 1,606,656 bytes.
