# Approval display formatter

The native client and N-API verification crate share `src/display.rs`. The bridge invokes the actual TypeScript `approvalTextParts` in `packages/client-runtime/src/state/threadRequests.ts` to record the oracle. Only the native Rust formatter is used in the desktop.

The formatter shows control and format characters by name, preserves emoji joins and selectors in their original context, and keeps both visible ends of a cut command. Lengths match TypeScript UTF-16 units. ICU4X uses the same Unicode generation as the Node 26 recording.

From the worktree root:

```powershell
$inputs = Join-Path ([IO.Path]::GetTempPath()) 't3-approval-inputs.jsonl'
node rust/desktop-native/approval-text/inputs.mjs $inputs
rust-anything record rust/desktop-native/approval-text --count 24 --inputs $inputs
rust-anything build rust/desktop-native/approval-text
rust-anything diff rust/desktop-native/approval-text
rust-anything gate rust/desktop-native/approval-text
```

The cases include real text and Unicode patterns from the web formatter tests, UTF-16 cut points, and independent length and run budgets.
