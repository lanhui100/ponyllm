# Agent Note: Bidirectional Outbound Prompt Masking & Streaming Restoration

- Status: implemented
- Date: 2026-12-20
- Scope: `crates/ponyllm-core/src/masking.rs`, `crates/ponyllm-config/src/config.rs`, `crates/ponyllm-server/src/{config,state}.rs`, `crates/ponyllm-cli/src/{main,wizard}.rs`, `crates/ponyllm-server/tests/masking_tests.rs`

## Problem
When proxying enterprise or developer prompts to third-party LLM providers, sensitive entities (emails, internal IPv4 addresses, API keys/tokens, phone numbers, or custom domain secrets) can leak upstream. Naive one-way redaction breaks downstream workflows because the model's reply cannot be correlated back to the original entities; random per-request placeholders break KV-cache prefix affinity across multi-turn conversations and failover retries; and naive chunk-by-chunk SSE replacement fails whenever a placeholder token is split across two streaming deltas.

## Decision
Implement bidirectional prompt masking as a built-in `DataPlaneMiddleware` (`BidirectionalMaskingMiddleware`) layered directly onto the 5-stage middleware pipeline:

1. **Built-in & Custom Sensitive Detectors (`MaskingEngine`)**: Supports built-in `email`, `ipv4`, `api_key`, and `phone` regex detectors plus declarative `custom_rules` (`category` + `pattern`) under `[gateway.masking]`. Large base64/data-URL strings (>64 KiB) are skipped to prevent CPU DoS, and protocol metadata fields (`model`, `role`, `type`, `id`, etc.) are preserved untouched.
2. **`Never mask` Whitelist**: Case-insensitive exact literals or domain suffixes (`example.com` matches `bob@example.com` and `api.example.com`) that are guaranteed never to be masked.
3. **Route-Consistent Deterministic Placeholders**: Computes `<<PONY_<CAT>_<8HEX>>>` via `SHA-256(salt : category : original)`. The same entity maps to the exact same placeholder across turns, failover attempts, and prompt-cache prefixes.
4. **Streaming Cross-Chunk Restoration (`StreamUnmasker`)**: Maintains a bounded sliding tail buffer per request (`request_id`) in `on_sse_event` across OpenAI Chat Completions, Anthropic Messages, and OpenAI Responses SSE schemas so placeholders split across arbitrary token boundaries are reassembled and restored in real time, then flushed on terminal finish events.
5. **Per-Key Force Masking & Zero-Overhead Bypass**: Adds `force_masking: bool` to `GatewayKeyEntry`. When both `[gateway.masking].enabled` is `false` and no active key sets `force_masking = true`, `build_masking_middleware` returns `None` so zero middleware overhead is incurred.

## Alternatives considered
- **Random UUID placeholders per request**: Simpler to implement, but breaks prompt-cache prefix reuse across multi-turn chats and causes inconsistent placeholders across upstream failover retries.
- **Buffering the entire SSE stream before restoring**: Guarantees placeholder restoration, but destroys Time-To-First-Token (TTFT) for streaming clients. The bounded `StreamUnmasker` prefix buffer preserves streaming latency while still restoring split tokens.
- **Hardcoding masking inside each route handler**: Duplicates logic across `/v1/chat/completions`, `/v1/messages`, and `/v1/responses`. Implementing `DataPlaneMiddleware` automatically integrates with all middleware-enabled routes, hot reload, and fail-open timeouts.

## Consequences
- Operators can enable global masking under `[gateway.masking]` or enforce it selectively per gateway key via `force_masking = true`, with `x-pony-masked-entities` response headers surfacing masked entity counts.
- `AppState::reload_config_with_pools` rebuilds the middleware pipeline with updated masking rules and key scopes on hot reload.
- In-flight masking sessions are keyed by `request_id` in a `DashMap` with a safety cap; abandoned SSE streams are evicted on flush or cap enforcement (further TTL cleanup can be refined during review).

## Verification
- Unit tests: `cargo test -p ponyllm-core --lib masking`
- Config & TOML roundtrip tests: `cargo test -p ponyllm-config`
- Server integration tests (JSON masking, split-chunk SSE restoration, per-key `force_masking`): `cargo test -p ponyllm-server --test masking_tests`
- Review-only invariant: operators using multi-node HA should set an explicit `[gateway.masking].deterministic_salt` so deterministic placeholders stay identical across nodes and restarts.
