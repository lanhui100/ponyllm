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

#[utoipa::path(get, path = "/api/admin/overview", responses((status = 200, body = OverviewView)))]
pub async fn handle_admin_overview(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp.into_response(),
    };
    let cfg = state.config.read();
    let keys_total: usize = file.providers.values().map(|p| p.keys.len()).sum();
    let keys_active: usize = state
        .pools
        .read()
        .values()
        .map(|pool| {
            pool.list_keys()
                .iter()
                .filter(|(_, _, _, s)| key_state_name(*s) == "active")
                .count()
        })
        .sum();
    Json(OverviewView {
        version: env!("CARGO_PKG_VERSION").to_string(),
        bind: bind_of(&state),
        auth_mode: auth_mode(&state).to_string(),
        providers: cfg.providers.len(),
        keys: keys_total,
        keys_active,
        hot_reload_ms: state.config_poll_ms,
        admin_write_enabled: cfg.admin_write_enabled,
        config_version: file.config_version,
        auth_compat: match cfg.auth_compat {
            ponyllm_config::AuthCompat::LegacyOnly => "legacy-only",
            ponyllm_config::AuthCompat::Dual => "dual",
            ponyllm_config::AuthCompat::Strict => "strict",
        }
        .to_string(),
    })
    .into_response()
}

#[utoipa::path(get, path = "/api/admin/providers", responses((status = 200, body = [ProviderView])))]
pub async fn handle_admin_providers(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let cfg = state.config.read();
    let mut views: Vec<ProviderView> = cfg
        .providers
        .iter()
        .map(|(name, p)| ProviderView {
            name: name.clone(),
            base_url: p.base_url.clone(),
            default_model: p.default_model.clone(),
            strategy: p.strategy.clone(),
            billing_mode: format!("{:?}", p.billing_mode),
            input_price: p.input_price,
            cached_price: p.cached_price,
            output_price: p.output_price,
            models: p.model_specs.len(),
            default_protocol: p
                .default_protocol
                .map(|proto| format!("{proto:?}").to_lowercase()),
            chat_url: p.chat_url.clone(),
            responses_url: p.responses_url.clone(),
            messages_url: p.messages_url.clone(),
            rate_limits: p.rate_limits.map(Into::into),
            ttfb_timeout_secs: p.ttfb_timeout_secs,
            egress_pool: if p.egress_pool.is_empty() {
                None
            } else {
                Some(
                    p.egress_pool
                        .iter()
                        .map(|e| crate::egress::sanitize_egress_entry_for_view(e))
                        .collect(),
                )
            },
            egress_strategy: p.egress_strategy.clone(),
        })
        .collect();
    views.sort_by(|a, b| a.name.cmp(&b.name));
    Json(views)
}

#[utoipa::path(post, path = "/api/admin/providers", request_body = CreateProviderPayload, responses((status = 201, body = ProviderView)))]
pub async fn handle_admin_create_provider(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<CreateProviderPayload>,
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

    let name = payload.name.trim().to_string();
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "provider name cannot be empty", "code": "invalid_provider_name"}})),
        )
            .into_response();
    }
    if file.providers.contains_key(&name) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": {"message": format!("provider '{name}' already exists"), "code": "provider_already_exists"}})),
        )
            .into_response();
    }

    let default_model = if payload.default_model.trim().is_empty() {
        "default".to_string()
    } else {
        payload.default_model.trim().to_string()
    };
    let strategy = if payload.strategy.trim().is_empty() {
        "priority".to_string()
    } else {
        payload.strategy.trim().to_string()
    };
    let billing = match payload.billing_mode.to_ascii_lowercase().as_str() {
        "free" => BillingMode::Free,
        _ => BillingMode::Metered,
    };
    let default_proto = payload
        .default_protocol
        .as_deref()
        .and_then(parse_protocol_opt);

    // H2: same strict field validation as the CLI (scheme/format), plus an
    // egress guard on every URL the gateway will later dial from admin
    // probes. `proxy` gets its own policy (loopback allowed, private/
    // metadata refused) — see check_proxy_url_fast.
    if let Err(msg) = ponyllm_config::validate_provider_fields(
        &payload.base_url,
        &default_model,
        &strategy,
        &payload.billing_mode,
        payload.chat_url.as_deref(),
        payload.responses_url.as_deref(),
        payload.messages_url.as_deref(),
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_provider_fields"}})),
        )
            .into_response();
    }
    for (label, url) in [
        ("base_url", Some(payload.base_url.as_str())),
        ("chat_url", payload.chat_url.as_deref()),
        ("responses_url", payload.responses_url.as_deref()),
        ("messages_url", payload.messages_url.as_deref()),
    ] {
        if let Some(u) = url {
            // G2 first: an SSRF probe-target domain is never exempted by
            // PONYLLM_PROBE_ALLOWLIST, so it must be judged before the
            // allowlist-aware egress check below can say "ok".
            if let Some(resp) = probe_target_blocked(label, u) {
                return resp;
            }
            if let Err(reason) = crate::egress::check_probe_url_fast(u) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("{} blocked by egress policy: {}", label, reason), "code": "egress_blocked"}})),
                )
                    .into_response();
            }
        }
    }
    // G1: provider count cap (`gateway.admin_max_providers`). Judged AFTER the
    // egress gates but still before any disk write or in-memory mutation, so a
    // rejected create leaves the config file untouched and `config_version`
    // unadvanced — callers can retry the exact same request once an operator
    // raises the limit.
    //
    // Ordering is contract-locked: G2 must answer first. A probe-target write
    // that is also over the cap has to report `egress_blocked` (the security
    // finding), not `provider_limit_exceeded` (a capacity complaint) — otherwise
    // an attacker at the cap could never learn the target was the problem, and
    // the frozen acceptance test asserts exactly this precedence.
    if let Some(limit) = file.gateway.admin_max_providers {
        if file.providers.len() >= limit {
            tracing::warn!(
                limit,
                current = file.providers.len(),
                "admin create provider rejected: provider limit reached"
            );
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "message": format!("provider limit reached (limit={limit})"),
                        "code": "provider_limit_exceeded"
                    }
                })),
            )
                .into_response();
        }
    }

    if let Some(ref proxy) = payload.proxy {
        if !proxy.trim().is_empty() {
            if let Err(reason) = crate::egress::check_proxy_url_fast(proxy) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("proxy blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
                )
                    .into_response();
            }
        }
    }
    // Egress pool entries (contract C3/C7): same SSRF posture as the proxy
    // guard — direct/none/empty legal, proxy URLs validated, private/
    // metadata/bad-scheme refused; the strategy string must parse.
    if let Some(ref pool) = payload.egress_pool {
        for entry in pool {
            if let Err(reason) = crate::egress::check_egress_pool_entry(entry) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("egress pool entry blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
                )
                    .into_response();
            }
        }
    }
    if let Some(ref s) = payload.egress_strategy {
        if s.parse::<ponyllm_core::pool::EgressStrategy>().is_err() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("invalid egress_strategy '{}': must be round_robin or priority", s), "code": "invalid_egress_strategy"}})),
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

    let egress_pool = payload.egress_pool.clone().unwrap_or_default();
    let egress_strategy = payload
        .egress_strategy
        .clone()
        .unwrap_or_else(ponyllm_config::default_egress_strategy);

    let p_sec = ProviderSection {
        rate_limits: payload.rate_limits.map(Into::into),
        base_url: payload.base_url.clone(),
        default_model: default_model.clone(),
        strategy: strategy.clone(),
        billing_mode: billing,
        input_price: payload.input_price,
        cached_price: payload.cached_price,
        output_price: payload.output_price,
        models: vec![default_model.clone()],
        model_configs: vec![],
        keys: vec![],
        default_protocol: default_proto,
        chat_url: payload.chat_url.clone(),
        responses_url: payload.responses_url.clone(),
        messages_url: payload.messages_url.clone(),
        proxy: payload.proxy.clone(),
        timeout_secs: payload.timeout_secs,
        ttfb_timeout_secs: payload.ttfb_timeout_secs,
        egress_pool: egress_pool.clone(),
        egress_strategy: egress_strategy.clone(),
        retry_policy: Default::default(),
        spend_caps: Vec::new(),
        fallback_base_urls: Vec::new(),
        off_until: None,
    };
    file.providers.insert(name.clone(), p_sec);

    if let Err(resp) = save_store_config(&state, &mut file, &store_version).await {
        return resp;
    }

    let p_cfg = ProviderConfig {
        rate_limits: payload.rate_limits.map(Into::into),
        base_url: payload.base_url.clone(),
        default_model: default_model.clone(),
        strategy: strategy.clone(),
        billing_mode: billing,
        input_price: payload.input_price,
        cached_price: payload.cached_price,
        output_price: payload.output_price,
        models: vec![default_model.clone()],
        model_specs: vec![],
        default_protocol: default_proto,
        chat_url: payload.chat_url.clone(),
        responses_url: payload.responses_url.clone(),
        messages_url: payload.messages_url.clone(),
        proxy: payload.proxy,
        timeout_secs: payload.timeout_secs,
        ttfb_timeout_secs: payload.ttfb_timeout_secs,
        egress_pool: egress_pool.clone(),
        egress_strategy: egress_strategy.clone(),
        spend_caps: Vec::new(),
        key_spend_caps: std::collections::HashMap::new(),
        configured_key_ids: Vec::new(),
        fallback_base_urls: Vec::new(),
        off_until: None,
    };
    { let mut cfg = state.config.write(); cfg.providers.insert(name.clone(), p_cfg); cfg.provider_retry_policies.remove(&name); }

    let core_strat = parse_pool_strategy(&strategy);
    state
        .pools
        .write()
        .insert(name.clone(), Arc::new(KeyPool::new(&name, core_strat)));
    // Live egress pool (contract C7): built from the just-written config.
    state.rebuild_egress_pool_for(&name);

    // G4: one line per successful write (audit failures never fail the write).
    write_admin_audit(
        &state,
        &headers,
        "provider.create",
        &name,
        version_before,
        file.config_version,
        json!({
            "base_url": payload.base_url.clone(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %name, "admin created provider");

    (
        StatusCode::CREATED,
        Json(ProviderView {
            name,
            base_url: payload.base_url,
            default_model,
            strategy,
            billing_mode: format!("{billing:?}"),
            input_price: payload.input_price,
            cached_price: payload.cached_price,
            output_price: payload.output_price,
            models: 0,
            default_protocol: payload.default_protocol,
            chat_url: payload.chat_url,
            responses_url: payload.responses_url,
            messages_url: payload.messages_url,
            rate_limits: payload.rate_limits,
            ttfb_timeout_secs: payload.ttfb_timeout_secs,
            egress_pool: if egress_pool.is_empty() {
                None
            } else {
                Some(
                    egress_pool
                        .iter()
                        .map(|e| crate::egress::sanitize_egress_entry_for_view(e))
                        .collect(),
                )
            },
            egress_strategy,
        }),
    )
        .into_response()
}

#[utoipa::path(put, path = "/api/admin/providers/{name}", params(("name" = String, Path)), request_body = UpdateProviderPayload, responses((status = 200, body = ProviderView)))]
pub async fn handle_admin_update_provider(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<UpdateProviderPayload>,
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

    let p = match file.providers.get_mut(&name) {
        Some(p) => p,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{name}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    };

    if let Some(ref bu) = payload.base_url {
        p.base_url = bu.clone();
    }
    if let Some(ref dm) = payload.default_model {
        p.default_model = dm.clone();
    }
    if let Some(ref strat) = payload.strategy {
        p.strategy = strat.clone();
    }
    if let Some(ref dp) = payload.default_protocol {
        p.default_protocol = if dp.trim().is_empty() {
            None
        } else {
            parse_protocol_opt(dp)
        };
    }
    if let Some(ref chat_url) = payload.chat_url {
        p.chat_url = if chat_url.trim().is_empty() {
            None
        } else {
            Some(chat_url.trim().to_string())
        };
    }
    if let Some(ref responses_url) = payload.responses_url {
        p.responses_url = if responses_url.trim().is_empty() {
            None
        } else {
            Some(responses_url.trim().to_string())
        };
    }
    if let Some(ref messages_url) = payload.messages_url {
        p.messages_url = if messages_url.trim().is_empty() {
            None
        } else {
            Some(messages_url.trim().to_string())
        };
    }
    if let Some(ref proxy) = payload.proxy {
        p.proxy = if proxy.trim().is_empty() {
            None
        } else {
            Some(proxy.trim().to_string())
        };
    }
    if let Some(t) = payload.timeout_secs {
        p.timeout_secs = Some(t);
    }
    if let Some(t) = payload.ttfb_timeout_secs {
        p.ttfb_timeout_secs = Some(t);
    }
    match payload.rate_limits {
        Some(Some(rl)) => {
            if let Err(msg) = RateLimits::from(rl).validate() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": msg, "code": "invalid_rate_limits"}})),
                )
                    .into_response();
            }
            p.rate_limits = Some(RateLimits::from(rl));
        }
        // Explicit `null`: clear the provider-level default back to unlimited.
        Some(None) => {
            p.rate_limits = None;
        }
        None => {}
    }

    // H2: same format validation as create (strategy/billing/URLs), then the
    // egress guard on the effective URLs. Field-level validation must run
    // even when only a subset of fields is patched.
    {
        let strategy_check = payload.strategy.as_deref().unwrap_or(&p.strategy);
        let billing_check = match p.billing_mode {
            BillingMode::Free => "free",
            BillingMode::Metered => "metered",
            BillingMode::Plan => "plan",
        };
        if let Err(msg) = ponyllm_config::validate_provider_fields(
            &p.base_url,
            &p.default_model,
            strategy_check,
            billing_check,
            p.chat_url.as_deref(),
            p.responses_url.as_deref(),
            p.messages_url.as_deref(),
        ) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_provider_fields"}})),
            )
                .into_response();
        }
    }
    // H2: validate the effective URLs after mutation, before persisting
    // (same policy as create; `proxy` uses its own loopback-tolerant policy).
    for (label, url) in [
        ("base_url", Some(p.base_url.as_str())),
        ("chat_url", p.chat_url.as_deref()),
        ("responses_url", p.responses_url.as_deref()),
        ("messages_url", p.messages_url.as_deref()),
    ] {
        if let Some(u) = url {
            // G2 first: an SSRF probe-target domain is never exempted by
            // PONYLLM_PROBE_ALLOWLIST, so it must be judged before the
            // allowlist-aware egress check below can say "ok".
            if let Some(resp) = probe_target_blocked(label, u) {
                return resp;
            }
            if let Err(reason) = crate::egress::check_probe_url_fast(u) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("{} blocked by egress policy: {}", label, reason), "code": "egress_blocked"}})),
                )
                    .into_response();
            }
        }
    }
    if let Some(ref proxy) = p.proxy {
        if let Err(reason) = crate::egress::check_proxy_url_fast(proxy) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("proxy blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
    }
    // Egress pool patch (contract C7): entries validated with the shared
    // egress policy; explicit `[]` clears the pool and falls back to the
    // single-`proxy` semantics; absent leaves it untouched.
    if let Some(ref pool) = payload.egress_pool {
        for entry in pool {
            if let Err(reason) = crate::egress::check_egress_pool_entry(entry) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("egress pool entry blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
                )
                    .into_response();
            }
        }
        p.egress_pool = pool.clone();
    }
    if let Some(ref strategy) = payload.egress_strategy {
        if strategy
            .parse::<ponyllm_core::pool::EgressStrategy>()
            .is_err()
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("invalid egress_strategy '{}': must be round_robin or priority", strategy), "code": "invalid_egress_strategy"}})),
            )
                .into_response();
        }
        p.egress_strategy = strategy.clone();
    }

    let updated_p = p.clone();

    let version_before = file.config_version;
    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    if let Some(p_cfg) = state.config.write().providers.get_mut(&name) {
        p_cfg.base_url = updated_p.base_url.clone();
        p_cfg.default_model = updated_p.default_model.clone();
        p_cfg.strategy = updated_p.strategy.clone();
        p_cfg.default_protocol = updated_p.default_protocol;
        p_cfg.chat_url = updated_p.chat_url.clone();
        p_cfg.responses_url = updated_p.responses_url.clone();
        p_cfg.messages_url = updated_p.messages_url.clone();
        p_cfg.proxy = updated_p.proxy.clone();
        p_cfg.timeout_secs = updated_p.timeout_secs;
        p_cfg.ttfb_timeout_secs = updated_p.ttfb_timeout_secs;
        p_cfg.rate_limits = updated_p.rate_limits;
        p_cfg.egress_pool = updated_p.egress_pool.clone();
        p_cfg.egress_strategy = updated_p.egress_strategy.clone();
    }

    if payload.strategy.is_some() || payload.proxy.is_some() {
        let core_strat = parse_pool_strategy(&updated_p.strategy);
        let new_pool = Arc::new(KeyPool::new(&name, core_strat));
        for k in &updated_p.keys {
            new_pool.add_key(build_pool_entry(&state, &name, &updated_p, k));
        }
        // Provider 编辑触发的整池重建同样必须继承运行时状态（进行中的资格
        // 冻结/冷却及其原因），否则编辑一次 provider 即复活被冻结账号。
        if let Some(old_pool) = state.pools.read().get(&name) {
            new_pool.inherit_runtime_state(old_pool);
        }
        state.pools.write().insert(name.clone(), new_pool);
    }
    // Live egress pool (contract C7): rebuild from the patched config,
    // preserving live per-exit cooldowns when the pool shape did not change.
    state.rebuild_egress_pool_for(&name);

    write_admin_audit(
        &state,
        &headers,
        "provider.update",
        &name,
        version_before,
        new_ver,
        json!({
            "base_url": updated_p.base_url.clone(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %name, "admin updated provider");

    let view = ProviderView {
        name: name.clone(),
        base_url: updated_p.base_url,
        default_model: updated_p.default_model,
        strategy: updated_p.strategy,
        billing_mode: format!("{:?}", updated_p.billing_mode),
        input_price: updated_p.input_price,
        cached_price: updated_p.cached_price,
        output_price: updated_p.output_price,
        models: updated_p.models.len(),
        default_protocol: updated_p
            .default_protocol
            .map(|pr| format!("{pr:?}").to_lowercase()),
        chat_url: updated_p.chat_url,
        responses_url: updated_p.responses_url,
        messages_url: updated_p.messages_url,
        rate_limits: updated_p.rate_limits.map(Into::into),
        ttfb_timeout_secs: updated_p.ttfb_timeout_secs,
        egress_pool: if updated_p.egress_pool.is_empty() {
            None
        } else {
            Some(
                updated_p
                    .egress_pool
                    .iter()
                    .map(|e| crate::egress::sanitize_egress_entry_for_view(e))
                    .collect(),
            )
        },
        egress_strategy: updated_p.egress_strategy.clone(),
    };

    (
        StatusCode::OK,
        [("ETag", format!("\"{new_ver}\""))],
        Json(view),
    )
        .into_response()
}

#[utoipa::path(delete, path = "/api/admin/providers/{name}", params(("name" = String, Path)), responses((status = 200, body = serde_json::Value)))]
pub async fn handle_admin_delete_provider(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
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

    let version_before = file.config_version;
    let removed = match file.providers.remove(&name) {
        Some(p) => p,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{name}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    };

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    { let mut cfg = state.config.write(); cfg.providers.remove(&name); cfg.provider_retry_policies.remove(&name); }
    state.pools.write().remove(&name);
    state.egress_pools.write().remove(&name);
    state.stream_proj.remove_node(&name);
    state.connectivity_sampler.remove_provider(&name);
    state.model_liveness.remove_provider(&name);

    // The deleted provider's upstream is the single most useful fact for a
    // post-incident review, so it goes into `detail` before the value is gone.
    write_admin_audit(
        &state,
        &headers,
        "provider.delete",
        &name,
        version_before,
        new_ver,
        json!({
            "base_url": removed.base_url,
            "default_model": removed.default_model,
            "model_count": removed.models.len(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %name, "admin deleted provider");

    Json(json!({"deleted": name, "config_version": new_ver})).into_response()
}

#[utoipa::path(get, path = "/api/admin/providers/{name}/models", params(("name" = String, Path)), responses((status = 200, body = [ModelView])))]
pub async fn handle_admin_provider_models(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    let cfg = state.config.read();
    let Some(p) = cfg.providers.get(&name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("provider '{name}' not found"), "code": "provider_not_found"}})),
        )
            .into_response();
    };
    let views: Vec<ModelView> = p
        .model_specs
        .iter()
        .map(|m| {
            let spec = m.thinking_spec();
            let effective_default = spec.resolve(None);
            ModelView {
                provider: name.clone(),
                name: m.name.clone(),
                tier: format!("{:?}", m.tier),
                context_window: m.context_window.clone(),
                max_output: m.max_output.clone(),
                input_types: m.input_types.clone(),
                output_types: m.output_types.clone(),
                protocol: m.protocol.as_ref().map(|p| match p {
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
                liveness: state.model_liveness.get(&name, &m.name),
            }
        })
        .collect();
    Json(views).into_response()
}

