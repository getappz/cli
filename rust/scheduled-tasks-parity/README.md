# Scheduled agent task parity

This recording uses the Node server as the oracle for the Rust server's timer-based
scheduled agent tasks. Both run with disposable profiles and authenticated RPC;
the developer's installed server and database are not used.

From the repository root:

```powershell
cargo build --locked --manifest-path rust/app/Cargo.toml --bin appz-code
$native = (Resolve-Path rust/app/target/debug/appz-code.exe).Path
node rust/app/tests/scheduled_tasks_parity.mjs --compare $native
node rust/app/tests/scheduled_tasks_parity.mjs --compare $native --workspace
rust-anything app replay rust/scheduled-tasks-parity --build "node $((Resolve-Path rust/app/tests/scheduled_tasks_parity.mjs).Path) --native $native" --json
```

The recording covers create/edit, pause/resume/delete, initial subscription state,
interval/once/fixed-time schedules, UTC normalization, all three thread modes,
binding preservation/unbinding, invalid inputs, and persistence after restart.
Only generated timestamps are normalized; enabled schedules also have explicit
checks on their next-run times.

The native run additionally exercises the actual stdio MCP bridge injected into
provider turns: numeric request IDs, tool discovery, schedule creation, listing,
caller-thread binding, and credential cleanup. This uses a fixture active job,
not a paid provider. Its fallback log must remain empty.

The Rust tests exercise the existing scheduler, permission ceilings, idempotency,
and run-bound credential lifetime. The scheduled-worker integration test checks
provider execution, continued sessions, and fresh sessions on the same thread.
The agent tools reuse the socket scheduler's validation and transaction logic.
These checks establish parity for the recorded timer behavior, not every Node
server capability. Remote environment routing and plan-mode provider execution
remain outside this repair. Unbound MCP tasks provision a Git worktree for
a Git project and use the project folder for a plain directory. The live
comparison with `--workspace` also launches a thread into two selected Git
repositories, verifies their isolated branches and clean files, and verifies
that replaying the launch preserves the task folder. The timer recording
retains its original cases.

To refresh the Node oracle deliberately:

```powershell
rust-anything app record rust/scheduled-tasks-parity --inputs rust/scheduled-tasks-parity/inputs.jsonl --name t3-scheduled-parity --no-traps --timeout 180 -- node launch-original.mjs
```

`rust-anything` records each case twice and rejects unstable recordings. Keep the
Node implementation unchanged when diagnosing a Rust mismatch.
