# Migration checkpoint

The source baseline is T3 Code `22f4ae05` with server version `0.1.13`. See [MAP.md](MAP.md) for the current ports and [DECISIONS.md](DECISIONS.md) for the server-first order. Rust Anything 5.0.1 generated the inventory and bridges. The obligation registry in the current Rust Anything docs requires a newer CLI release.

## Reproduce on Windows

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
