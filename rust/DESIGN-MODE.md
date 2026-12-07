# Design Mode

Design Mode gives a coding turn the design rules, tokens, and component guidance selected for its project. The provider edits the source in the thread's workspace. Design context is opt-in on each CLI turn.

## Rust CLI

From a registered project's root, select your design system and start a thread.

```text
t3 design select DESIGN.md --tokens design.tokens.json --components docs/components.md
t3 design status
t3 thread start <project> "Build a settings screen with the existing components" --design
t3 thread send <thread-id> "Make the form usable on mobile" --design
```

Token and component files are optional. Paths are relative to the project, and the same paths must exist in any thread worktree that uses the system. Use `--project <id>` on `t3 design` when running outside the project. `t3 design clear` clears the project selection. Use `t3 design --help` for usage.

To start from a DesignFlare extraction JSON already in the project, run `t3 design import export.json`, then `t3 design select DESIGN.md --tokens design.tokens.json`. Import creates both files at the project root and preserves existing files on conflict. Generated files are limited to 64 KiB each.

## Tauri desktop

Build the Rust `t3` binary and point `T3CODE_TAURI_RUST_SERVER` at its absolute path before launching the Tauri app. Choose **Projects → Open Projects**, then **Open Design** on a project and select a thread. Select or import a system and send a design request. Start the project's dev server separately and open its local loopback URL in the Design preview.

DesignFlare's MIT-core source and notices are under [`rust/vendor/designflare`](vendor/designflare/NOTICE.md). Token Studio, guarded theme application, and pixel diffs are reserved for Pro.
