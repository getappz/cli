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
to `%LOCALAPPDATA%\T3 Code\tools\obscura`, keeping its DLLs next to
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

With the web assets already built, build both executables from the repository root.

```powershell
cargo build --locked --manifest-path rust/app/Cargo.toml --bin t3
cargo build --locked --manifest-path apps/desktop-tauri/Cargo.toml --bin t3-desktop-tauri
$env:T3CODE_TAURI_RUST_SERVER = (Resolve-Path rust/app/target/debug/t3.exe).Path
& apps/desktop-tauri/target/debug/t3-desktop-tauri.exe
```

This launch mode starts the standalone Rust server on loopback and stores its
data in the `rust-desktop` subdirectory of the Tauri home. It has no Node
fallback. For a portable build, put the prebuilt web client in a `client`
directory beside the standalone `t3.exe`.

The desktop can load projects and threads in this mode. Start provider turns
with the Rust CLI using the same state directory. The standalone server
doesn't yet expose a provider catalog for the desktop composer or support
Preview automation. Provider executables have their own runtime requirements.

## Dev

Use the web and server builds from this checkout. Build them from the repository root with `vp run --filter @t3tools/web --filter t3 build`, then run from `apps/desktop-tauri`.

```bash
cargo tauri dev
```
