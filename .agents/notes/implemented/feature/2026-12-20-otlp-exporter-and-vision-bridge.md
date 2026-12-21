# Agent Note: Standard OTLP Async Batched Exporter & Vision Side-Model Fallback Bridge

Status: implemented

## Problem

1. **Observability integration**: PonyLLM's internal `EventBus` records rich per-request lifecycle and token-usage telemetry, but operators running OpenTelemetry-compatible stacks (Jaeger, Grafana Tempo, Datadog, Honeycomb, OTel Collector) had no native OTLP exporter, and naive synchronous export risks stalling the inference hot path during collector outages.
2. **Multimodal compatibility with text-only models**: When clients send image blocks (`image_url`, Anthropic `image`, Responses `input_image`) to a text-only primary model (such as a reasoning or coding model whose `input_types` only contains `["text"]`), the gateway previously rejected the request with `400 unsupported_modality`.

## Decision

1. **OTLP/HTTP JSON Async Batched Exporter (`crates/ponyllm-core/src/otlp_exporter.rs`)**:
   - Configured under `[gateway.otlp]` (`enabled`, `endpoint`, `service_name`, `batch_size`, `flush_interval_ms`, `soft_watermark`, `hard_watermark`, `shed_normal_above_soft`, `export_timeout_ms`, `sample_rate`, `headers`).
   - Implements `Projection` on `EventBus`, converting terminal events (`RequestCompleted`, `RequestFailed`, `StreamCompleted`, `StreamFailed`, `StreamCancelled`) into standard OTLP/HTTP JSON `ExportTraceServiceRequest` payloads (`resourceSpans` -> `scopeSpans` -> `spans`) with `gen_ai.*` semantic attributes (`gen_ai.system`, `gen_ai.request.model`, `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `gen_ai.usage.cached_tokens`, `http.response.status_code`).
   - Enforces **dual-watermark backpressure**: reaching `soft_watermark` triggers an immediate early batch flush via `Notify` and optionally sheds `Normal`-priority spans while preserving `High`-priority error/failure spans; reaching `hard_watermark` drops new spans non-blockingly with atomic counters so telemetry never blocks inference.
   - Supports hot-reload via `OtlpExporter::update_config` in `AppState::reload_config`.

2. **Vision Side-Model Fallback Bridge (`crates/ponyllm-core/src/vision_bridge.rs` + `routes/gate.rs`)**:
   - Configured under `[gateway.vision_bridge]` (`enabled`, `vision_model`, `prompt_template`, `timeout_ms`, `max_images`, `max_tokens`).
   - Wired across `/v1/chat/completions`, `/v1/messages`, and `/v1/responses`: when `required_modalities` includes `"image"` and no resolved primary target supports `"image"`, the gateway validates each image URL/data-URI, invokes the configured vision-capable side model (supporting both OpenAI Chat and Anthropic Messages upstreams), replaces image blocks in-place with `[Image N Description]: ...` text blocks, and forwards the enriched text-only request to the primary model while setting `x-pony-vision-bridged: true` and `x-pony-vision-model`.

## Alternatives considered

- **Pulling in the full `opentelemetry` + `opentelemetry-otlp` + `tonic` crate graph**: Rejected to avoid adding dozens of heavy gRPC/protobuf transitive dependencies and binary bloat when standard OTLP/HTTP JSON (`application/json` over existing `reqwest`) is universally supported by OTel Collectors with zero new dependencies.
- **Silently dropping images on modality mismatch**: Rejected because dropping user-provided images without describing them leads to hallucinated or broken answers; side-model transcription preserves visual information accurately.

## Consequences

- Operators gain zero-dependency OpenTelemetry tracing with bounded memory and non-blocking dual-watermark backpressure.
- Text-only reasoning/coding models can seamlessly answer image-bearing prompts via a cheap vision side model without client-side orchestration.
- Misconfigured or unreachable vision side models fail explicitly with `502 Bad Gateway` (`vision_bridge_failed`) rather than silently dropping images.

## Verification

- Unit tests in `ponyllm-core`: `otlp_exporter::tests::*` (dual-watermark soft shedding + hard drop, OTLP JSON schema, terminal `EventEnvelope` projection) and `vision_bridge::tests::*` (Chat extraction/rewrite, unsafe scheme rejection, OpenAI/Anthropic response parsing).
- Integration tests in `crates/ponyllm-server/tests/otlp_and_vision_bridge_tests.rs`.
- Live local `ponyllm serve` E2E test verifying real OTLP collector batch delivery and real Vision Side-Model Fallback Bridge across text-only primary + vision side upstreams.
