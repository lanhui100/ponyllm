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
