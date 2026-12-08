# T3 Code Rust migration decisions

## ADR 1 — Server and CLI first

The requested order is the server and `t3` CLI, followed by replacement web, desktop, and mobile clients. The migration starts from upstream commit `22f4ae05`. During the server milestone, the existing clients are compatibility consumers for the Rust server.

## ADR 2 — Preserve the observable contracts

Use Rust Anything recordings for CLI output and exit codes and for HTTP responses. Exercise WebSocket RPC, streaming events, authentication, existing SQLite data and migrations, provider subprocesses, and client reconnects with integration tests using isolated state. Preserve CLI flags, environment variables, and the wire and disk formats through the server cutover. Use recorded provider fixtures for baseline tests.

Keep bridges temporary. Port server units incrementally and retain the Node server as a fallback until the Rust server passes parity checks with zero fallback. Choose the client frameworks once the server contract is covered.

## ADR 3 — Reuse the HTTP transport and preserve MIME defaults

The loopback HTTP proxy uses the Hyper client from the existing `hyper-util` crate. Axum wraps Hyper's incoming response directly and Hyper sends Axum's request body directly. This preserves streaming and WebSocket upgrades with zero new crates. Removing the proxy's `reqwest` dependency reduced its lockfile from 99 to 57 package entries. [Hyper client](https://docs.rs/hyper-util/latest/hyper_util/client/legacy/struct.Client.html) and [Axum body adapter](https://docs.rs/axum/latest/axum/body/struct.Body.html).

The attachment port uses standard-library string operations and the allowlisted defaults from the pinned Effect MIME catalog. `mime_guess` exposes lists of associated extensions. T3 Code depends on Effect's specific default, including the distinction between an exact `image/tiff` input and one with parameters. The integration test compares both forms across the full pinned catalog. [Candidate API](https://docs.rs/mime_guess/latest/mime_guess/fn.get_mime_extensions_str.html) and [original attachment MIME code](../apps/server/src/imageMime.ts).

## ADR 4 — Preserve asset byte-range decisions

Existing Rust range parsers model general HTTP ranges and validate them with a `u64` file size. T3 Code accepts one range, ignores malformed and multipart headers, and applies JavaScript's safe-integer limit to the final offsets. The Rust port uses the standard library and compares decimal bounds before clamping so oversized or reversed inputs retain the original decision. The server bridge preserves BigInt offsets and lengths. [http-range API](https://docs.rs/http-range/latest/http_range/struct.HttpRange.html) and [http-range-header parser](https://docs.rs/http-range-header/latest/http_range_header/fn.parse_range_header.html).

## ADR 5 — Preserve download filenames

The asset addon uses `percent-encoding` 2.3.2 to encode the extended filename. The HTTP baseline already uses this crate and it adds no transitive dependencies to the addon. The standard library handles control characters and the UTF-16 fallback. A generic Content-Disposition builder does not specify T3 Code's fallback behavior for surrogate pairs or its exact percent-encoding set. [Percent-encoding API](https://docs.rs/percent-encoding/2.3.2/percent_encoding/).

## ADR 6 — Preserve static cache revalidation

The asset addon matches weak entity tags with standard-library string operations and the existing JavaScript whitespace rules. T3 Code compares tokens after splitting on every comma, accepts a wildcard in a list, and treats either spelling of the weak prefix the same. Generic HTTP validators use the structured `"*" / #entity-tag` grammar. `Date.parse` stays at the HTTP boundary because existing callers can send dates outside the three formats accepted by `httpdate`. [Entity-tag list grammar](https://docs.rs/http-semantics/latest/http_semantics/validator/index.html) and [HTTP date parser](https://docs.rs/httpdate/latest/httpdate/fn.parse_http_date.html).

## ADR 7 — Reject MCP Origin headers before proxying

The existing Axum middleware can return the MCP transport's empty `403` for requests with an Origin header. This applies only to the methods and exact path covered by the original transport. The Origin check runs in both browser CORS modes and has its own rollback switch. Originless requests still run through Node authentication. A general-purpose CORS layer adds response headers and would need separate rejection handling to reproduce this transport policy. [Axum middleware](https://docs.rs/axum/latest/axum/middleware/).

## ADR 8 — Resolve development origins at startup

The Rust front door builds preflight responses using the effective origin list produced once by the existing Node launcher. The launcher shares origin-list composition with the server and uses its WHATWG URL parser, including IDNA and default-port normalization. Reusing that parser avoids adding a Rust URL implementation and its Unicode dependencies while the Node launcher is still required. The browser CORS rollback switch delegates preflights to Node, as do duplicate and non-ASCII Origin header values. [Rust URL origin semantics](https://docs.rs/url/latest/url/enum.Origin.html).

## ADR 9 — Serve anonymous session reads from the startup descriptor

The original auth service captures the public session descriptor when it starts. The Rust front door reads the credential-free response once from its loopback child and serves it for anonymous `GET` and `HEAD`. The probe validates identity encoding, content length, and the public anonymous shape. Origin-bearing responses reuse the browser preflight origin matching and retain the original `Vary` field. A denied development origin receives no allow-origin header. Credentialed requests and origin checks outside the Rust policy go through the original handling. The Rust route falls back if probing fails or the child exits.

## ADR 10 — Classify immutable Vite assets when loading the manifest

The asset addon reuses `serde_json` to validate the manifest and identifies fingerprinted paths at startup. The HTTP handler uses that set for membership checks and keeps HTML revalidatable. If Rust declines the input, the Effect decoder handles it, including JavaScript strings with lone surrogates. [Vite manifest format](https://vite.dev/guide/backend-integration.html) and [serde_json decoder](https://docs.rs/serde_json/latest/serde_json/fn.from_str.html).

## ADR 11 — Stream packaged build files in Rust

The Rust front door reads the packaged root and fingerprinted file types from the Node launcher. It resolves listed files under that root, derives validators from the open handle, and bounds each stream to the observed file size. Tokio supplies file reads, and the existing body adapter streams identity and compressed responses. One `async-compression` reader handles Brotli, gzip, and zlib-framed HTTP deflate after T3 Code's encoding negotiation. The live tests compare the decoded bytes and response headers in both modes, since valid compressed byte streams can differ across encoders.

Rust checks `If-None-Match` before `If-Modified-Since` and uses the same weak-tag matcher as the Node addon. It checks validators before negotiating a response body. Node handles dates outside the canonical HTTP format and repeated or non-ASCII validator headers so its broader parsing behavior stays available.

Packaged HTML uses the shared file stream and compression, keeps T3 Code's frame protections, and sends `Cache-Control: no-cache`. HTML receives fresh responses even when deployment preserves its size and modification time. Settings links and UUID-based thread links use their regular nested `index.html` when present and use the entry page when the nested index is absent. The original router handles symlinked indexes, failed lookups other than missing files, and other URL shapes.

## ADR 12 — Rate provider versions with the existing semver code

The Antigravity port rates a runtime version against the bundled manifest's compatibility policy, as Node's `satisfiesSemverRange` does. `provider_status::semver::satisfies_range` ports that function onto the crate's existing `Semver` parser with `regex`, which the crate already uses. Node's function covers only the subset the manifest uses: `||` groups, the `^`, `>=`, `>`, `<=`, `<` and `=` operators, and partial versions. It rejects ranges it does not cover, such as `~1`, where a full semver implementation would accept them. `node-semver` would add `miette`, `nom`, `thiserror` and `bytecount` and would accept those ranges, which changes the ratings. The unit test pins the cases where they would differ. [node-semver range API](https://docs.rs/node-semver/latest/node_semver/struct.Range.html) and [original range check](../packages/shared/src/semver.ts).
