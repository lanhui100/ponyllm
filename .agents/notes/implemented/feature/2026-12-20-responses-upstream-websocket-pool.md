# Agent Note: Responses API Upstream WebSocket Persistent Pool & Incremental Delta Forwarding

- Status: implemented
- Date: 2026-12-20
- Scope: `crates/ponyllm-core/src/responses_ws.rs`, `crates/ponyllm-core/Cargo.toml`, `crates/ponyllm-config/src/config.rs`, `crates/ponyllm-server/src/{config,state}.rs`, `crates/ponyllm-server/src/routes/responses.rs`, `crates/ponyllm-cli/src/{main,wizard}.rs`, `crates/ponyllm-server/tests/responses_ws_tests.rs`

## Problem
Multi-turn agentic workloads hitting `/v1/responses` over plain HTTP incur repeated TLS/HTTP handshake latency and re-transmit full conversation context on every turn. When an upstream provider supports OpenAI's Responses WebSocket transport, reusing a persistent WebSocket connection and forwarding incremental `previous_response_id` delta turns cuts turn-to-turn latency—provided that stale/half-open pooled sockets are detected before reuse and upstreams without WebSocket support degrade seamlessly to full HTTP without client-visible errors.

## Decision
Implement `ResponsesWsPool` in `ponyllm-core::responses_ws` and wire it into `/v1/responses` under `[gateway.responses_ws]`:

1. **Zero-New-Dependency RFC 6455 Transport (`WsConn`)**: Implements RFC 6455 HTTP/1.1 Upgrade (`Sec-WebSocket-Key`/`Accept` via `ring::digest::SHA1_FOR_LEGACY_USE_ONLY` + `base64`), client frame masking (RFC 6455 §5.3), fragmented message reassembly (capped at 16 MiB), and TLS via `tokio-rustls` + `rustls-native-certs` (all already in `Cargo.lock`).
2. **Per-Key Persistent Pool & Silent Ping/Pong Liveness Probe**: Pools idle connections keyed by `(provider, ws_url, sha256(api_key))` with bounded `max_idle_per_key` and `idle_ttl_secs`. Before reusing an idle connection, `probe_alive` sends an RFC 6455 `Ping` frame with a 4-byte nonce and awaits a matching `Pong` within `ping_timeout_ms`, discarding half-open/dead sockets silently.
3. **Incremental Delta Forwarding**: Tracks `last_response_id` per pooled socket; when a follow-up request chains via a matching `previous_response_id`, `checkout` prefers that warm socket and `build_ws_create_frame` marks `"incremental": true` while stripping redundant `instructions` already established on the connection (preserving the untouched full `req_val` for HTTP fallback).
4. **Pre-Commit Seamless Full-HTTP Fallback**: `execute_stream` awaits the first valid non-error Responses event before returning `Ok` and committing HTTP 200 SSE. Any handshake/404/426/timeout/IO error returns `ResponsesWsError::FallbackToHttp`, causing `/v1/responses` to fall through transparently to the existing full HTTP `UpstreamExecutor`.

## Alternatives considered
- **Adding `tokio-tungstenite` dependency**: Pulls additional transitive crates and TLS feature unification complexity into the workspace. A focused ~450-line RFC 6455 client over existing `tokio` + `tokio-rustls` + `ring` + `base64` compiles with zero new dependencies and gives exact control over Ping/Pong probing and pre-commit buffering.
- **Committing HTTP 200 SSE before upstream WS responds**: Cannot recover via HTTP fallback if the upstream rejects WebSocket upgrade with 404/426. Buffering until the first valid WS event guarantees zero client-visible breakage on HTTP-only upstreams.

## Consequences
- Enabled opt-in via `[gateway.responses_ws] enabled = true`; zero overhead when disabled.
- Responses served over WebSocket include diagnostic headers `x-pony-transport: websocket`, `x-pony-ws-reused`, and `x-pony-ws-incremental`.

## Verification
- Core unit tests: `cargo test -p ponyllm-core --lib responses_ws`
- Server integration tests (WS reuse, incremental delta, SSE streaming, and HTTP-only fallback): `cargo test -p ponyllm-server --test responses_ws_tests`
- Review-only invariant: TLS root certificates for `wss://` rely on `rustls-native-certs`; containerized deployments must include OS CA certificates (`ca-certificates`).
