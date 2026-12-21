# Agent Note: Transport-Layer Resilience (Multi-Base-URL Failover, HTTP/1.1 Downgrade, Timed Pause `off_until`, Cascading Loop Guard)

Status: implemented
Date: 2026-12-20
Scope: `ponyllm-core`, `ponyllm-config`, `ponyllm-server`, `ponyllm-cli`

## Problem

Single-provider upstream deployments frequently hit four transport-layer failure modes that key-level failover alone cannot solve:
1. **Single-endpoint outage**: A provider's primary `base_url` returns 502/503/504 or suffers a regional network outage while a backup mirror/CDN endpoint is healthy. Without per-provider `fallback_base_urls`, healthy API keys are needlessly penalized or requests fail completely.
2. **HTTP/2 / TLS middlebox incompatibility**: Certain upstream proxies or CDNs fail intermittently with HTTP/2 `GOAWAY`, `RST_STREAM`, `PROTOCOL_ERROR`, or TLS framing errors that succeed immediately over HTTP/1.1.
3. **Manual maintenance / scheduled downtime**: Operators temporarily disable a provider or upstream key during maintenance or quota resets and forget to re-enable it. A timed pause (`off_until` UNIX timestamp) lets them schedule automatic wake-up without manual intervention.
4. **Cascading gateway loops**: When multiple `ponyllm` instances (or external gateways) are chained, a misconfigured upstream URL pointing back to an upstream gateway can trigger an infinite amplification loop.

## Decision

Introduce a self-contained `ponyllm_core::transport_resilience` module and wire it across configuration, `UpstreamExecutor`, `ApiKeyEntry`, `AppState`, and Axum data-plane middleware:

1. **Multi-Base-URL Failover (`BaseUrlHealthTracker` + `fallback_base_urls`)**:
   - `ProviderSection` / `ProviderConfig` accept `fallback_base_urls: Vec<String>`.
   - `BaseUrlHealthTracker` tracks per-base-URL failure streaks with exponential cooldown (30s → 480s) and automatic recovery. Healthy base URLs are tried first in configured order; cooling URLs trail at the tail as last-resort fallback.
   - `UpstreamExecutor::send_with_transport_resilience` rewrites the endpoint suffix cleanly (`rewrite_url_with_base`) and fails over immediately on transport errors or gateway 5xx (`502/503/504/520..=529`) before penalizing the API key.

2. **Automatic HTTP/2 → HTTP/1.1 Downgrade (`Http1FallbackRegistry`)**:
   - `client.rs` adds `try_create_http1_only_upstream_http_client_with_timeout` / `create_http1_only_upstream_http_client_with_timeout` (`.http1_only()`, preserving `redirect::Policy::none()` and proxy settings).
   - `Http1FallbackRegistry` pins affected `host:port` entries to HTTP/1.1 for 10 minutes (TTL 600s) when `is_h2_or_tls_downgrade_message` matches an upstream error, retrying the failed attempt immediately over the HTTP/1.1-only client.

3. **Timed Pause & Auto-Wake (`off_until`)**:
   - `ProviderSection` / `ProviderConfig` and `KeySection` / `ApiKeyEntry` accept `off_until: Option<i64>` (UNIX seconds).
   - `ApiKeyEntry::current_state()` returns `KeyState::CoolingDown` while `now < off_until` and automatically resumes `KeyState::Active` once `now >= off_until`.
   - `AppState::resolve_routed_targets_full` filters out providers where `is_off_until_active(p.off_until, now)` is true.

4. **Cascading Gateway Loop Guard (`Via` / `X-Pony-Hops` → HTTP 508)**:
   - `GatewaySection` / `GatewayConfig` accept optional `gateway_id: Option<String>` (auto-generated `node-<hex>` when omitted) and `max_hops: Option<u32>` (default `8`).
   - `loop_guard_middleware` runs on `/v1/*` after authentication, strips spoofed internal propagation headers (`x-pony-outbound-via`, `x-pony-outbound-hops`), checks `Via` for self-loops (`ponyllm/<node_id>`) and `X-Pony-Hops >= max_hops` (failing closed on malformed values), returns HTTP `508 Loop Detected` (OpenAI or Anthropic error envelope), and propagates validated outbound `Via` + `X-Pony-Hops` to `UpstreamExecutor::build_headers`.

## Alternatives considered

- **Global HTTP/1.1 disablement**: Disabling HTTP/2 globally would degrade multiplexing and latency for healthy providers. Per-host TTL fallback (`Http1FallbackRegistry`) isolates downgrade strictly to failing hosts and self-heals after 10 minutes.
- **Background timer tasks for `off_until`**: Spawning per-key/per-provider timers adds lifecycle complexity and reload drift. Pure wall-clock comparison (`now < off_until`) at routing/selection time is lock-free, survives reloads, and never leaks tasks.
- **Loop detection before authentication**: Rejecting unauthenticated requests with 508 would let external scanners probe internal `gateway_id` values and `max_hops` limits. Running `loop_guard_middleware` inside `auth_middleware` prevents unauthenticated information disclosure while still protecting open-mode gateways.

## Consequences

- Zero breaking changes to existing TOML configs (`fallback_base_urls`, `off_until`, `gateway_id`, and `max_hops` all default safely).
- Both streaming and non-streaming upstream calls share `send_with_transport_resilience`, ensuring consistent failover and HTTP/1.1 downgrade behavior.
- Outbound upstream requests now carry RFC-compliant `Via` and `X-Pony-Hops` headers when traversing `/v1/*` routes.
