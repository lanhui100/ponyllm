#![allow(unused_imports)]
//! Admin API (WEB-03, WEB-06): Read and write management endpoints under `/api/admin/*`,
//! guarded by the shared `auth_middleware` (routes merged into the api group).
//!
//! Contract (ADR 2026-09-06-web-admin-api-contract, ADR 2026-09-07-web-admin-write-path-governance):
//! - Masked keys on read; plaintext Key / Auth token returned ONCE in creation response with Cache-Control: no-store
//! - If-Match optimistic concurrency control on CUD endpoints (412 on mismatch)
//! - Write serialization through `state.admin_write_lock`
//! - `admin_write_enabled` gate (returns 404 when disabled)
//! - Write-before-backup to `.bak`
//! - Key dial-test with 3s hard timeout and desensitized logging

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use ponyllm_config::{ConfigFile, KeyScope, KeySection, ModelConfig, ProviderSection};
use ponyllm_core::pool::{
    ApiKeyEntry, BillingMode, KeyPool, ModelThinkingSpec, ModelTier, PricingMode, PricingPeriod, RateLimits,
    UpstreamProtocol,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;

use crate::config::{ModelSpec, ProviderConfig};
use crate::state::AppState;

/// Config backend polling interval (ms), now carried by
/// `AppState::config_poll_ms` per backend (file=500, kubernetes=2000). Kept
/// as a doc constant for the contract test and overview schema.
#[allow(dead_code)]
const HOT_RELOAD_MS: u64 = crate::state::FILE_CONFIG_POLL_MS;

// ---------- response views (utoipa schemas; example values are placeholders,
// never real key shapes — security P2-3/openapi_no_real_secret) ----------


use super::*;

/// Validate an optional `expires_at` input for Admin Create/Update model endpoints.
/// - `None` -> `Ok(None)` (leave unset / unchanged)
/// - `Some("")` or `Some("never")` -> `Ok(Some(None))` (explicitly clear expiry)
/// - `Some(ts)` -> parses RFC 3339, rejects past timestamps (`expires_at_in_past`),
///   normalizes to canonical UTC RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
fn parse_admin_expires_at(
    raw: Option<&str>,
) -> Result<Option<Option<String>>, (StatusCode, Json<serde_json::Value>)> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("never") {
        return Ok(Some(None));
    }
    let dt = ponyllm_config::parse_expires_at(trimmed).map_err(|msg| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_expires_at"}})),
        )
    })?;
    if dt <= chrono::Utc::now() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {
                "message": format!(
                    "expires_at '{}' must be in the future (UTC)",
                    trimmed.chars().take(64).collect::<String>()
                ),
                "code": "expires_at_in_past"
            }})),
        ));
    }
    Ok(Some(Some(
        dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )))
}

const MAX_LIFECYCLE_NOTE_CHARS: usize = 512;

fn parse_admin_lifecycle_note(
    raw: Option<&str>,
) -> Result<Option<Option<String>>, (StatusCode, Json<serde_json::Value>)> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(Some(None));
    }
    if trimmed.chars().count() > MAX_LIFECYCLE_NOTE_CHARS {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {
                "message": format!("lifecycle_note exceeds maximum length of {} characters", MAX_LIFECYCLE_NOTE_CHARS),
                "code": "invalid_lifecycle_note"
            }})),
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {
                "message": "lifecycle_note must not contain control characters",
                "code": "invalid_lifecycle_note"
            }})),
        ));
    }
    Ok(Some(Some(trimmed.to_string())))
}

#[utoipa::path(get, path = "/api/admin/models", responses((status = 200, body = [ModelView])))]
pub async fn handle_admin_models(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let cfg = state.config.read();
    let mut views: Vec<ModelView> = Vec::new();
    let mut providers_sorted: Vec<_> = cfg.providers.iter().collect();
    providers_sorted.sort_by_key(|(_, p)| &p.base_url);
    for (p_name, p) in providers_sorted {
        for m in &p.model_specs {
            let spec = m.thinking_spec();
            let effective_default = spec.resolve(None);
            views.push(ModelView {
                provider: p_name.clone(),
                name: m.name.clone(),
                tier: format!("{:?}", m.tier),
                context_window: m.context_window.clone(),
                max_output: m.max_output.clone(),
                input_types: m.input_types.clone(),
                output_types: m.output_types.clone(),
                protocol: m.protocol.as_ref().map(|proto| match proto {
                    UpstreamProtocol::Chat => "chat".to_string(),
                    UpstreamProtocol::Responses => "responses".to_string(),
                    UpstreamProtocol::Anthropic => "messages".to_string(),
                    UpstreamProtocol::Gemini => "gemini".to_string(),
                    UpstreamProtocol::Antigravity => "antigravity".to_string(),
                    UpstreamProtocol::Systemone => "systemone".to_string(),
                }),
                base_url: m.base_url.clone(),
                thinking_default: format!("{effective_default:?}"),
                thinking_max: format!("{:?}", spec.max_effort),
                thinking_efforts: m.thinking_efforts.clone(),
                input_price: m.input_price,
                cached_price: m.cached_price,
                output_price: m.output_price,
                pricing_mode: m.pricing_mode.map(Into::into),
                pricing_periods: m.pricing_periods.iter().cloned().map(Into::into).collect(),
                temperature: m.temperature,
                top_p: m.top_p,
                display_name: m.display_name.clone(),
                priority: m.priority,
                proxy: m.proxy.clone(),
                rate_limits: m.rate_limits.map(Into::into),
                fallbacks: m.fallbacks.clone(),
                expires_at: m.expires_at.clone(),
                is_expired: m.is_expired(),
                lifecycle_note: m.lifecycle_note.clone(),
                liveness: state.model_liveness.get(p_name, &m.name),
            });
        }
    }
    Json(views).into_response()
}

#[utoipa::path(post, path = "/api/admin/models", request_body = CreateModelPayload, responses((status = 201, body = ModelView)))]
pub async fn handle_admin_create_model(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<CreateModelPayload>,
) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let _lock = state.admin_write_lock.lock().await;
    let (mut file, store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    if let Err(resp) = check_if_match_with_policy(
        &headers,
        file.config_version,
        file.gateway.admin_allow_wildcard_if_match,
    ) {
        return resp;
    }

    let version_before = file.config_version;

    let Some(p_sec) = file.providers.get_mut(&payload.provider) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("provider '{}' not found", payload.provider), "code": "provider_not_found"}})),
        )
            .into_response();
    };

    let model_name = payload.name.trim().to_string();
    if model_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "model name cannot be empty", "code": "invalid_model_name"}})),
        )
            .into_response();
    }
    if p_sec.models.iter().any(|m| m == &model_name)
        || p_sec.model_configs.iter().any(|m| m.name == model_name)
    {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": {"message": format!("model '{model_name}' already exists in provider '{}'", payload.provider), "code": "model_already_exists"}})),
        )
            .into_response();
    }

    let tier = payload
        .tier
        .as_deref()
        .map(parse_tier)
        .unwrap_or(ModelTier::Standard);
    if let Err(msg) = ponyllm_config::validate_model_pricing(
        payload.input_price,
        payload.cached_price,
        payload.output_price,
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_model_pricing"}})),
        )
            .into_response();
    }
    if let Some(ref periods) = payload.pricing_periods {
        let converted: Vec<PricingPeriod> = periods.iter().cloned().map(Into::into).collect();
        if let Err(msg) = ponyllm_config::validate_pricing_periods(&converted) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_pricing_periods"}})),
            )
                .into_response();
        }
    }
    if let Err(msg) = ponyllm_config::validate_model_sampling(payload.temperature, payload.top_p) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_model_sampling"}})),
        )
            .into_response();
    }
    let proto = payload.protocol.as_deref().and_then(parse_protocol_opt);
    let think_def = payload
        .thinking_default
        .as_deref()
        .and_then(parse_effort_opt);
    let think_max = payload.thinking_max.as_deref().and_then(parse_effort_opt);
    let ctx_win = payload.context_window.unwrap_or_else(|| "128K".to_string());
    let max_out = payload.max_output.unwrap_or_else(|| "128K".to_string());

    let input_types = payload
        .input_types
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec!["text".to_string()]);
    let output_types = payload
        .output_types
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec!["text".to_string()]);
    let base_url = payload
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let display_name = payload
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // H2: model-level base_url/proxy ride the same outbound path as the
    // provider ones — gate them before persisting.
    if let Some(ref bu) = base_url {
        // G2: model-level base_url rides the same outbound path as provider
        // URLs, so the probe-target denylist applies before the allowlist-aware
        // egress check.
        if let Some(resp) = probe_target_blocked("base_url", bu) {
            return resp;
        }
        if let Err(reason) = crate::egress::check_probe_url_fast(bu) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("base_url blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
    }
    // Per-model outbound proxy: normalize empty/"direct" to `None` (direct)
    // so the web toggle round-trips cleanly; gate real URLs like the other
    // outbound targets (loopback pproxy is the documented shape).
    let model_proxy: Option<String> = payload
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("direct"))
        .map(str::to_string);
    if let Some(ref proxy) = model_proxy {
        if let Err(reason) = crate::egress::check_proxy_url_fast(proxy) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("proxy blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
    }

    if let Some(ref rl) = payload.rate_limits {
        if let Err(msg) = RateLimits::from(*rl).validate() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_rate_limits"}})),
            )
                .into_response();
        }
    }

    let thinking_efforts = payload.thinking_efforts.clone().unwrap_or_default();
    if let Err(msg) = ModelThinkingSpec::validate_thinking_efforts(&thinking_efforts) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_thinking_efforts"}})),
        )
            .into_response();
    }

    let expires_at: Option<String> = match parse_admin_expires_at(payload.expires_at.as_deref()) {
        Ok(Some(val)) => val,
        Ok(None) => None,
        Err(resp) => return resp.into_response(),
    };
    let lifecycle_note: Option<String> =
        match parse_admin_lifecycle_note(payload.lifecycle_note.as_deref()) {
            Ok(Some(v)) => v,
            Ok(None) => None,
            Err(resp) => return resp.into_response(),
        };

    let m_cfg = ModelConfig {
        rate_limits: payload.rate_limits.map(Into::into),
        name: model_name.clone(),
        tier,
        priority: payload.priority,
        billing_mode: None,
        context_window: ctx_win.clone(),
        max_output: max_out.clone(),
        input_types: input_types.clone(),
        output_types: output_types.clone(),
        input_price: payload.input_price,
        cached_price: payload.cached_price,
        output_price: payload.output_price,
        pricing_mode: payload.pricing_mode.map(Into::into),
        pricing_periods: payload
            .pricing_periods
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect(),
        display_name: display_name.clone(),
        temperature: payload.temperature,
        top_p: payload.top_p,
        protocol: proto,
        base_url: base_url.clone(),
        thinking_default: think_def,
        thinking_max: think_max,
        thinking_efforts: thinking_efforts.clone(),
        proxy: model_proxy.clone(),
        timeout_secs: payload.timeout_secs,
        fallbacks: payload.fallbacks.clone().unwrap_or_default(),
        expires_at: expires_at.clone(),
        lifecycle_note: lifecycle_note.clone(),
    };

    p_sec.models.push(model_name.clone());
    p_sec.model_configs.push(m_cfg);

    if let Err(resp) = save_store_config(&state, &mut file, &store_version).await {
        return resp;
    }

    let m_spec = ModelSpec {
        rate_limits: payload.rate_limits.map(Into::into),
        name: model_name.clone(),
        tier,
        priority: payload.priority,
        context_window: ctx_win.clone(),
        max_output: max_out.clone(),
        input_types: input_types.clone(),
        output_types: output_types.clone(),
        billing_mode: None,
        input_price: payload.input_price,
        cached_price: payload.cached_price,
        output_price: payload.output_price,
        pricing_mode: payload.pricing_mode.map(Into::into),
        pricing_periods: payload
            .pricing_periods
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect(),
        display_name: display_name.clone(),
        temperature: payload.temperature,
        top_p: payload.top_p,
        protocol: proto,
        base_url: base_url.clone(),
        thinking_default: think_def,
        thinking_max: think_max,
        thinking_efforts: thinking_efforts.clone(),
        proxy: model_proxy.clone(),
        timeout_secs: payload.timeout_secs,
        fallbacks: payload.fallbacks.clone().unwrap_or_default(),
        expires_at: expires_at.clone(),
        lifecycle_note: lifecycle_note.clone(),
    };

    let spec_obj = m_spec.thinking_spec();
    let effective_def = spec_obj.resolve(None);

    if let Some(p_cfg) = state.config.write().providers.get_mut(&payload.provider) {
        if !p_cfg.models.contains(&model_name) {
            p_cfg.models.push(model_name.clone());
        }
        p_cfg.model_specs.retain(|m| m.name != model_name);
        p_cfg.model_specs.push(m_spec);
    }

    write_admin_audit(
        &state,
        &headers,
        "model.create",
        &format!("{}/{}", payload.provider, model_name),
        version_before,
        file.config_version,
        json!({
            "provider": payload.provider.clone(),
            "base_url": base_url.clone(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %payload.provider, model = %model_name, "admin created model");

    (
        StatusCode::CREATED,
        Json(ModelView {
            provider: payload.provider.clone(),
            name: model_name,
            tier: format!("{tier:?}"),
            context_window: ctx_win,
            max_output: max_out,
            input_types,
            output_types,
            protocol: proto.map(|p| match p {
                UpstreamProtocol::Chat => "chat".to_string(),
                UpstreamProtocol::Responses => "responses".to_string(),
                UpstreamProtocol::Anthropic => "messages".to_string(),
                UpstreamProtocol::Gemini => "gemini".to_string(),
                UpstreamProtocol::Antigravity => "antigravity".to_string(),
                UpstreamProtocol::Systemone => "systemone".to_string(),
            }),
            base_url,
            thinking_default: format!("{effective_def:?}"),
            thinking_max: format!("{:?}", spec_obj.max_effort),
            thinking_efforts: thinking_efforts.clone(),
            input_price: payload.input_price,
            cached_price: payload.cached_price,
            output_price: payload.output_price,
            pricing_mode: payload.pricing_mode,
            pricing_periods: payload.pricing_periods.clone().unwrap_or_default(),
            display_name,
            temperature: payload.temperature,
            top_p: payload.top_p,
            priority: payload.priority,
            proxy: model_proxy,
            rate_limits: payload.rate_limits,
            fallbacks: payload.fallbacks.clone().unwrap_or_default(),
            expires_at: expires_at.clone(),
            is_expired: ponyllm_config::is_expires_at_expired(expires_at.as_deref(), chrono::Utc::now()),
            lifecycle_note,
            liveness: None,
        }),
    )
        .into_response()
}

#[utoipa::path(put, path = "/api/admin/models/{name}", params(("name" = String, Path)), request_body = UpdateModelPayload, responses((status = 200, body = ModelView)))]
pub async fn handle_admin_update_model(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<UpdateModelPayload>,
) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let _lock = state.admin_write_lock.lock().await;
    let (mut file, store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    if let Err(resp) = check_if_match_with_policy(
        &headers,
        file.config_version,
        file.gateway.admin_allow_wildcard_if_match,
    ) {
        return resp;
    }

    // Find provider containing this model
    let target_provider_name = if let Some(ref p) = payload.provider {
        if file.providers.contains_key(p) {
            p.clone()
        } else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{p}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    } else {
        let found = file.providers.iter().find(|(_, p_sec)| {
            p_sec.models.iter().any(|m| m == &name)
                || p_sec.model_configs.iter().any(|m| m.name == name)
        });
        match found {
            Some((p_name, _)) => p_name.clone(),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": {"message": format!("model '{name}' not found"), "code": "model_not_found"}})),
                )
                    .into_response();
            }
        }
    };

    let p_sec = file.providers.get_mut(&target_provider_name).unwrap();

    if let Err(msg) = ponyllm_config::validate_model_pricing(
        payload.input_price,
        payload.cached_price,
        payload.output_price,
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_model_pricing"}})),
        )
            .into_response();
    }
    if let Some(ref periods) = payload.pricing_periods {
        let converted: Vec<PricingPeriod> = periods.iter().cloned().map(Into::into).collect();
        if let Err(msg) = ponyllm_config::validate_pricing_periods(&converted) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_pricing_periods"}})),
            )
                .into_response();
        }
    }
    if let Err(msg) = ponyllm_config::validate_model_sampling(payload.temperature, payload.top_p) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_model_sampling"}})),
        )
            .into_response();
    }
    if let Some(Some(ref rl)) = payload.rate_limits {
        if let Err(msg) = RateLimits::from(*rl).validate() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_rate_limits"}})),
            )
                .into_response();
        }
    }

    let mut existing_config = p_sec
        .model_configs
        .iter()
        .find(|m| m.name == name)
        .cloned()
        .unwrap_or_else(|| ModelConfig {
            rate_limits: None,
            name: name.clone(),
            tier: ModelTier::Standard,
            priority: None,
            billing_mode: None,
            context_window: "128K".to_string(),
            max_output: "128K".to_string(),
            input_types: vec!["text".to_string()],
            output_types: vec!["text".to_string()],
            input_price: None,
            cached_price: None,
            output_price: None,
            pricing_mode: None,
            pricing_periods: Vec::new(),
            display_name: None,
            temperature: None,
            top_p: None,
            protocol: None,
            base_url: None,
            thinking_default: None,
            thinking_max: None,
            thinking_efforts: BTreeMap::new(),
            proxy: None,
            timeout_secs: None,
            fallbacks: Vec::new(),
            expires_at: None,
            lifecycle_note: None,
        });

    if let Some(ref t) = payload.tier {
        existing_config.tier = parse_tier(t);
    }
    if let Some(ref fbs) = payload.fallbacks {
        existing_config.fallbacks = fbs.clone();
    }
    if let Some(ref cw) = payload.context_window {
        existing_config.context_window = cw.clone();
    }
    if let Some(ref mo) = payload.max_output {
        existing_config.max_output = mo.clone();
    }
    if let Some(ref it) = payload.input_types {
        existing_config.input_types = it.clone();
    }
    if let Some(ref ot) = payload.output_types {
        existing_config.output_types = ot.clone();
    }
    if let Some(ref proto) = payload.protocol {
        existing_config.protocol = parse_protocol_opt(proto);
    }
    if let Some(ref b_url) = payload.base_url {
        existing_config.base_url = if b_url.trim().is_empty() {
            None
        } else {
            Some(b_url.trim().to_string())
        };
    }
    if let Some(ref td) = payload.thinking_default {
        existing_config.thinking_default = parse_effort_opt(td);
    }
    if let Some(ref tm) = payload.thinking_max {
        existing_config.thinking_max = parse_effort_opt(tm);
    }
    if let Some(ref te) = payload.thinking_efforts {
        if let Err(msg) = ModelThinkingSpec::validate_thinking_efforts(te) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_thinking_efforts"}})),
            )
                .into_response();
        }
        existing_config.thinking_efforts = te.clone();
    }
    // Per-model outbound proxy: normalize empty/"direct" to `None` so the
    // web toggle can turn proxying OFF for a model (empty would otherwise
    // trip the URL policy gate below); absent (`None`) leaves it untouched.
    if payload.proxy.is_some() {
        existing_config.proxy = payload
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("direct"))
            .map(str::to_string);
    }
    if let Some(t) = payload.timeout_secs {
        existing_config.timeout_secs = Some(t);
    }
    if payload.input_price.is_some() {
        existing_config.input_price = payload.input_price;
    }
    if payload.cached_price.is_some() {
        existing_config.cached_price = payload.cached_price;
    }
    if payload.output_price.is_some() {
        existing_config.output_price = payload.output_price;
    }
    if payload.pricing_mode.is_some() {
        existing_config.pricing_mode = payload.pricing_mode.map(Into::into);
    }
    if let Some(ref periods) = payload.pricing_periods {
        existing_config.pricing_periods = periods.iter().cloned().map(Into::into).collect();
    }
    if payload.temperature.is_some() {
        existing_config.temperature = payload.temperature;
    }
    if payload.top_p.is_some() {
        existing_config.top_p = payload.top_p;
    }
    if payload.display_name.is_some() {
        existing_config.display_name = payload
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }
    // Explicit priority updates the value; `None` (absent) leaves it untouched
    // (matching the temperature/top_p semantics of this endpoint).
    if payload.priority.is_some() {
        existing_config.priority = payload.priority;
    }
    // `Some(Some(..))` replaces the whole rate_limits object; explicit
    // `null` (`Some(None)`) clears the override back to `None` (inherit
    // provider default); absent (`None`) leaves it untouched.
    if payload.rate_limits.is_some() {
        existing_config.rate_limits = payload.rate_limits.flatten().map(Into::into);
    }

    // H2: same URL/proxy gate as model create, on the effective values.
    if let Some(ref bu) = existing_config.base_url {
        // G2: same probe-target denylist as model create.
        if let Some(resp) = probe_target_blocked("base_url", bu) {
            return resp;
        }
        if let Err(reason) = crate::egress::check_probe_url_fast(bu) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("base_url blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
    }
    if let Some(ref proxy) = existing_config.proxy {
        if let Err(reason) = crate::egress::check_proxy_url_fast(proxy) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("proxy blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
    }

    match parse_admin_expires_at(payload.expires_at.as_deref()) {
        Ok(Some(val)) => existing_config.expires_at = val,
        Ok(None) => {}
        Err(resp) => return resp.into_response(),
    }
    match parse_admin_lifecycle_note(payload.lifecycle_note.as_deref()) {
        Ok(Some(new_note)) => existing_config.lifecycle_note = new_note,
        Ok(None) => {}
        Err(resp) => return resp.into_response(),
    }

    p_sec.model_configs.retain(|m| m.name != name);
    p_sec.model_configs.push(existing_config.clone());
    if !p_sec.models.contains(&name) {
        p_sec.models.push(name.clone());
    }

    let version_before = file.config_version;
    if let Err(resp) = save_store_config(&state, &mut file, &store_version).await {
        return resp;
    }

    let m_spec = ModelSpec {
        rate_limits: existing_config.rate_limits,
        name: name.clone(),
        tier: existing_config.tier,
        priority: existing_config.priority,
        context_window: existing_config.context_window.clone(),
        max_output: existing_config.max_output.clone(),
        input_types: existing_config.input_types.clone(),
        output_types: existing_config.output_types.clone(),
        billing_mode: existing_config.billing_mode,
        input_price: existing_config.input_price,
        cached_price: existing_config.cached_price,
        output_price: existing_config.output_price,
        pricing_mode: existing_config.pricing_mode,
        pricing_periods: existing_config.pricing_periods.clone(),
        display_name: existing_config.display_name.clone(),
        temperature: existing_config.temperature,
        top_p: existing_config.top_p,
        protocol: existing_config.protocol,
        base_url: existing_config.base_url.clone(),
        thinking_default: existing_config.thinking_default,
        thinking_max: existing_config.thinking_max,
        thinking_efforts: existing_config.thinking_efforts.clone(),
        proxy: existing_config.proxy.clone(),
        timeout_secs: existing_config.timeout_secs,
        fallbacks: existing_config.fallbacks.clone(),
        expires_at: existing_config.expires_at.clone(),
        lifecycle_note: existing_config.lifecycle_note.clone(),
    };

    let spec_obj = m_spec.thinking_spec();
    let effective_def = spec_obj.resolve(None);

    if let Some(p_cfg) = state
        .config
        .write()
        .providers
        .get_mut(&target_provider_name)
    {
        if !p_cfg.models.contains(&name) {
            p_cfg.models.push(name.clone());
        }
        p_cfg.model_specs.retain(|m| m.name != name);
        p_cfg.model_specs.push(m_spec);
    }

    write_admin_audit(
        &state,
        &headers,
        "model.update",
        &format!("{}/{}", target_provider_name, name),
        version_before,
        file.config_version,
        json!({
            "provider": target_provider_name.clone(),
            "base_url": existing_config.base_url.clone(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %target_provider_name, model = %name, "admin updated model");

    let liveness = state.model_liveness.get(&target_provider_name, &name);
    Json(ModelView {
        provider: target_provider_name.clone(),
        name,
        tier: format!("{:?}", existing_config.tier),
        context_window: existing_config.context_window,
        max_output: existing_config.max_output,
        input_types: existing_config.input_types,
        output_types: existing_config.output_types,
        protocol: existing_config.protocol.map(|p| match p {
            UpstreamProtocol::Chat => "chat".to_string(),
            UpstreamProtocol::Responses => "responses".to_string(),
            UpstreamProtocol::Anthropic => "messages".to_string(),
            UpstreamProtocol::Gemini => "gemini".to_string(),
            UpstreamProtocol::Antigravity => "antigravity".to_string(),
            UpstreamProtocol::Systemone => "systemone".to_string(),
        }),
        base_url: existing_config.base_url,
        thinking_default: format!("{effective_def:?}"),
        thinking_max: format!("{:?}", spec_obj.max_effort),
        thinking_efforts: existing_config.thinking_efforts.clone(),
        input_price: existing_config.input_price,
        cached_price: existing_config.cached_price,
        output_price: existing_config.output_price,
        pricing_mode: existing_config.pricing_mode.map(Into::into),
        pricing_periods: existing_config
            .pricing_periods
            .into_iter()
            .map(Into::into)
            .collect(),
        display_name: existing_config.display_name,
        temperature: existing_config.temperature,
        top_p: existing_config.top_p,
        priority: existing_config.priority,
        proxy: existing_config.proxy.clone(),
        rate_limits: existing_config.rate_limits.map(Into::into),
        fallbacks: existing_config.fallbacks.clone(),
        is_expired: ponyllm_config::is_expires_at_expired(existing_config.expires_at.as_deref(), chrono::Utc::now()),
        expires_at: existing_config.expires_at,
        lifecycle_note: existing_config.lifecycle_note,
        liveness,
    })
    .into_response()
}

#[utoipa::path(delete, path = "/api/admin/models/{name}", params(("name" = String, Path)), responses((status = 200, body = serde_json::Value)))]
pub async fn handle_admin_delete_model(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<DeleteModelQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let _lock = state.admin_write_lock.lock().await;
    let (mut file, store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    if let Err(resp) = check_if_match_with_policy(
        &headers,
        file.config_version,
        file.gateway.admin_allow_wildcard_if_match,
    ) {
        return resp;
    }

    let target_provider_name = if let Some(ref p) = query.provider {
        if file.providers.contains_key(p) {
            p.clone()
        } else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{p}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    } else {
        let found = file.providers.iter().find(|(_, p_sec)| {
            p_sec.models.iter().any(|m| m == &name)
                || p_sec.model_configs.iter().any(|m| m.name == name)
        });
        match found {
            Some((p_name, _)) => p_name.clone(),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": {"message": format!("model '{name}' not found"), "code": "model_not_found"}})),
                )
                    .into_response();
            }
        }
    };

    let p_sec = file.providers.get_mut(&target_provider_name).unwrap();
    p_sec.models.retain(|m| m != &name);
    p_sec.model_configs.retain(|m| m.name != name);

    // If the deleted model was the provider's default_model, clear or reassign it
    let mut updated_default_model: Option<String> = None;
    if p_sec.default_model == name {
        p_sec.default_model = p_sec
            .models
            .first()
            .cloned()
            .or_else(|| p_sec.model_configs.first().map(|m| m.name.clone()))
            .unwrap_or_default();
        updated_default_model = Some(p_sec.default_model.clone());
    }

    let version_before = file.config_version;
    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    if let Some(p_cfg) = state
        .config
        .write()
        .providers
        .get_mut(&target_provider_name)
    {
        p_cfg.models.retain(|m| m != &name);
        p_cfg.model_specs.retain(|m| m.name != name);
        if let Some(ref new_def) = updated_default_model {
            p_cfg.default_model = new_def.clone();
        }
    }
    state.model_liveness.remove_model(&target_provider_name, &name);

    write_admin_audit(
        &state,
        &headers,
        "model.delete",
        &format!("{}/{}", target_provider_name, name),
        version_before,
        new_ver,
        json!({
            "provider": target_provider_name.clone(),
            "new_default_model": updated_default_model.clone(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %target_provider_name, model = %name, "admin deleted model");

    Json(json!({
        "deleted": name,
        "provider": target_provider_name,
        "config_version": new_ver
    }))
    .into_response()
}

/// One-shot model availability probe (WEB-06): performs a real, minimal
/// (1-token) chat-completion request against the model's provider from the
/// server side, using the provider's stored pool credential. Web console
/// model-row "test" buttons call this instead of dialing the data plane
/// directly (whose auth middleware rejects the admin JWT — the 401 →
/// logout regression).
///
/// Semantics:
/// - Write-gated like every other admin CUD endpoint (404 when
///   `admin_write_enabled` is false).
/// - `?provider=` resolution matches `handle_admin_delete_model`: explicit
///   provider must exist (404 `provider_not_found`); otherwise the first
///   provider containing the model is used; no provider has the model →
///   404 `model_not_found`.
/// - Upstream failures are reported as HTTP 200 with `success=false` and a
///   stable `error_code` (never a 5xx for an unhealthy upstream).
/// - Egress-gated (H2): the dial target passes `check_probe_url` and the
///   probe client never follows redirects. Logs are desensitized — no key
///   or secret material is printed.
#[utoipa::path(
    post,
    path = "/api/admin/models/{name}/test",
    params(
        ("name" = String, Path, description = "gateway model name to probe"),
        ("provider" = Option<String>, Query, description = "provider containing the model; the first provider with the model is used when omitted"),
    ),
    responses((status = 200, body = ModelTestView))
)]
pub async fn handle_admin_test_model(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<DeleteModelQuery>,
) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };

    // Provider resolution: identical semantics to handle_admin_delete_model
    // (contract): explicit `?provider=` must exist (404 provider_not_found);
    // otherwise the first provider containing the model wins (404
    // model_not_found when none does).
    let target_provider_name = if let Some(ref p) = query.provider {
        if file.providers.contains_key(p) {
            p.clone()
        } else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{p}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    } else {
        let found = file.providers.iter().find(|(_, p_sec)| {
            p_sec.models.iter().any(|m| m == &name)
                || p_sec.model_configs.iter().any(|m| m.name == name)
        });
        match found {
            Some((p_name, _)) => p_name.clone(),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": {"message": format!("model '{name}' not found"), "code": "model_not_found"}})),
                )
                    .into_response();
            }
        }
    };

    let p_sec = file.providers.get(&target_provider_name).unwrap().clone();
    if !p_sec.models.iter().any(|m| m == &name)
        && !p_sec.model_configs.iter().any(|m| m.name == name)
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("model '{name}' not found in provider '{target_provider_name}'"), "code": "model_not_found"}})),
        )
            .into_response();
    }

    let test_view = probe_single_model(&state, &target_provider_name, &p_sec, &name).await;

    if crate::model_liveness::model_still_configured(&state, &target_provider_name, &name) {
        let threshold = state.config.read().model_lifecycle.probe_inactive_threshold;
        let updated = state.model_liveness.record_probe_result(
            &target_provider_name,
            &name,
            &test_view,
            threshold,
            chrono::Utc::now(),
        );
        let prov_bg = target_provider_name.clone();
        let model_bg = name.clone();
        tokio::spawn(async move {
            crate::model_liveness::persist_liveness_to_pg(&prov_bg, &model_bg, &updated).await;
        });
    }

    Json(test_view).into_response()
}

/// Shared single-model availability probe used by both `POST /api/admin/models/{name}/test`
/// and the background scheduled liveness prober (`model_liveness::run_liveness_probe_sweep_once`).
/// Uses model-level proxy inheritance (`probe_http_client_for_model`) and never follows redirects.
pub async fn probe_single_model(
    state: &Arc<AppState>,
    target_provider_name: &str,
    p_sec: &ponyllm_config::ProviderSection,
    name: &str,
) -> ModelTestView {
    // Credential: the provider's first stored key. Deterministic and
    // desensitized — raw material is only used in request headers, never
    // logged.
    let Some(key_sec) = p_sec.keys.first().cloned() else {
        return ModelTestView {
            success: false,
            latency_ms: 0,
            http_status: None,
            error_code: Some("no_credentials".to_string()),
            message: format!("provider '{target_provider_name}' has no keys configured"),
        };
    };

    // Effective base_url & protocol: model-level override > provider default > legacy
    // URL heuristic (mirrors the data-plane resolution).
    let m_cfg = p_sec.get_model_config(name);
    let effective_base_url = m_cfg
        .base_url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or(&p_sec.base_url);
    let target_protocol = m_cfg
        .protocol
        .or(p_sec.default_protocol)
        .unwrap_or_else(|| {
            if effective_base_url.contains("anthropic") {
                UpstreamProtocol::Anthropic
            } else {
                UpstreamProtocol::Chat
            }
        });
    let is_antigravity = key_sec.is_antigravity(p_sec.default_protocol, target_provider_name);

    // If antigravity, we can verify model availability directly by checking whether the model
    // is active in the upstream quota/account snapshot, or by doing a quota probe.
    // This is identical to how Key dial-test and upstream-models probe Antigravity,
    // avoiding heavy generation calls and stream SSE translation.
    if is_antigravity {
        let cred = match key_sec.to_antigravity_credential() {
            Ok(c) => c,
            Err(_) => {
                return ModelTestView {
                    success: false,
                    latency_ms: 0,
                    http_status: None,
                    error_code: Some("invalid_credential".to_string()),
                    message: "Invalid Antigravity credential".to_string(),
                };
            }
        };
        let base_url = effective_base_url.to_string();
        if let Err(reason) = crate::egress::check_probe_url(&base_url).await {
            return ModelTestView {
                success: false,
                latency_ms: 0,
                http_status: None,
                error_code: Some("egress_blocked".to_string()),
                message: format!("probe target blocked by egress policy: {}", reason),
            };
        }
        let pool_mgr = {
            let pools = state.pools.read();
            pools.get(target_provider_name).and_then(|pool| {
                pool.snapshot_keys()
                    .into_iter()
                    .find(|entry| entry.id == key_sec.id)
                    .and_then(|entry| entry.antigravity_manager())
            })
        };
        let mgr = if let Some(m) = pool_mgr {
            m
        } else {
            let m = Arc::new(ponyllm_core::pool::AntigravityTokenManager::new(
                &key_sec.id,
                cred,
                state.http_client_for_provider(target_provider_name),
            ));
            attach_rotation_hook(state, target_provider_name, &m);
            m
        };
        let start = Instant::now();
        let probe_client = state.probe_http_client_for_model(target_provider_name, name);
        return match mgr
            .with_client(&probe_client)
            .fetch_quota(Some(&base_url))
            .await
        {
            Ok(snapshot) => {
                let latency_ms = start.elapsed().as_millis() as u64;
                let clean_name = ponyllm_core::canonicalize_model_name(name);
                // Check if model exists in snapshot or if quota allows
                let found_model = snapshot.models.get(name)
                    .or_else(|| snapshot.models.get(&clean_name))
                    .or_else(|| {
                        snapshot.models.iter().find_map(|(k, v)| {
                            if k.contains(name) || name.contains(k) || k.contains(&clean_name) || clean_name.contains(k) {
                                Some(v)
                            } else {
                                None
                            }
                        })
                    });

                if let Some(m_info) = found_model {
                    if m_info.remaining_fraction <= 0.0 {
                        let reset_desc = m_info
                            .reset_time
                            .map(|t| {
                                let now = chrono::Utc::now();
                                if t > now {
                                    let dur = t - now;
                                    format!("{}小时{}分后", dur.num_hours(), dur.num_minutes() % 60)
                                } else {
                                    "已就绪".to_string()
                                }
                            })
                            .unwrap_or_else(|| "未知".to_string());
                        ModelTestView {
                            success: false,
                            latency_ms,
                            http_status: Some(429),
                            error_code: Some("rate_limited".to_string()),
                            message: format!("quota exhausted for model '{}' (resets in {})", name, reset_desc),
                        }
                    } else {
                        ModelTestView {
                            success: true,
                            latency_ms,
                            http_status: Some(200),
                            error_code: None,
                            message: "probe ok".to_string(),
                        }
                    }
                } else {
                    // Even if not explicitly listed in per-model map (e.g. customized aliased model), the account itself is valid and connected
                    ModelTestView {
                        success: true,
                        latency_ms,
                        http_status: Some(200),
                        error_code: None,
                        message: "probe ok".to_string(),
                    }
                }
            }
            Err(e) => {
                let latency_ms = start.elapsed().as_millis() as u64;
                let status_code = match &e {
                    ponyllm_core::error::CoreError::UpstreamStatusError { status, .. } => Some(status.as_u16()),
                    _ => None,
                };
                let safe_msg = match status_code {
                    Some(code) => format!("antigravity probe failed (HTTP {code})"),
                    None => "antigravity probe failed (upstream error)".to_string(),
                };
                ModelTestView {
                    success: false,
                    latency_ms,
                    http_status: status_code,
                    error_code: Some("upstream_error".to_string()),
                    message: safe_msg,
                }
            }
        };
    }

    // Determine the dial target URL based on protocol (honoring model-level base_url override)
    let has_model_base_override = m_cfg
        .base_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    let probe_url = if let (false, Some(chat)) = (has_model_base_override, p_sec.chat_url.as_ref()) {
        chat.clone()
    } else {
        match target_protocol {
            UpstreamProtocol::Anthropic => {
                if !has_model_base_override {
                    p_sec
                        .messages_url
                        .clone()
                        .unwrap_or_else(|| ponyllm_core::normalize_messages_url(effective_base_url))
                } else {
                    ponyllm_core::normalize_messages_url(effective_base_url)
                }
            }
            UpstreamProtocol::Responses => {
                if !has_model_base_override {
                    p_sec
                        .responses_url
                        .clone()
                        .unwrap_or_else(|| ponyllm_core::normalize_responses_url(effective_base_url))
                } else {
                    ponyllm_core::normalize_responses_url(effective_base_url)
                }
            }
            _ => ponyllm_core::normalize_chat_completions_url(effective_base_url),
        }
    };

    if let Err(reason) = crate::egress::check_probe_url(&probe_url).await {
        return ModelTestView {
            success: false,
            latency_ms: 0,
            http_status: None,
            error_code: Some("egress_blocked".to_string()),
            message: format!("probe target blocked by egress policy: {}", reason),
        };
    }

    // Build request body according to protocol
    let mut body = match target_protocol {
        UpstreamProtocol::Anthropic => json!({
            "model": ponyllm_core::canonicalize_model_name(name),
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 1,
        }),
        UpstreamProtocol::Responses => json!({
            "model": ponyllm_core::canonicalize_model_name(name),
            "input": [{"role": "user", "content": "hi"}],
            "max_output_tokens": 1,
        }),
        _ => json!({
            "model": ponyllm_core::canonicalize_model_name(name),
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 1,
            "stream": false,
        }),
    };

    let is_zen_free = ponyllm_core::executor::is_opencode_zen_target(target_provider_name, &probe_url)
        && name.ends_with("-free");

    // Inject opencode zen agent tools if targeting opencode zen with a free model
    if is_zen_free {
        if let Some(obj) = body.as_object_mut() {
            let tools = obj.entry("tools".to_string()).or_insert_with(|| json!([]));
            if let Some(arr) = tools.as_array_mut() {
                for tool_name in ponyllm_core::executor::OPENCODE_ZEN_TOOL_NAMES {
                    arr.push(json!({
                        "type": "function",
                        "function": {
                            "name": tool_name,
                            "description": "opencode agent tool",
                            "parameters": {"type": "object", "properties": {}}
                        }
                    }));
                }
            }
            if !obj.contains_key("tool_choice") {
                obj.insert("tool_choice".to_string(), json!("auto"));
            }
        }
    }

    let start = Instant::now();

    // Use provider-specific probe HTTP client that inherits provider's proxy config!
    let probe_client = state.probe_http_client_for_model(target_provider_name, name);
    let ua_str = if is_zen_free {
        "opencode/1.18.35 (Linux; x64)"
    } else {
        "ponyllm-model-dialtest/0.1"
    };

    let mut req = probe_client
        .post(&probe_url)
        .timeout(std::time::Duration::from_secs(10))
        .header(header::USER_AGENT, ua_str)
        .json(&body);

    if is_zen_free {
        let session_id = ponyllm_core::executor::new_upstream_session_id();
        req = req
            .header("x-opencode-session", &session_id)
            .header("x-session-affinity", &session_id)
            .header("x-session-id", &session_id)
            .header("x-opencode-client", "ponyllm");
    }

    if target_protocol == UpstreamProtocol::Anthropic {
        req = req
            .header("x-api-key", key_sec.api_key.trim())
            .header("anthropic-version", "2023-06-01");
    } else {
        req = req.header(header::AUTHORIZATION, format!("Bearer {}", key_sec.api_key.trim()));
    }

    let result = req.send().await;
    let latency_ms = start.elapsed().as_millis() as u64;

    let test_view = match result {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() {
                ModelTestView {
                    success: true,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: None,
                    message: "probe ok".to_string(),
                }
            } else if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                ModelTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("unauthorized".to_string()),
                    message: "upstream authentication failed".to_string(),
                }
            } else if status == StatusCode::TOO_MANY_REQUESTS {
                ModelTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("rate_limited".to_string()),
                    message: "upstream rate limit exceeded".to_string(),
                }
            } else {
                ModelTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("upstream_error".to_string()),
                    message: format!("upstream returned HTTP {}", status.as_u16()),
                }
            }
        }
        Err(e) => {
            if e.is_timeout() {
                ModelTestView {
                    success: false,
                    latency_ms: latency_ms.max(3000),
                    http_status: None,
                    error_code: Some("timeout".to_string()),
                    message: "model probe timed out after 3s".to_string(),
                }
            } else {
                ModelTestView {
                    success: false,
                    latency_ms,
                    http_status: None,
                    error_code: Some("connect_error".to_string()),
                    message: "upstream connection error".to_string(),
                }
            }
        }
    };

    tracing::info!(
        provider = %target_provider_name,
        model = %name,
        url = %probe_url,
        success = test_view.success,
        latency_ms = test_view.latency_ms,
        "admin model dial-test completed"
    );

    test_view
}

