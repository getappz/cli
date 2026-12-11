# Migration checkpoint

The source baseline is T3 Code `22f4ae05` with server version `0.1.13`. See [MAP.md](MAP.md) for the current ports and [DECISIONS.md](DECISIONS.md) for the server-first order. Rust Anything 5.0.1 generated the inventory and bridges. The obligation registry in the current Rust Anything docs requires a newer CLI release.

## Reproduce on Windows

### Automatic repository context for native provider threads

Install the lean-ctx executable on the server's PATH. In **Settings → Threads → Lean-CTX**, enter one absolute workspace path per line. Changes apply to new threads immediately. Remove a path to turn retrieval off for that workspace. Operators can also enable paths through the server environment. Those entries remain active until the environment changes and the server restarts. For example, in PowerShell:

```powershell
$env:T3CODE_LEAN_CTX_WORKSPACES = (Resolve-Path .).Path
appz-code serve
```

Separate multiple paths with the platform PATH separator. Each worktree needs its own entry. On the first ordinary turn, the shared worker sends the task to the local `ctx_compose` command and appends up to 4 KiB of repository data to the provider prompt. The thread keeps the original user message. Resumes skip retrieval. A missing helper, failed lookup, or 12-second timeout lets the turn continue with its original context.

### Desktop startup RPC replay

Run from the checkout with the Node server dependencies installed. Set
`T3_DIAGNOSTICS_NODE_ENTRY` to a matching Node entry point if it lives in a separate checkout.
The driver starts each server against disposable state and checks that Rust reports no Node
fallback. It compares initial snapshots and cancellation. Device tool capabilities, listener
ownership and live terminal and preview events are outside this recording.

```powershell
$driver = (Resolve-Path rust/app/tests/desktop_diagnostics_parity.mjs).Path.Replace('\','/')
$corpus = Join-Path $env:TEMP ('t3-startup-parity-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $corpus
$inputs = Join-Path $corpus 'inputs.jsonl'
'{"name":"desktop-rpcs","args":["node"]}' | Set-Content $inputs
rust-anything app record $corpus --name desktop-diagnostics --inputs $inputs --no-traps --timeout 150 -- node $driver
rust-anything app replay $corpus
cargo build --locked --release --manifest-path rust/app/Cargo.toml --bin t3
$binary = (Resolve-Path rust/app/target/release/t3.exe).Path.Replace('\','/')
rust-anything app replay $corpus --build "node '$driver' rust '$binary'"
```

### CLI and HTTP cases

From the T3 Code checkout, with the upstream Node dependencies installed from its lockfile:

```powershell
$env:NO_COLOR = '1'
$env:CI = '1'
$env:T3CODE_HOME = Join-Path $PWD '.t3/migration-cli-state'
$env:CARGO_TARGET_DIR = Join-Path $PWD '.t3/migration-app-target'
cargo test --manifest-path rust/app/Cargo.toml
rust-anything app replay . --build .t3/migration-app-target/debug/t3.exe

$env:CARGO_TARGET_DIR = Join-Path $PWD '.t3/migration-rust-target'
rust-anything gate rust/gitpatchpath-rs
node --test rust/gitpatchpath-rs/server-integration.test.mjs
rust-anything gate rust/imagemime-rs
node --test rust/imagemime-rs/server-integration.test.mjs
rust-anything gate rust/asset-byte-range-rs
node --test rust/asset-byte-range-rs/server-integration.test.mjs

rust-anything app replay rust/http-baseline
$env:CARGO_TARGET_DIR = Join-Path $PWD '.t3/migration-http-target'
cargo test --locked --manifest-path rust/http-baseline/rust/app/Cargo.toml
cargo build --locked --manifest-path rust/http-baseline/rust/app/Cargo.toml
$t3HttpBuild = Join-Path $env:CARGO_TARGET_DIR 'debug/t3-migration-baseline.exe'
rust-anything app replay rust/http-baseline --build $t3HttpBuild
node rust/http-baseline/websocket.test.mjs
node rust/http-baseline/websocket.test.mjs $t3HttpBuild
```

To exercise the normal `serve` command from the checkout, build the Rust CLI and run the authenticated smoke:

```powershell
$env:CARGO_TARGET_DIR = Join-Path $PWD '.t3/migration-http-target'
cargo build --locked --manifest-path rust/app/Cargo.toml
$t3Cli = Join-Path $env:CARGO_TARGET_DIR 'debug/t3.exe'
node rust/http-baseline/attach.test.mjs $t3Cli
node rust/http-baseline/websocket.test.mjs --serve $t3Cli
node rust/http-baseline/websocket.test.mjs --serve $t3Cli --default-host
node rust/http-baseline/websocket.test.mjs --serve $t3Cli --dual-stack
node rust/http-baseline/websocket.test.mjs --serve $t3Cli --lan
```

The checkout Rust CLI uses its own executable for the HTTP listener. The Node backend still resolves the serve configuration and launches the listener in attached mode. The Rust listener preserves the public Host and accepted peer, filters LAN listeners at socket acceptance, and stops with its supervisor.

The Windows x64 build and archive smoke passed with the project-pinned Node 26.13.1. The smoke extracted the local archive and verified `--version`, `__service-launcher`, and both app-association JSON files through Rust with Node absent from `PATH`. It also observed environment discovery reaching Node through the Rust listener. The current unsigned test archive is `.t3/migration-serve-archive-associations-mx9340gj/t3-0.1.13-win32-x64.zip`.

The Rust launcher gets its version from its Cargo manifest. Update it alongside `apps/server/package.json` and re-record the CLI cases when rebasing to a new upstream version. The launcher loads the checkout's built Git patch-path addon in the server. A direct Node launch can select it with `T3CODE_RUST_GIT_PATCH_PATH` set to the addon's absolute path. Set `RUST_ANYTHING_UNIT_GITPATCHPATH=original` to use TypeScript for all inputs. Rust Anything 5.0.1 records the original checkout path in the bridge metadata. Regenerate a bridge or update that path after relocating the checkout.

The Rust HTTP entry point answers packaged and development browser preflights and rejects requests with an `Origin` header on the MCP transport. For packaged runs and ordinary HTTP(S) development URLs the current launcher passes the static directory or the development origin and additional allowed origins. Rust reads the manifest and constructs the browser policy. Separately supplied older listeners receive the previous configuration format. Set `RUST_ANYTHING_UNIT_BROWSER_CORS=original` to restore the Node browser preflight policy or `RUST_ANYTHING_UNIT_MCP_ORIGIN=original` to restore the Node MCP Origin check. Originless MCP requests go through Node.

The same startup configuration supplies the normalized Vite origin and the shared Vite proxy prefixes. Rust responds to loopback `GET` and `HEAD` for known browser pages and normalized Vite resource URLs with a 302, the original path and simple query, and the development CORS policy. Requests in proxied namespaces, remote hosts, and targets that need further URL normalization go through Node. `RUST_ANYTHING_UNIT_BROWSER_CORS=original` also restores Node development redirects.

Rust serves credential-free `GET` and `HEAD` on `/api/auth/session` in ordinary `t3 serve` and the standalone replay server. Rust derives the public session descriptor and cookie name from startup configuration. Older launchers can use the original bounded, private startup probe. The probe declines compressed, cookie-setting, or non-anonymous responses. Requests with an Origin use the shared Rust browser policy when available. Its rollback delegates those requests to Node. Credentialed requests go through Node in both modes. Set `RUST_ANYTHING_UNIT_ANONYMOUS_SESSION=original` to restore all session reads to Node.

To replay the development preflights and session reads with the built HTTP front door:

```powershell
$env:VITE_DEV_SERVER_URL = 'HTTP://BÃ¼cher.example:80/dev'
$env:T3CODE_DEV_ALLOWED_ORIGINS = ' https://configured.example, ,https://second.example '
$t3DevReplay = Join-Path $PWD '.t3/migration-dev-cors-replay'
$null = New-Item -ItemType Directory -Force -Path $t3DevReplay
$t3OriginalLauncher = Join-Path $PWD 'rust/http-baseline/launch-original.mjs'
rust-anything app record $t3DevReplay --http --ready-timeout 180 --timeout 8 --inputs rust/inputs/http-dev.jsonl --no-traps -- node $t3OriginalLauncher '{port}'
rust-anything app replay $t3DevReplay --build $t3HttpBuild
```

The launcher also discovers the compiled attachment data-URL parser and MIME extension inference addon. Set `T3CODE_RUST_IMAGE_DATA_URL` to the absolute `.node` path for a direct Node launch. Set `RUST_ANYTHING_UNIT_IMAGEMIME=original` to restore both TypeScript functions.

The launcher discovers the compiled asset byte-range parser. Set `T3CODE_RUST_ASSET_BYTE_RANGE` to the absolute `.node` path for a direct Node launch or `RUST_ANYTHING_UNIT_ASSET_BYTE_RANGE=original` to restore the TypeScript parser. To run the upstream range tests with the addon enabled, filter `apps/server/src/http.test.ts` by `video asset byte ranges`.

The same addon formats download `Content-Disposition` headers, compares static-file `If-None-Match` tags, and selects fingerprinted assets from the Vite build manifest. The gate checks byte ranges, filenames, ETags, and manifests. The same rollback flag restores the TypeScript asset functions. The Node handler uses JavaScript date parsing for `If-Modified-Since`.

The Rust migration HTTP executable streams supported packaged browser assets and proxies application routes onto T3's private Node listener. The release archive is built by [build-cli-archive.ts](../scripts/build-cli-archive.ts) and exercises the native listener in [smoke-cli-archive.ts](../scripts/smoke-cli-archive.ts). [Rust HTTP entry point](http-baseline/rust/app/src/main.rs).

The Rust front door streams non-HTML manifest assets with known MIME types under `/assets/`, unlisted JavaScript, CSS, and SVG, and the entry page at `/` and `/index.html`. For `/settings`, single-section settings links, and copied or direct thread URLs with UUIDs, it serves a regular nested `index.html` when present and uses the entry page when the nested index is absent. HTML keeps its frame protections and `no-cache` policy. Rust revalidates weak ETags and canonical HTTP dates for both manifest-listed and unlisted assets. Only the manifest-listed assets receive immutable caching. Compressible types negotiate Brotli, gzip, and deflate from ASCII `Accept-Encoding` fields in wire order and keep the same headers for `HEAD`. Noncompressible types such as PNG and WOFF2 use identity encoding. All 304 responses include `Vary: Accept-Encoding`. Node handles other deep links, unsupported file types, non-ASCII encoding fields and legacy date parsing. Set `RUST_ANYTHING_UNIT_STATIC_ASSETS=original` to restore the Node file handler. The static tests temporarily create an ignored `apps/web/dist` fixture in a checkout with no existing bundle. Live tests check decoded bytes and response headers in both modes and verify native handling with the fallback log.

The packaged frontend also serves named browser pages such as `/pair`, `/approve-agent`, `/connect`, `/guest`, and `/usage`, along with JavaScript, CSS, and SVG files directly under `/settings/`. It serves the root icons, `manifest.webmanifest`, `third-party-licenses.json`, and the EPUB preview entry. The non-HTML files revalidate with `no-cache`. The EPUB preview uses the same frame protections as the main entry. The server supplies the MIME types, including its binary fallback for `favicon.ico`.

Rust serves UUID draft links, linked-thread links with three plain ASCII IDs, and single-segment project keys with common URL escapes. File lookup uses the raw escaped path. Extensionless keys can serve a nested `index.html`. A dotted project key uses the root entry page when the direct lookup finds no file. Existing direct files and ambiguous paths retain the Node file handler.

The two packaged app-association JSON files under `/.well-known/` are served by exact URL with `no-cache` and validators. T3 discovery and OAuth metadata use the Node handlers.

```powershell
node rust/http-baseline/static-assets.test.mjs $t3HttpBuild
```

Ferron 2.8.1 was evaluated as a standalone replacement on Windows. Its proxy passed all 24 packaged and 14 development backend HTTP cases and the authenticated WebSocket ping/pong and `server.getConfig` test. Its tuned static configuration passed 20 of 36 cases. Five cache revalidation requests returned 200 instead of 304, and HTTP deflate lacked the zlib wrapper on both HTML and JavaScript. Keep the existing Rust HTTP front end. The evaluation config and replay reports are under `.t3/ferron-eval-2.8.1`.

## Native server startup

The current launcher sends migration progress and a final readiness signal over the private stdin pipe. Before readiness, the Rust listener answers HTTP requests with the existing 503 JSON or HTML response and rejects upgrades. After the backend installs its routes, the listener enables native routes and forwards the remaining traffic. The attachment smoke test checks progress updates, streaming, and shutdown on pipe EOF.

The Windows archive uses the embedded Node executable for the public CLI entry point and `t3-native.exe` for migrated server operations. An empty `PATH` only verifies that an external Node installation is unnecessary. A complete Node-free run must also start and operate without the embedded Node backend.

The packaged `t3-native serve` entry point resolves its sibling backend in the installation directory. The archive smoke pairs with a temporary server using the public CLI, exchanges the browser cookie for an RPC ticket, and checks WebSocket ping/pong. The checkout WebSocket test also covers scoped sessions, ticket audience, and revocation.

File databases run migration scheduling, 127 schema migrations, reader and writer queries, and WAL checkpointing in Rust. The checkpoint thread catches up after writes become idle and backs off while a reader holds the WAL open. The backend still supplies the Effect transaction and pooling interfaces.

## Remaining parity work

The CLI baseline covers version aliases, help precedence, and serve argument validation. The HTTP corpus covers environment discovery, the anonymous session, a rejected WebSocket ticket request, a missing API route with no web build configured, browser preflights, and the MCP Origin policy. Its fixtures normalize dynamic identifiers. Authenticated WebSocket ping/pong and `server.getConfig` passed against both Node and the Rust relay. Transport tests confirm bytes reach the backend before an upload ends and reach the client before a chunked response ends. Extend coverage to additional RPC methods, application event streams, seeded SQLite migrations, and provider fixtures as the corresponding services move to Rust. The web, desktop, and mobile client ports follow the server and CLI milestone.

The authenticated smoke checks `peerLinks.names` against a fresh SQLite database and expects `{ links: [] }` through both server paths.

### Provider switching and merge-back checkpoint

Run the original Node provider recordings and the standalone Rust browser-dispatch fixture from the repository root:

```powershell
pnpm --filter t3 test src/orchestration-v2/testkit/ProviderSwitch.integration.test.ts src/orchestration-v2/testkit/ThreadMergeBack.integration.test.ts
cargo test --locked --manifest-path rust/app/Cargo.toml --test provider_threads -- --test-threads=1
```

The original [merge-back recording](../apps/server/src/orchestration-v2/testkit/ThreadMergeBack.integration.test.ts) runs two sibling forks for each provider and checks that the original native thread survives both consumed transfers. The [Rust fixture](app/tests/provider_threads.rs) switches from Codex to Claude, forks through browser dispatch, and confirms that a rejected merge turn preserves the target's previous session and pending transfer. A successful retry consumes the transfer and records a new native session.

The Rust worker opens a fresh provider session for merge-back. Matching the Node recording requires retaining the target session and testing both sibling transfers with the same provider fixtures. Coverage also remains open for the transfer's committed state after a provider turn starts and then fails, and for the exact WebSocket receipt and event sequence against Node.

## Project coordination parity baseline

Run on Windows against checkout `4df4e18dfe3feea3d2b2db0d6ebbd24e73e61470`. The historical source pin remains `22f4ae05`. These runs used the unchanged TypeScript CLI and server at the current checkout as the reference, with Rust Anything 5.1.1, Node 26.10.0, pnpm 12.14.0, and Rust/Cargo 1.98.0. The recorded corpora were replayed from scratch copies with isolated state. Reports and additional recordings are under `.t3/project-parity-4df4e18/`.

| Surface                                          | Reference result                                                    | Rust result                                                                                                                                                                                                                   |
| ------------------------------------------------ | ------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Existing CLI corpus                              | 9/9                                                                 | 9/9, zero fallback                                                                                                                                                                                                            |
| Existing HTTP corpus                             | 24/24                                                               | 24/24 through the HTTP relay, 6/24 fallback                                                                                                                                                                                   |
| Historical CLI recording with project validation | Eleven cases recorded                                               | 9/11, zero fallback. The blank add path and remove identifier both exited 1. Node logged the error and stack to stdout while Rust used stderr. The recordings contained generated wildcards.                                  |
| Project mutations and local bearer               | Existing Rust cases exercise the original receipt and event formats | 6/6 in `project_cli`                                                                                                                                                                                                          |
| Provider process and worktree behavior           | Existing provider fixtures are the reference                        | 2/2 in `provider_threads`. Covers fixture-backed switching, browser-dispatched fork, retry after rejected merge-back, queue recovery, and Claude invalid-session recovery.                                                    |
| Standalone server                                | Node reference WebSocket smoke passed                               | 1/1 in `standalone_serve`, using the packaged asset fixture without Node. The legacy `websocket.test.mjs --serve` harness stops first at its assertion that discovery was proxied. Standalone Rust serves discovery directly. |
| Authenticated HTTP relay                         | Original WebSocket smoke passed its bound-client flow               | The relay smoke reaches the DPoP bootstrap-token exchange and receives HTTP 401 instead of 200. Full authenticated relay parity remains open.                                                                                 |

The original provider-switch fixture passed the queued Codex-to-Claude case. The two sibling merge-back fixtures and the leading-space project path passed on a targeted rerun with a 60-second test timeout. The original Windows worktree suite still has one baseline failure where its literal path comparison expects a slash and the implementation returns a backslash.

The focused Windows [project CLI corpus](project-cli-parity/rust/app-cases/) uses the default INFO log level and a disposable home per case. It records successful add, tracked-folder add, rename, repeated rename, and remove commands. The rejection cases cover blank paths, tracked folders, identifiers, and titles, including validation precedence and an archived project. Cold-home cases preserve the migration log, with one case verifying ANSI color. Rust applies its full schema and prints the migration names from the shared Node schema through migration 127.

Rust Anything 5.1.1 replay passed 13/13 on Node 26.10.0 and 13/13 on Rust with zero fallback. The previous Rust binary passed 5/13 at the default level. The root CLI baseline still passed 9/9 with zero fallback, and the Rust `project_cli` suite passed all eight tests, including a two-migration upgrade. The obligations report counted thirteen project inputs. Its detector did not identify the Effect CLI commands or flags, so the case replay supplies the behavior evidence.

Run the project replay from the repository root after building `t3.exe`. Set `T3_CLI_PARITY_ORIGINAL` to the same revision's `apps/server/src/bin.ts` if the installed Node dependencies are in another checkout.

```powershell
$t3Cli = Join-Path $env:CARGO_TARGET_DIR 'debug/t3.exe'
$projectCorpus = Join-Path $PWD 'rust/project-cli-parity'
$projectHarness = Join-Path $PWD 'rust/app/tests/node_cli_parity.mjs'
(Get-Content (Join-Path $projectCorpus 'rust/app-cases/rust-anything.json') -Raw | ConvertFrom-Json).recorded |
  ForEach-Object {
    rust-anything app replay $projectCorpus --case $_
    if ($LASTEXITCODE) { throw "Node replay failed for $_" }
  }
rust-anything app replay $projectCorpus --build "node $projectHarness --project-capture $t3Cli"
```

To rerun the focused Rust gates, build both manifests in the handoff above, use the corresponding binaries with `app replay`, and run the existing fixture suites:

```powershell
cargo test --locked --manifest-path rust/app/Cargo.toml --test project_cli --test provider_threads --test standalone_serve -- --test-threads=1
node rust/http-baseline/websocket.test.mjs
node rust/http-baseline/websocket.test.mjs $t3HttpBuild
rust-anything obligations . --evidence --json
```

Rust Anything executed the obligations inventory. Its root evidence covers nine CLI cases and does not associate the separately nested HTTP corpus. Treat the inventory as coverage evidence, with the replay and integration suites supplying the observed behavior. The existing merge-back gap remains outside the first project slice, which uses fresh provider sessions. The new project flow still needs a single end-to-end Rust acceptance case for context delivery, a worker worktree, and coordinator switching. Keep the legacy relay authentication and CLI formatting differences in the migration ledger. The native project flow needs its own authorization and transport assertions.

### Project coordination storage

The Rust CLI accepts a JSON request on stdin. Use the existing T3 project ID. A write includes the revision returned by the last overview. An out-of-date revision returns a conflict and leaves the stored state intact.

```powershell
'{"operation":"overview","projectId":"<project-id>"}' | t3 project coordinate
'{"operation":"instructions","projectId":"<project-id>","expectedRevision":0,"text":"Use fixture providers"}' | t3 project coordinate
```

The other operations are `remember`, `editDecision`, `forget`, `createTask`, `updateTask`, and `selectCoordinator`. When the Rust server owns the state directory, the CLI sends requests through the local bearer-authorized endpoint. State lives in `userdata/project-coordination.sqlite`. The store follows [Recall's explicit, source-linked memories](https://github.com/Thelost77/recall#explicit-memory-commands) and [Beads' durable task IDs](https://github.com/gastownhall/beads). T3 uses its existing project and thread IDs to verify ownership and SQLite transactions to serialize updates.

### Project coordinator and worker dispatch

Run these requests against a running Rust T3 server. Fetch the current revision with `overview` before a new request. To retry the same request after an interruption, reuse the original revision and idempotency key.

```powershell
'{"operation":"send","projectId":"<project-id>","expectedRevision":1,"idempotencyKey":"propose-tests","providerInstanceId":"claudeAgent","model":"<model>","text":"Propose a task for the test changes."}' | t3 project coordinate
'{"operation":"launch","projectId":"<project-id>","expectedRevision":3,"idempotencyKey":"approved-tests","taskId":"<task-id>","providerInstanceId":"codex","model":"<model>"}' | t3 project coordinate
```

The coordinator proposes work in its thread. Use `createTask` to record an approved task and `launch` to run it. Include `taskId` on a later `send` to continue the existing worker. A coordinator provider or model change opens a fresh thread once the preceding turn finishes. The new thread receives bounded project instructions, decisions, and task summaries.

The worker starts in an isolated worktree from the primary checkout's current commit. Subsequent turns verify that the branch still contains that commit. The dispatch intent persists the thread ID and worktree before native job submission. The native receipt lets an identical retry return the same run. The current CLI flow uses a single local Git checkout, installed Rust-supported providers, and explicit user approval for each launch.

Reference patterns include [Gas Town's isolated worker lifecycle](https://github.com/gastownhall/gastown/blob/main/docs/concepts/polecat-lifecycle.md), [the OpenAI Agents SDK's filtered handoff context](https://github.com/openai/openai-agents-python/blob/main/docs/handoffs.md), and [Temporal's independent child execution identity](https://github.com/temporalio/documentation/blob/main/docs/design-patterns/child-workflows.mdx). T3 uses its own native jobs, receipts, worktree metadata, and provider adapters.

The Windows dispatch fixture exercised an interrupted enqueue after worktree creation, restarted the server, and verified a single worker run and an identical replay receipt. The focused Rust suites passed 11 tests. Rust Anything replay passed 9 CLI cases with zero fallback and 24 HTTP relay cases with six fallbacks. A live smoke completed with Claude Haiku as coordinator and GPT-6.2 Sol as the Codex worker. The first attempt using GPT-5.4 mini was rejected by the connected Codex account. A new launch key retried the approved task successfully.

### Tauri Projects view

Run the Tauri migration app with `T3CODE_TAURI_RUST_SERVER` set to the absolute path of the Rust `t3` executable. Choose **Projects → Open Projects**. The view uses Tauri's asynchronous protocol with Rust-rendered forms. The desktop keeps the sidecar bearer in Rust and opens worker approvals in the existing thread window. A sidecar without project coordination displays an unavailable message.

The Windows desktop smoke used the native menu and the real Rust sidecar with fixture providers. It covered the coordinator conversation, a saved decision, task approval and worktree dispatch, a linked pull request in the task view, switching to Codex, native worker-thread navigation, and reading the same project after restarting the desktop and sidecar. The Tauri test suite passed eight tests. Rust Anything replay passed 9 CLI cases without fallback and 24 HTTP relay cases with the existing six fallbacks.

### Turn controls and title generation

Run the shared fixture from the repository root with the Node CLI and then with a freshly built Rust CLI. Both runs use disposable state, local MCP credentials, and fake providers.

```powershell
node rust/app/tests/codex_turn_parity.mjs
cargo build --locked --manifest-path rust/app/Cargo.toml
node rust/app/tests/codex_turn_parity.mjs rust/app/target/debug/appz-code.exe
```

The shared fixture covers Codex, Claude, Antigravity, Pi, OpenCode 1 and 2, and Muse titles. OpenCode uses a temporary session with explicit permissions and deletes it after generation. Rust owns a local OpenCode process for each title request. Muse starts a dedicated read-only SDK host in a temporary workspace and uses the last completed assistant message. The fixture also covers MCP fresh context and structured output.

Private title launches resolve the selected instance with `serve::provider_configuration::{environment, launch_config}`, the helpers turns use, so stored credentials and external secret references work. Excluded environment rows are dropped before resolution and cannot unlock a vault. Disabled instances are rejected before anything is resolved. Executable lookup goes through `provider_run::binary_on_instance_path` and `provider_run::pi::command`. Pi applies the title argument allowlist and strips explicit extension and tool arguments.

A managed Codex title owns a `codex_managed::Broker` and runtime lease until its children exit. Both the MCP listing and the title command use the broker's executable, environment, and launch arguments. An explicit managed selection that cannot be prepared keeps the seed and reports the error without trying another provider. The fixture covers a successful managed title with a fake runtime, account store, and `op` CLI, and a signed-out instance on Rust.

A Codex turn has one `turn/steer` request in flight. Direct steers (`native_provider_steers`) go first, then queued messages promoted to Steer (`native_queued_steers`). A rejected direct steer becomes a queued run when the turn ends; a rejected promotion leaves the queued run in place.

A promoted message stays a queued run until the provider acknowledges it, so its text, attachments and model pick are read at send time. A target whose turn has not started, or is restarting, parks it (`steerWhenReadyRunId`); it stays editable until a running turn can take it, and only a caller allowed any turn may park one. Promoting a command only moves it first, and promoting over a running `/compact` stops the compaction. Node also steers Claude, Cursor, Kiro, Muse, OpenCode and Pi turns; Rust has no live input for them, direct or promoted. Run the shared fixture with `--queue` and `--force-stop` as well.
