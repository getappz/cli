# T3 Desktop (Tauri)

Tauri v2 shell for T3 Code desktop.

The desktop app serves HTTP and WebSocket traffic through the Rust HTTP frontend.
The frontend forwards routes it does not implement to the private Node backend.

Visible WebView2 Preview tabs use Playwright by default. On Windows, set
`T3_TAURI_PREVIEW_BACKEND=chromiumoxide` before starting Tauri to try native
Preview on attached WebView2 tabs.
Chromiumoxide handles HTTP(S) navigation, CSS and coordinate clicks, and
accessibility snapshots with optional PNG saving on agent-owned tabs. Node
still authenticates the MCP caller, opens the tab, and holds the tab-control
lease while Rust executes the operation. Unsupported requests continue through
the existing MCP handlers. Native snapshots omit diagnostic buffers and
element refs, and leave any earlier Playwright refs to Playwright's lifecycle.
Native CSS clicks check the current target without Playwright's auto-wait.
Image attachments, complex documents, and non-CSS locators use Playwright.

### Obscura headless Preview

On Windows, new headless Preview tabs use Obscura when its executable is
available. Extract the [render-enabled Windows ZIP](https://github.com/h4ckf0r0day/obscura/releases/tag/v0.2.8)
to `%LOCALAPPDATA%\T3 Code\tools\obscura`, keeping the worker and DLLs next to
`obscura.exe`. You can also put `obscura.exe` on `PATH` or set
`T3_OBSCURA_EXE` to its absolute path. This installation uses a native binary
and needs no npm tooling. Restart Tauri after installing it.

Use `preview_open` with
`open: false`, `reuseExistingTab: false`, and an HTTP(S) URL, then pass the
returned `tabId` to subsequent calls. Playwright handles tab creation when
Obscura is absent or the request requires a visible tab or tab reuse. Set
`T3_TAURI_PREVIEW_BACKEND=playwright` to opt out of Obscura. Node authenticates the provider run and
owns the tab record. Each Obscura tab runs in a separate headless process on a
token-protected loopback socket. It supports navigation, status, clicks,
accessibility snapshots, PNG saving, and close. A desktop tab never displays
the Obscura page.

Obscura blocks private and loopback destinations by default. Set
`T3_OBSCURA_ALLOW_PRIVATE_NETWORK=1` when testing your own local site.

The default server path needs Node.js at runtime for the bundled server and
Playwright. Obscura and Chromiumoxide execute browser commands from Rust,
while the bundled server still handles MCP authentication and tab ownership.

### Windows standalone Rust server

With the web and Node server assets already built, build both executables from the repository root.

```powershell
cargo build --locked --manifest-path rust/app/Cargo.toml --bin appz-code
cargo build --locked --manifest-path apps/desktop-tauri/Cargo.toml --bin appz-studio
$env:T3CODE_TAURI_RUST_SERVER = (Resolve-Path rust/app/target/debug/appz-code.exe).Path
& apps/desktop-tauri/target/debug/appz-studio.exe
```

The standalone Rust server listens on loopback and uses the existing T3 home
(`T3CODE_HOME` if set, or `%USERPROFILE%\.t3`). Quit the previous T3 Code app
before opening this app on the same home. Put the web client in a `client`
directory beside `appz-code.exe` when running it manually.

Project actions marked **Run on settle** run in the thread's worktree through
the standalone Rust server. The scripts use a non-interactive shell and write
their output to `userdata/logs/settle-scripts` under the T3 home.

To build the Windows installer, build the web assets and use an extracted
[Windows CLI archive](../../scripts/build-cli-archive.ts) from the matching
revision and architecture. Set `$cliArchive` to the extracted directory
containing `t3.exe`, then run the following from the repository root.

```powershell
cargo build --locked --release --manifest-path rust/app/Cargo.toml --bin appz-code
$worker = New-Item -ItemType Directory -Force apps/server/dist-exe/cursor-sdk-worker
Copy-Item -LiteralPath (Join-Path $cliArchive 't3.exe'), (Join-Path $cliArchive 'node_modules') -Destination $worker.FullName -Recurse -Force
Push-Location apps/desktop-tauri
cargo tauri build --bundles nsis --config tauri.rust-bundle.conf.json -- --locked
Pop-Location
```

The desktop composer lists enabled Codex and Claude Code instances whose
native executables it can find. Put `codex.exe` or `claude.exe` on `PATH`, or set
`providerInstances.<id>.config.binaryPath` in
`userdata/settings.json` to an absolute path to the executable.
The Provider default entry uses the CLI's own model choice. The catalog also
includes configured `customModels`, the local Codex model cache, and Claude
Code's Sonnet, Opus, and Haiku aliases. Restart the desktop after changing
the installed providers or model catalog. Sign in using the provider's own CLI,
except Grok Build, which uses the Cursor SDK and its in-app sign-in or a configured
`CURSOR_API_KEY`. The Windows installer includes the SDK worker and its runtime
dependencies. Debug builds can use the built Node server entry with Node on
PATH. The `agent` CLI alone cannot run the SDK protocol.
`T3CODE_CURSOR_SDK_WORKER` accepts an absolute path to a Node server entry or
CLI archive executable.

The standalone Rust server gives each provider run its own Preview MCP
credential and tabs. Use `preview_open` with `open: true` for a separate visible
WebView2 window, or `open: false` for an Obscura tab with the native executable
installed as described above. Pass the returned `tabId` to navigate, check
status, click, type, press keys, hover, select, or scroll by coordinates or
`css=` locator, read an accessibility snapshot,
save a PNG, wait for a condition, or close the tab. Obscura tabs can also run
JavaScript, resize the viewport, and set the color scheme; visible windows
refuse those three. Tabs close when the run ends. PNGs saved with
`preview_snapshot` and `save: true` are in `rust-desktop/userdata/browser-artifacts`.
Use the hybrid mode for in-panel agent tabs, image attachments, reusable
profiles, and broader browser automation.

## Dev

Use the web and server builds from this checkout. Build them from the repository root with `vp run --filter @t3tools/web --filter t3 build`, then run from `apps/desktop-tauri`.

```bash
cargo tauri dev
```
