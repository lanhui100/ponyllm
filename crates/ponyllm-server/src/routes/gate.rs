//! B002: inference-plane double gate (user gate + token gate) + Item 1
//! concurrency-aware budget reservation, sliding-window enforcement,
//! model-subset local exclusion, and upstream spend-cap settlement.
//!
//! Shared by chat/messages/responses. The user gate already exists inline in
//! each handler; this module provides:
//! - the TOKEN gate (`model_limits` + legacy `quota` + multi-window `budget_rules`
//!   atomic reserve/release);
//! - `spent_model_patterns_for_headers` for local model-subset exclusion in
//!   auto/aggregate routing;
//! - `compute_cost_usd` and `record_upstream_spend` for upstream
//!   provider/key spend-cap enforcement.

use crate::state::AppState;
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use ponyllm_core::{gateway_key_entity, now_unix_secs, upstream_key_entity, upstream_provider_entity, BudgetRefusal, BudgetReservation};
use serde_json::json;
use std::sync::Arc;

/// Canonical entity key for upstream provider spend caps in [`ponyllm_core::BudgetTracker`].
pub fn spend_cap_provider_entity(provider_name: &str) -> String {
    upstream_provider_entity(provider_name)
}

/// Canonical entity key for upstream key spend caps in [`ponyllm_core::BudgetTracker`].
pub fn spend_cap_key_entity(provider_name: &str, key_id: &str) -> String {
    upstream_key_entity(provider_name, key_id)
}

/// Whether `model` matches an allowlist entry (delegating to core `model_matches_allowlist`).
pub fn model_in_allowlist(allowlist: &[String], model: &str) -> bool {
    allowlist
        .iter()
        .any(|pattern| ponyllm_core::user::model_matches_allowlist(pattern, model))
}

fn extract_key_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-key-id")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Wire format for 429 budget refusal envelopes (OpenAI vs Anthropic `/v1/messages`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetErrorFormat {
    OpenAI,
    Anthropic,
}

fn budget_refusal_response(
    refusal: BudgetRefusal,
    format: BudgetErrorFormat,
) -> axum::response::Response {
    let body = match format {
        BudgetErrorFormat::OpenAI => json!({
            "error": {
                "message": refusal.to_string(),
                "type": "rate_limit_error",
                "code": "budget_exhausted",
                "period": refusal.period,
                "retry_after_secs": refusal.retry_after_secs,
                "reset_at": refusal.reset_at,
            }
        }),
        BudgetErrorFormat::Anthropic => json!({
            "type": "error",
            "error": {
                "type": "rate_limit_error",
                "code": "budget_exhausted",
                "message": refusal.to_string(),
                "period": refusal.period,
                "retry_after_secs": refusal.retry_after_secs,
                "reset_at": refusal.reset_at,
            }
        }),
    };
    let mut resp = (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response();
    if let Some(secs) = refusal.retry_after_secs {
        if let Ok(val) = HeaderValue::from_str(&secs.max(1).to_string()) {
            resp.headers_mut().insert(RETRY_AFTER, val);
        }
    }
    resp
}

/// B002 token gate: for an authenticated gateway key (`x-key-id` injected by
/// `auth_middleware`), enforce
/// 1. token-level model allowlist (`GatewayKeyEntry.model_limits`, intersected
///    with the user allowlist by the handler's user gate) → 403
///    `model_forbidden_for_user`;
/// 2. token-level quota (`GatewayKeyEntry.quota`) → 429
///    `token_quota_exhausted`.
///
/// Returns `Ok(())` when the gate passes (or the caller used a legacy/untracked
/// credential with no self-service key row). Fail-closed: a tracked token with
/// `quota` at/over the limit is rejected even when the user gate passed.
pub fn token_gate(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    model: &str,
) -> Result<(), axum::response::Response> {
    let Some(key_id) = extract_key_id(headers) else {
        // Legacy credential (no gateway-key row) — no token gate.
        return Ok(());
    };

    // Snapshot the matching gateway-key entry from the runtime config.
    let entry = {
        let cfg = state.config.read();
        cfg.gateway_keys.iter().find(|k| k.id == key_id).cloned()
    };
    let Some(entry) = entry else {
        // Key row gone (rotated away / deleted) → nothing to gate against;
        // the key family already rejected it upstream if invalid.
        return Ok(());
    };

    // Token-level model allowlist (∩ user allowlist handled by the handler's
    // user gate; here we enforce the token side).
    if let Some(limits) = &entry.model_limits {
        if !limits.is_empty() && !model_in_allowlist(limits, model) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": {
                        "message": format!("model '{model}' is not allowed for this token"),
                        "type": "invalid_request_error",
                        "code": "model_forbidden_for_user"
                    }
                })),
            )
                .into_response());
        }
    }

    // Token-level quota (fail-closed: `used >= quota` rejects).
    match state.token_tracker.check_quota(&key_id, entry.quota) {
        Ok(()) => Ok(()),
        Err(ponyllm_core::TokenQuotaError::QuotaExhausted {
            key_id,
            used_tokens,
            quota_limit,
        }) => Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": {
                    "message": format!(
                        "token '{key_id}' quota exhausted: used {used_tokens} >= limit {quota_limit}"
                    ),
                    "type": "rate_limit_error",
                    "code": "token_quota_exhausted"
                }
            })),
        )
            .into_response()),
        // Unknown token in the tracker: upsert-on-miss keeps the gate honest;
        // treat as pass (the row was removed concurrently — the key family
        // answers 401 for a deleted key anyway).
        Err(ponyllm_core::TokenQuotaError::TokenNotFound { .. }) => Ok(()),
    }
}

/// Combined token gate + atomic concurrency-aware budget reservation.
///
/// 1. Runs [`token_gate`] (`model_limits` + legacy `quota`).
/// 2. If the key has `budget_rules`, atomically reserves `estimated_tokens` and
///    `estimated_usd` across every matching rule in `state.budget_tracker`.
///    Returns an RAII [`BudgetReservation`] that releases reserved headroom on
///    `Drop` unless `settle` is called on completion.
pub fn token_gate_reserve(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    model: &str,
    estimated_tokens: u64,
    estimated_usd: f64,
) -> Result<Option<BudgetReservation>, axum::response::Response> {
    token_gate_reserve_with_format(
        state,
        headers,
        model,
        estimated_tokens,
        estimated_usd,
        BudgetErrorFormat::OpenAI,
    )
}

pub fn token_gate_reserve_with_format(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    model: &str,
    estimated_tokens: u64,
    estimated_usd: f64,
    format: BudgetErrorFormat,
) -> Result<Option<BudgetReservation>, axum::response::Response> {
    token_gate(state, headers, model)?;

    let Some(key_id) = extract_key_id(headers) else {
        return Ok(None);
    };

    let rules = {
        let cfg = state.config.read();
        cfg.gateway_keys
            .iter()
            .find(|k| k.id == key_id)
            .map(|k| k.budget_rules.clone())
            .unwrap_or_default()
    };

    if rules.is_empty() {
        return Ok(None);
    }

    let entity_id = gateway_key_entity(&key_id);
    state
        .budget_tracker
        .reserve(
            &entity_id,
            &rules,
            model,
            estimated_tokens,
            estimated_usd,
            now_unix_secs(),
        )
        .map(Some)
        .map_err(|r| budget_refusal_response(r, format))
}

/// Reserve budget for a concrete routed model (e.g., after `model = "auto"` or
/// an aggregate model resolves to a concrete target model that may match
/// model-subset budget rules the virtual name did not).
pub fn reserve_for_concrete_model(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    requested_model: &str,
    concrete_model: &str,
    estimated_tokens: u64,
    estimated_usd: f64,
) -> Result<Option<BudgetReservation>, axum::response::Response> {
    reserve_for_concrete_model_with_format(
        state,
        headers,
        requested_model,
        concrete_model,
        estimated_tokens,
        estimated_usd,
        BudgetErrorFormat::OpenAI,
    )
}

pub fn reserve_for_concrete_model_with_format(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    requested_model: &str,
    concrete_model: &str,
    estimated_tokens: u64,
    estimated_usd: f64,
    format: BudgetErrorFormat,
) -> Result<Option<BudgetReservation>, axum::response::Response> {
    if requested_model == concrete_model {
        return Ok(None);
    }
    let Some(key_id) = extract_key_id(headers) else {
        return Ok(None);
    };
    let rules: Vec<_> = {
        let cfg = state.config.read();
        cfg.gateway_keys
            .iter()
            .find(|k| k.id == key_id)
            .map(|k| {
                // Only reserve rules that match `concrete_model` and did NOT
                // already match `requested_model` (avoiding double reservation).
                // `BudgetRule::slot_key()` is rule-intrinsic, so slot identity
                // is preserved regardless of slice position.
                k.budget_rules
                    .iter()
                    .filter(|r| {
                        r.matches_model(concrete_model) && !r.matches_model(requested_model)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    if rules.is_empty() {
        return Ok(None);
    }
    let entity_id = gateway_key_entity(&key_id);
    state
        .budget_tracker
        .reserve(
            &entity_id,
            &rules,
            concrete_model,
            estimated_tokens,
            estimated_usd,
            now_unix_secs(),
        )
        .map(Some)
        .map_err(|r| budget_refusal_response(r, format))
}

/// Return model-subset patterns from this key's `budget_rules` whose budget is
/// currently exhausted, so `auto` / aggregate routing can locally exclude those
/// models while keeping other models routable.
pub fn spent_model_patterns_for_headers(state: &Arc<AppState>, headers: &HeaderMap) -> Vec<String> {
    let Some(key_id) = extract_key_id(headers) else {
        return Vec::new();
    };
    let rules = {
        let cfg = state.config.read();
        cfg.gateway_keys
            .iter()
            .find(|k| k.id == key_id)
            .map(|k| k.budget_rules.clone())
            .unwrap_or_default()
    };
    if rules.is_empty() {
        return Vec::new();
    }
    let entity_id = gateway_key_entity(&key_id);
    state
        .budget_tracker
        .spent_model_patterns(&entity_id, &rules, now_unix_secs())
}

/// Estimate initial tokens for reservation before upstream responds.
pub fn estimate_initial_tokens(prompt_hint: Option<&str>, max_tokens: Option<u32>) -> u64 {
    let prompt_est = prompt_hint
        .map(|s| ((s.chars().count() as u64) / 4).max(16))
        .unwrap_or(64);
    let output_est = max_tokens.map(|m| (m as u64).min(512)).unwrap_or(64);
    prompt_est.saturating_add(output_est)
}

/// Conservative initial USD estimate for concurrent USD-cap reservation.
pub fn estimate_initial_usd(estimated_tokens: u64) -> f64 {
    // Assume $1.00 / 1M tokens as a conservative floor so concurrent burst
    // requests against tight USD rules reserve non-zero headroom before settling.
    (estimated_tokens as f64) * 1e-6
}

/// Compute request cost in USD from provider/model pricing.
pub fn compute_cost_usd(
    state: &Arc<AppState>,
    provider_name: &str,
    model_id: &str,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
) -> f64 {
    let pricing = {
        let cfg = state.config.read();
        cfg.providers
            .get(provider_name)
            .map(|p| p.get_model_pricing(model_id))
    };
    match pricing {
        Some(p) => p.calculate_cost(prompt_tokens, cached_tokens, completion_tokens),
        None => 0.0,
    }
}

/// Record actual upstream spend against both provider-level and upstream
/// key-level spend caps.
pub fn record_upstream_spend(
    state: &Arc<AppState>,
    provider_name: &str,
    upstream_key_id: Option<&str>,
    cost_usd: f64,
) {
    if !cost_usd.is_finite() || cost_usd <= 0.0 {
        return;
    }
    let (provider_caps, key_caps) = {
        let cfg = state.config.read();
        let Some(p) = cfg.providers.get(provider_name) else {
            return;
        };
        let p_caps = p.spend_caps.clone();
        let k_caps = upstream_key_id
            .and_then(|kid| p.key_spend_caps.get(kid))
            .cloned()
            .unwrap_or_default();
        (p_caps, k_caps)
    };
    let now = now_unix_secs();
    if !provider_caps.is_empty() {
        let entity = spend_cap_provider_entity(provider_name);
        state
            .budget_tracker
            .record_spend(&entity, &provider_caps, cost_usd, now);
    }
    if let Some(kid) = upstream_key_id {
        if !key_caps.is_empty() {
            let entity = spend_cap_key_entity(provider_name, kid);
            state
                .budget_tracker
                .record_spend(&entity, &key_caps, cost_usd, now);
        }
    }
}

/// B002 settlement: record token usage on the SAME key id the gate checked.
pub fn token_record_tokens(state: &Arc<AppState>, headers: &HeaderMap, tokens: u64) {
    if let Some(key_id) = extract_key_id(headers) {
        state.token_tracker.record_tokens(&key_id, tokens);
    }
}


// ============================================================================
// Data-Plane Middleware Pipeline Helpers (Item 3 / P1)
// ============================================================================

/// Construct an initial `MiddlewareContext` populated with request + auth identity.
pub fn build_middleware_context(
    request_id: &str,
    endpoint: &str,
    model: &str,
    stream: bool,
    headers: &HeaderMap,
) -> ponyllm_core::MiddlewareContext {
    let mut ctx = ponyllm_core::MiddlewareContext::new(request_id, endpoint, model, stream);
    ctx.gateway_key_id = extract_key_id(headers);
    ctx.user_id = headers
        .get("x-user-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    ctx
}

/// Format a `MiddlewareAction::Reject` verdict in OpenAI or Anthropic error envelope.
pub fn middleware_reject_response(
    status: u16,
    code: &str,
    message: &str,
    format: BudgetErrorFormat,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let status_code =
        axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::BAD_REQUEST);
    let body = match format {
        BudgetErrorFormat::Anthropic => serde_json::json!({
            "type": "error",
            "error": {
                "type": code,
                "message": message,
            }
        }),
        BudgetErrorFormat::OpenAI => serde_json::json!({
            "error": {
                "message": message,
                "type": "invalid_request_error",
                "code": code,
            }
        }),
    };
    (status_code, axum::Json(body)).into_response()
}

/// Attach middleware-produced response headers onto a downstream HTTP response,
/// enforcing `FORBIDDEN_RESPONSE_HEADERS` defense-in-depth.
pub fn attach_middleware_response_headers(
    resp: &mut axum::response::Response,
    ctx: &ponyllm_core::MiddlewareContext,
) {
    for (name, val) in &ctx.response_headers {
        let lower = name.trim().to_ascii_lowercase();
        if ponyllm_core::middleware::FORBIDDEN_RESPONSE_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            axum::http::header::HeaderName::from_bytes(lower.as_bytes()),
            axum::http::header::HeaderValue::from_str(val),
        ) {
            resp.headers_mut().insert(hn, hv);
        }
    }
}

fn find_sse_delimiter(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2));
    let crlf = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Wrap an SSE `axum::body::Body` so every `data:` frame passes through
/// `MiddlewarePipeline::run_on_sse_event` with Fail-Open timeout protection.
/// Buffers raw bytes until full frame delimiters so multi-byte UTF-8 characters
/// split across TCP chunks are never corrupted, and exits promptly on disconnect.
pub fn wrap_sse_body_with_middleware(
    body: axum::body::Body,
    pipeline: Arc<ponyllm_core::MiddlewarePipeline>,
    ctx: ponyllm_core::MiddlewareContext,
) -> axum::body::Body {
    if pipeline.is_empty() {
        return body;
    }
    use futures_util::StreamExt;
    const MAX_SSE_FRAME_BUF: usize = 1024 * 1024;

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(32);
    tokio::spawn(async move {
        let mut data_stream = body.into_data_stream();
        let mut ctx = ctx;
        let mut raw_buf: Vec<u8> = Vec::new();
        loop {
            let next_chunk = tokio::select! {
                _ = tx.closed() => return,
                item = data_stream.next() => item,
            };
            let Some(chunk_res) = next_chunk else {
                break;
            };
            match chunk_res {
                Ok(bytes) => {
                    raw_buf.extend_from_slice(&bytes);

                    while let Some((pos, delim_len)) = find_sse_delimiter(&raw_buf) {
                        let frame_bytes: Vec<u8> = raw_buf.drain(..pos + delim_len).collect();
                        let frame_str = String::from_utf8_lossy(&frame_bytes);
                        match transform_sse_frame(&pipeline, &mut ctx, &frame_str).await {
                            Ok(out_frame) => {
                                if tx.send(Ok(bytes::Bytes::from(out_frame))).await.is_err() {
                                    return;
                                }
                            }
                            Err(err_frame) => {
                                let _ = tx.send(Ok(bytes::Bytes::from(err_frame))).await;
                                return;
                            }
                        }
                    }

                    if raw_buf.len() > MAX_SSE_FRAME_BUF {
                        tracing::warn!(
                            buffered_bytes = raw_buf.len(),
                            "SSE middleware frame buffer exceeded 1 MiB; failing open"
                        );
                        let drained = std::mem::take(&mut raw_buf);
                        if tx.send(Ok(bytes::Bytes::from(drained))).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx
                        .send(Err(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            e.to_string(),
                        )))
                        .await;
                    return;
                }
            }
        }
        if !raw_buf.is_empty() {
            let frame_str = String::from_utf8_lossy(&raw_buf);
            let final_frame = match transform_sse_frame(&pipeline, &mut ctx, &frame_str).await {
                Ok(f) | Err(f) => f,
            };
            let _ = tx.send(Ok(bytes::Bytes::from(final_frame))).await;
        }
    });

    let out_stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    axum::body::Body::from_stream(out_stream)
}

async fn transform_sse_frame(
    pipeline: &ponyllm_core::MiddlewarePipeline,
    ctx: &mut ponyllm_core::MiddlewareContext,
    frame: &str,
) -> Result<String, String> {
    let mut out = String::with_capacity(frame.len());
    for line in frame.split_inclusive('\n') {
        let trimmed_end = line.trim_end_matches(|c| c == '\r' || c == '\n');
        let line_ending = &line[trimmed_end.len()..];
        if let Some(payload) = trimmed_end.strip_prefix("data:") {
            let trimmed_payload = payload.trim_start();
            if !trimmed_payload.is_empty() && trimmed_payload != "[DONE]" {
                let mut mutable_payload = trimmed_payload.to_string();
                match pipeline.run_on_sse_event(ctx, &mut mutable_payload).await {
                    ponyllm_core::MiddlewareAction::Continue => {
                        out.push_str("data: ");
                        out.push_str(&mutable_payload);
                        out.push_str(line_ending);
                        continue;
                    }
                    ponyllm_core::MiddlewareAction::Reject { code, message, .. } => {
                        let err_payload = serde_json::json!({
                            "error": {
                                "type": code,
                                "message": message
                            }
                        });
                        return Err(format!("event: error\ndata: {err_payload}\n\n"));
                    }
                }
            }
        }
        out.push_str(line);
    }
    Ok(out)
}

/// Result of bridging image inputs through the configured side vision model.
#[derive(Debug, Clone)]
pub struct VisionBridgeOutcome {
    pub descriptions: Vec<String>,
    pub vision_model: String,
    pub vision_provider: String,
}

/// Invoke the configured side vision model to convert each extracted image into
/// a textual description so a text-only primary model can process the request.
pub async fn run_vision_bridge(
    state: &Arc<AppState>,
    images: &[ponyllm_core::ExtractedImage],
    upstream_headers: &HeaderMap,
) -> Result<VisionBridgeOutcome, (StatusCode, String)> {
    let cfg = state.config.read().vision_bridge.clone();
    if !cfg.is_active() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Vision bridge is not enabled".to_string(),
        ));
    }
    if images.is_empty() {
        return Ok(VisionBridgeOutcome {
            descriptions: Vec::new(),
            vision_model: cfg.vision_model,
            vision_provider: String::new(),
        });
    }
    let max_images = cfg.effective_max_images();
    if images.len() > max_images {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "Request contains {} images, exceeding vision_bridge.max_images ({})",
                images.len(),
                max_images
            ),
        ));
    }
    for (i, img) in images.iter().enumerate() {
        if let Err(reason) = ponyllm_core::validate_image_url(&img.image_url) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("Invalid image #{} for vision bridge: {}", i + 1, reason),
            ));
        }
    }

    let parsed = crate::routes::models::ParsedRequestModel::parse(&cfg.vision_model);
    let side_targets = state
        .resolve_routed_targets_full(&parsed, None, None, None, None, &["image"])
        .map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                format!(
                    "Vision bridge side model '{}' could not be resolved: {}",
                    cfg.vision_model, e
                ),
            )
        })?;

    let target = side_targets
        .into_iter()
        .find(|t| t.supports_modality("image"))
        .ok_or_else(|| {
            (
                StatusCode::BAD_GATEWAY,
                format!(
                    "Vision bridge side model '{}' has no vision-capable target",
                    cfg.vision_model
                ),
            )
        })?;

    let pool = state.get_pool(&target.provider_name).ok_or_else(|| {
        (
            StatusCode::BAD_GATEWAY,
            format!(
                "Vision bridge provider '{}' has no configured key pool",
                target.provider_name
            ),
        )
    })?;

    let timeout = std::time::Duration::from_millis(cfg.effective_timeout_ms());
    let max_tokens = cfg.effective_max_tokens();
    let mut descriptions = Vec::with_capacity(images.len());

    for (idx, img) in images.iter().enumerate() {
        let key = pool.select_key().map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "Vision bridge provider '{}' has no healthy keys available",
                    target.provider_name
                ),
            )
        })?;

        let is_anthropic =
            target.upstream_protocol == ponyllm_core::pool::UpstreamProtocol::Anthropic;
        let base = target.base_url.trim_end_matches('/');
        let url = if is_anthropic {
            if base.ends_with("/messages") {
                base.to_string()
            } else {
                format!("{}/messages", base)
            }
        } else if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{}/chat/completions", base)
        };
        let payload = if is_anthropic {
            ponyllm_core::build_anthropic_vision_request(
                &target.physical_model,
                &cfg.prompt_template,
                img,
                max_tokens,
            )
        } else {
            ponyllm_core::build_openai_vision_request(
                &target.physical_model,
                &cfg.prompt_template,
                img,
                max_tokens,
            )
        };

        let client = state.http_client_for_target(&target.provider_name, &target.physical_model);
        let mut req_builder = client
            .post(&url)
            .timeout(timeout)
            .header("content-type", "application/json")
            .json(&payload);

        if is_anthropic {
            req_builder = req_builder
                .header("x-api-key", key.api_key.as_str())
                .header("anthropic-version", "2023-06-01");
        } else {
            req_builder = req_builder.bearer_auth(key.api_key.as_str());
        }

        // Propagate incremented cascading loop-guard headers computed by
        // `loop_guard_middleware` so self-referencing side models are caught.
        if let Some(out_via) = upstream_headers.get("x-pony-outbound-via") {
            req_builder = req_builder.header("via", out_via);
        }
        if let Some(out_hops) = upstream_headers.get("x-pony-outbound-hops") {
            req_builder = req_builder.header("x-pony-hops", out_hops);
        }

        let resp = req_builder.send().await.map_err(|_| {
            key.record_failure(ponyllm_core::pool::PoolErrorType::ServerError);
            (
                StatusCode::BAD_GATEWAY,
                format!(
                    "Vision bridge request for image #{} failed on provider '{}'",
                    idx + 1,
                    target.provider_name
                ),
            )
        })?;

        let status = resp.status();
        const MAX_VISION_RESP_BYTES: usize = 2 * 1024 * 1024;
        let mut body_bytes = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            let chunk = chunk.map_err(|_| {
                key.record_failure(ponyllm_core::pool::PoolErrorType::ServerError);
                (
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "Vision bridge response stream failed on provider '{}' for image #{}",
                        target.provider_name,
                        idx + 1
                    ),
                )
            })?;
            if body_bytes.len().saturating_add(chunk.len()) > MAX_VISION_RESP_BYTES {
                key.record_failure(ponyllm_core::pool::PoolErrorType::ServerError);
                return Err((
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "Vision bridge upstream '{}' exceeded 2 MiB response limit for image #{}",
                        target.provider_name,
                        idx + 1
                    ),
                ));
            }
            body_bytes.extend_from_slice(&chunk);
        }

        if !status.is_success() {
            let err_type = match status.as_u16() {
                401 | 403 => ponyllm_core::pool::PoolErrorType::AuthInvalid { reason: None },
                429 => ponyllm_core::pool::PoolErrorType::RateLimit { retry_after: None },
                _ => ponyllm_core::pool::PoolErrorType::ServerError,
            };
            key.record_failure(err_type);
            return Err((
                StatusCode::BAD_GATEWAY,
                format!(
                    "Vision bridge upstream '{}' returned HTTP {} for image #{}",
                    target.provider_name,
                    status.as_u16(),
                    idx + 1
                ),
            ));
        }

        let parsed_json: serde_json::Value = serde_json::from_slice(&body_bytes).map_err(|_| {
            key.record_failure(ponyllm_core::pool::PoolErrorType::ServerError);
            (
                StatusCode::BAD_GATEWAY,
                format!(
                    "Vision bridge upstream '{}' returned invalid JSON for image #{}",
                    target.provider_name,
                    idx + 1
                ),
            )
        })?;
        let desc = ponyllm_core::extract_vision_description_from_json(&parsed_json).ok_or_else(
            || {
                key.record_failure(ponyllm_core::pool::PoolErrorType::ServerError);
                (
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "Vision bridge upstream '{}' returned empty description for image #{}",
                        target.provider_name,
                        idx + 1
                    ),
                )
            },
        )?;
        key.record_success();
        descriptions.push(desc);
    }

    Ok(VisionBridgeOutcome {
        descriptions,
        vision_model: target.physical_model,
        vision_provider: target.provider_name,
    })
}

/// Attach observability headers indicating that the Vision Side-Model Fallback
/// Bridge processed image blocks for this request.
pub fn inject_vision_bridge_headers(
    resp: &mut axum::response::Response,
    outcome: Option<&VisionBridgeOutcome>,
) {
    if let Some(info) = outcome {
        resp.headers_mut().insert(
            axum::http::header::HeaderName::from_static("x-pony-vision-bridged"),
            axum::http::HeaderValue::from_static("true"),
        );
        if let Ok(val) = axum::http::HeaderValue::from_str(&info.vision_model) {
            resp.headers_mut().insert(
                axum::http::header::HeaderName::from_static("x-pony-vision-model"),
                val,
            );
        }
    }
}
