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
node rust/app/tests/scheduled_tasks_parity.mjs --compare $native --desktop
node rust/app/tests/scheduled_tasks_parity.mjs --compare $native --desktop --no-listener-scan
node rust/app/tests/scheduled_tasks_parity.mjs --compare $native --terminal
node rust/app/tests/scheduled_tasks_parity.mjs --compare $native --ghostty
node rust/app/tests/scheduled_tasks_parity.mjs --compare $native --mcp-isolation
node rust/app/tests/scheduled_tasks_parity.mjs --compare $native --linked-schedules
cargo build --locked --manifest-path rust/app/tests/fixtures/Cargo.toml --bin scheduled_plan
$fixtureTarget = (cargo metadata --locked --no-deps --format-version 1 --manifest-path rust/app/tests/fixtures/Cargo.toml | ConvertFrom-Json).target_directory
$env:T3_PARITY_PLAN_PROVIDER = Join-Path $fixtureTarget "debug/scheduled_plan.exe"
node rust/app/tests/scheduled_tasks_parity.mjs --compare $native --plan
node rust/app/tests/scheduled_tasks_parity.mjs --compare $native --managed-plan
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
Unbound MCP tasks provision a Git worktree for a Git project and use the project
folder for a plain directory. The live
comparison with `--workspace` also launches a thread into two selected Git
repositories, verifies their isolated branches and clean files, and verifies
that replaying the launch preserves the task folder. The timer recording
retains its original cases.

The desktop comparison checks the initial terminal metadata subscription and
configured discovery over authenticated WebSocket RPC. Its loopback fixtures cover
HTML, a redirect that must stay unfollowed, JSON, duplicate URLs, and an
unconfigured listener that must receive no request. The second command disables
OS discovery to verify that configured probing remains active. The terminal
comparison opens a disposable shell, observes its output and metadata, discovers
an unconfigured loopback listener belonging to a descendant, then closes the
terminal and verifies that both metadata and the listener disappear.
The Ghostty comparison renders 13 cold snapshots through the vendored
Ghostty runtime and compares screen text, title, and the affected palette entries.

The MCP isolation comparison creates an unbound task through authenticated
`/mcp`. Node uses an OAuth client bearer token and Rust uses its stdio bridge
with a run-bound bearer token from a seeded active turn. Both trigger the
task through `scheduledTasks.runNow` over WebSocket RPC and check that the
worktree starts from committed files and that edits there leave the dirty
project checkout intact. The fixture configures a missing Codex executable
so the comparison stops at workspace preparation and dispatch.

The plan comparison runs a local fake Codex app server. It checks the stored
schedule, launched thread, provider attempt and app-server request. A bound
schedule deliberately stores broader modes to verify that the run follows its
thread's current modes. The managed comparison pins the fake binary in a
disposable policy and checks the runtime ceiling. Its Rust run also exercises
provider and configuration denials, policy changes between queueing and
dispatch, invalid policy, and automatic scheduling after a managed restart.
Use a Rust debug build for the development policy-file override.

The linked scheduling comparison exercises a disposable
Node peer, including reads, limited-link write denial and full-access routing.
Set `T3_PARITY_LINKED_PEER` to an absolute Rust executable path to use a Rust
peer instead.

To refresh the Node oracle deliberately:

```powershell
rust-anything app record rust/scheduled-tasks-parity --inputs rust/scheduled-tasks-parity/inputs.jsonl --name t3-scheduled-parity --no-traps --timeout 180 -- node launch-original.mjs
```

`rust-anything` records each case twice and rejects unstable recordings. Keep the
Node implementation unchanged when diagnosing a Rust mismatch.
