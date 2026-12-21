# Agent Note: Data-Plane Lightweight Middleware Pipeline (5 Stages + Built-in Middlewares + Timeout Fail-Open)

Status: implemented
Date: 2026-12-20
Scope: `ponyllm-core`, `ponyllm-config`, `ponyllm-server`, `ponyllm-cli`

## Problem

Operators frequently need cross-cutting request/response governance on the LLM data plane—such as injecting organization-wide system instructions, capping `max_tokens` to prevent runaway spend, blocking or redacting sensitive keywords in JSON and SSE streams, and stamping custom audit/trace headers—without forking route handlers or risking availability when a hook stalls.

## Decision

Introduce a 5-stage, zero-overhead-when-empty `MiddlewarePipeline` in `ponyllm-core::middleware` and wire it into `/v1/chat/completions`, `/v1/messages`, and `/v1/responses`:

1. **5 Lifecycle Stages (`DataPlaneMiddleware` trait)**:
   - `on_request(ctx, body)`: runs after JSON deserialization, before routing (can mutate request JSON or return `MiddlewareAction::Reject`).
   - `on_account(ctx)`: runs with authenticated `gateway_key_id` / `user_id` populated.
   - `on_provider(ctx, upstream_body)`: runs right before upstream dispatch for a concrete `(provider_name, physical_model, target_url)`, allowing payload customization and safe extra upstream headers (credential/hop-by-hop headers like `Authorization`, `x-api-key`, `Host` are blocked).
   - `on_sse_event(ctx, event_data)`: runs per SSE `data:` frame via `wrap_sse_body_with_middleware` (bounded 1 MiB frame buffer, zero-overhead bypass when pipeline is empty).
   - `on_response(ctx, response_body)`: runs on non-streaming JSON responses and attaches `ctx.response_headers`.

2. **Strict Timeout Fail-Open**:
   - Each hook call runs under `tokio::time::timeout` (defaults: 50ms for request/account/provider/response, 10ms for SSE frames; configurable `timeout_ms` clamped to `1..=5000`).
   - Timeouts and internal errors log a warning, increment `fail_open_count()`, and continue with the previous state. Explicit `MiddlewareAction::Reject` verdicts are honored immediately in OpenAI or Anthropic error format.

3. **Declarative Built-in Middlewares (`[[gateway.middlewares]]`)**:
   - `system_prompt_inject`: prepends system instructions for OpenAI `messages`, Anthropic `system`, and Responses `instructions`.
   - `max_tokens_clamp`: caps `max_tokens`, `max_completion_tokens`, and `max_output_tokens`.
   - `header_inject`: injects configured safe upstream headers and downstream response headers.
   - `content_filter`: blocks requests containing forbidden keywords (HTTP 400 `content_policy_violation`) and redacts configured substrings in both JSON responses and SSE frames.
   - `request_audit_tag`: stamps stage-traversal response headers (`x-pony-mw-pipeline`).

## Alternatives considered

- **Tower/Axum HTTP-layer middleware only**: Tower layers see raw bytes before/after protocol parsing and cannot observe resolved `provider_name`, `physical_model`, or individual SSE `data:` payloads without re-parsing JSON twice. Placing the pipeline at the data-plane route boundary gives structured access to all 5 stages while keeping `pipeline.is_empty()` zero-cost.
- **Fail-Closed on middleware timeout**: Failing closed would turn a slow enrichment/audit hook into a gateway-wide outage. Fail-Open preserves inference availability while surfacing `fail_open_count` and structured warnings for operators.

## Consequences

- Existing deployments with no `[[gateway.middlewares]]` configured incur zero extra allocations or stream wrapping.
- Hot-reloading config via `reload_config_with_pools` automatically rebuilds `AppState::middleware_pipeline`.
- Provides the reusable hook substrate for upcoming P1/P2 features (bidirectional PII masking in Item 4 and OpenTelemetry instrumentation in Item 7).
