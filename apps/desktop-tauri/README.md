# T3 Desktop (Tauri)

Tauri v2 shell for T3 Code desktop.

The desktop app serves HTTP and WebSocket traffic through the Rust HTTP frontend.
The frontend forwards routes it does not implement to the private Node backend.

On Windows, set `T3_TAURI_PREVIEW_BACKEND=chromiumoxide` before starting Tauri
to try native Preview on attached WebView2 tabs. Playwright is the default.
Chromiumoxide handles HTTP(S) navigation, CSS and coordinate clicks, and
accessibility snapshots with optional PNG saving on agent-owned tabs. Node
still authenticates the MCP caller, opens the tab, and holds the tab-control
lease while Rust executes the operation. Unsupported requests continue through
the existing MCP handlers. Native snapshots omit diagnostic buffers and
element refs, and leave any earlier Playwright refs to Playwright's lifecycle.
Native CSS clicks check the current target without Playwright's auto-wait.
Image attachments, complex documents, and non-CSS locators use Playwright.

## Dev

Use the web and server builds from this checkout. Build them from the repository root with `vp run --filter @t3tools/web --filter t3 build`, then run from `apps/desktop-tauri`.

```bash
cargo tauri dev
```
