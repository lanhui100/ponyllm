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

#[utoipa::path(get, path = "/api/admin/keys", responses((status = 200, body = [KeyView])))]
pub async fn handle_admin_keys(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    let mut views: Vec<KeyView> = Vec::new();
    let pools = state.pools.read();
    for (provider, pool) in pools.iter() {
        let file_keys = file
            .providers
            .get(provider)
            .map(|p| p.keys.clone())
            .unwrap_or_default();
        for (id, priority, weight, key_state) in pool.list_keys() {
            let raw = file_keys
                .iter()
                .find(|k| k.id == id)
                .map(|k| k.api_key.clone())
                .unwrap_or_default();
            let (cooldown_remaining, cooldown_reset_at) = pool.key_cooldown(&id);
            let usage = pool
                .snapshot_keys()
                .into_iter()
                .find(|k| k.id == id)
                .map(|k| {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    k.usage_tracker.estimate_capacity(now_ms, None)
                });
            let disabled_reason = if key_state == ponyllm_core::pool::KeyState::Disabled {
                pool.key_disabled_reason(&id)
            } else {
                None
            };
            let cooldown_reason = pool
                .key_cooldown_reason(&id)
                .map(|r| r.as_str().to_string());
            let error_message = pool.key_error_reason(&id);
            views.push(KeyView {
                provider: provider.clone(),
                id,
                masked_key: ponyllm_core::telemetry::FlightRecorder::sanitize_key(&raw),
                priority,
                weight,
                state: key_state_name(key_state).to_string(),
                cooldown_remaining_secs: cooldown_remaining.map(|d| d.as_secs()),
                cooldown_reset_at: cooldown_reset_at
                    .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()),
                cooldown_reason,
                error_message,
                disabled_reason,
                usage,
            });
        }
    }
    views.sort_by(|a, b| a.provider.cmp(&b.provider).then(a.id.cmp(&b.id)));
    Json(views).into_response()
}

#[utoipa::path(post, path = "/api/admin/keys", request_body = CreateKeyPayload, responses((status = 201, body = CreateKeyResponse)))]
pub async fn handle_admin_create_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<CreateKeyPayload>,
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

    let Some(p_sec) = file.providers.get_mut(&payload.provider) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("provider '{}' not found", payload.provider), "code": "provider_not_found"}})),
        )
            .into_response();
    };

    let key_id = payload.id.trim().to_string();
    if key_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "key id cannot be empty", "code": "invalid_key_id"}})),
        )
            .into_response();
    }
    if p_sec.keys.iter().any(|k| k.id == key_id) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": {"message": format!("key '{key_id}' already exists in provider '{}'", payload.provider), "code": "key_already_exists"}})),
        )
            .into_response();
    }

    let final_priority = payload
        .priority
        .unwrap_or_else(|| p_sec.keys.iter().map(|k| k.priority).max().unwrap_or(0) + 1);
    let final_weight = payload.weight.unwrap_or(10);

    p_sec.keys.push(KeySection {
        id: key_id.clone(),
        api_key: payload.api_key.clone(),
        account_id: None,
        priority: final_priority,
        weight: final_weight,
        spend_caps: Vec::new(),
        off_until: None,
    });

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    if let Some(pool) = state.pools.read().get(&payload.provider) {
        let entry = match file.providers.get(&payload.provider) {
            Some(p_sec) => build_pool_entry(
                &state,
                &payload.provider,
                p_sec,
                &KeySection {
                    id: key_id.clone(),
                    api_key: payload.api_key.clone(),
                    account_id: None,
                    priority: final_priority,
                    weight: final_weight,
                    spend_caps: Vec::new(),
                    off_until: None,
                },
            ),
            None => ApiKeyEntry::new(&key_id, &payload.api_key, final_priority, final_weight),
        };
        pool.add_key(entry);
    }

    tracing::info!(provider = %payload.provider, key_id = %key_id, "admin created key");

    let mut resp = (
        StatusCode::CREATED,
        Json(CreateKeyResponse {
            provider: payload.provider,
            id: key_id,
            api_key: payload.api_key,
            priority: final_priority,
            weight: final_weight,
            state: "active".to_string(),
            config_version: new_ver,
        }),
    )
        .into_response();

    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

#[utoipa::path(put, path = "/api/admin/keys/{id}", params(("id" = String, Path)), request_body = UpdateKeyPayload, responses((status = 200, body = KeyView)))]
pub async fn handle_admin_update_key(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<UpdateKeyPayload>,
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
        let found = file
            .providers
            .iter()
            .find(|(_, p_sec)| p_sec.keys.iter().any(|k| k.id == id));
        match found {
            Some((p_name, _)) => p_name.clone(),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": {"message": format!("key '{id}' not found"), "code": "key_not_found"}})),
                )
                    .into_response();
            }
        }
    };

    let (strat, updated_key_sec, all_keys) = {
        let p_sec = file.providers.get_mut(&target_provider_name).unwrap();
        let Some(key_sec) = p_sec.keys.iter_mut().find(|k| k.id == id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("key '{id}' not found in provider '{target_provider_name}'"), "code": "key_not_found"}})),
            )
                .into_response();
        };
        if let Some(p) = payload.priority {
            key_sec.priority = p;
        }
        if let Some(w) = payload.weight {
            key_sec.weight = w;
        }
        (
            parse_pool_strategy(&p_sec.strategy),
            key_sec.clone(),
            p_sec.keys.clone(),
        )
    };

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Hot-rebuild KeyPool with updated keys, inheriting runtime state (disabled_reason, cooldown)
    let old_pool_opt = state.pools.read().get(&target_provider_name).cloned();
    let new_pool = Arc::new(KeyPool::new(&target_provider_name, strat));
    if let Some(p_sec) = file.providers.get(&target_provider_name) {
        for k in &all_keys {
            new_pool.add_key(build_pool_entry(&state, &target_provider_name, p_sec, k));
        }
    } else {
        for k in &all_keys {
            new_pool.add_key(ApiKeyEntry::new(&k.id, &k.api_key, k.priority, k.weight));
        }
    }

    if let Some(old_pool) = old_pool_opt {
        // Hot-rebuild runtime-state inheritance (cooldown + reason +
        // disabled_reason + error_reason): a key edit inside a 3-day
        // eligibility freeze must not revive the account mid-freeze.
        new_pool.inherit_runtime_state(&old_pool);
    }

    state
        .pools
        .write()
        .insert(target_provider_name.clone(), new_pool.clone());

    tracing::info!(provider = %target_provider_name, key_id = %id, priority = updated_key_sec.priority, weight = updated_key_sec.weight, "admin updated key");

    let status = new_pool
        .get_key_status(&id)
        .unwrap_or(ponyllm_core::pool::KeyState::Active);
    let (cooldown_remaining, cooldown_reset_at) = new_pool.key_cooldown(&id);

    let disabled_reason = if status == ponyllm_core::pool::KeyState::Disabled {
        new_pool.key_disabled_reason(&id)
    } else {
        None
    };
    let cooldown_reason = new_pool
        .key_cooldown_reason(&id)
        .map(|r| r.as_str().to_string());
    let error_message = new_pool.key_error_reason(&id);

    let view = KeyView {
        id: updated_key_sec.id,
        provider: target_provider_name,
        masked_key: ponyllm_core::telemetry::FlightRecorder::sanitize_key(&updated_key_sec.api_key),
        priority: updated_key_sec.priority,
        weight: updated_key_sec.weight,
        state: match status {
            ponyllm_core::pool::KeyState::Active => "active".to_string(),
            ponyllm_core::pool::KeyState::CoolingDown => "cooling_down".to_string(),
            ponyllm_core::pool::KeyState::Disabled => "disabled".to_string(),
        },
        cooldown_remaining_secs: cooldown_remaining.map(|d| d.as_secs()),
        cooldown_reset_at: cooldown_reset_at
            .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()),
        cooldown_reason,
        error_message,
        disabled_reason,
        usage: None,
    };

    let mut resp = (StatusCode::OK, Json(view)).into_response();
    resp.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"{}\"", new_ver)).unwrap(),
    );
    resp
}

#[utoipa::path(delete, path = "/api/admin/keys/{id}", params(("id" = String, Path)), responses((status = 200, body = serde_json::Value)))]
pub async fn handle_admin_delete_key(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<DeleteKeyQuery>,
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
        let found = file
            .providers
            .iter()
            .find(|(_, p_sec)| p_sec.keys.iter().any(|k| k.id == id));
        match found {
            Some((p_name, _)) => p_name.clone(),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": {"message": format!("key '{id}' not found"), "code": "key_not_found"}})),
                )
                    .into_response();
            }
        }
    };

    let (strat, remaining_keys) = {
        let p_sec = file.providers.get_mut(&target_provider_name).unwrap();
        p_sec.keys.retain(|k| k.id != id);
        (parse_pool_strategy(&p_sec.strategy), p_sec.keys.clone())
    };

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Hot-rebuild KeyPool with remaining keys (P0-4: same Antigravity
    // branching as create-key, never a bare static entry). Runtime state of
    // the surviving keys (cooldown/reason/disabled/error_reason) is inherited
    // too — deleting one key must not revive another account mid-freeze.
    let old_pool_opt = state.pools.read().get(&target_provider_name).cloned();
    let new_pool = Arc::new(KeyPool::new(&target_provider_name, strat));
    if let Some(p_sec) = file.providers.get(&target_provider_name) {
        for k in &remaining_keys {
            new_pool.add_key(build_pool_entry(&state, &target_provider_name, p_sec, k));
        }
    } else {
        for k in &remaining_keys {
            new_pool.add_key(ApiKeyEntry::new(&k.id, &k.api_key, k.priority, k.weight));
        }
    }
    if let Some(old_pool) = old_pool_opt {
        new_pool.inherit_runtime_state(&old_pool);
    }
    state
        .pools
        .write()
        .insert(target_provider_name.clone(), new_pool);

    tracing::info!(provider = %target_provider_name, key_id = %id, "admin deleted key");

    Json(json!({
        "deleted": id,
        "provider": target_provider_name,
        "config_version": new_ver
    }))
    .into_response()
}

#[utoipa::path(post, path = "/api/admin/keys/{id}/test", params(("id" = String, Path)), responses((status = 200, body = KeyTestView)))]
pub async fn handle_admin_test_key(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };

    let found = file.providers.iter().find_map(|(p_name, p_sec)| {
        p_sec
            .keys
            .iter()
            .find(|k| k.id == id)
            .map(|k| (p_name.clone(), p_sec.clone(), k.clone()))
    });

    let Some((p_name, p_sec, key_sec)) = found else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("key '{id}' not found"), "code": "key_not_found"}})),
        )
            .into_response();
    };

    let base_url = p_sec.base_url.clone();
    if key_sec.is_antigravity(p_sec.default_protocol, &p_name) {
        // H2: the agy quota probe POSTs to {base_url}/v1internal:… with a
        // Bearer token — a hostile base_url would exfiltrate it. Gate the
        // endpoint the same way as the OpenAI probe below.
        if let Err(reason) = crate::egress::check_probe_url(&base_url).await {
            return Json(KeyTestView {
                success: false,
                latency_ms: 0,
                http_status: None,
                error_code: Some("egress_blocked".to_string()),
                message: format!("probe target blocked by egress policy: {}", reason),
                quota: None,
                quota_groups: None,
                usage: None,
            })
            .into_response();
        }
        let cred = match key_sec.to_antigravity_credential() {
            Ok(c) => c,
            Err(e) => {
                return Json(KeyTestView {
                    success: false,
                    latency_ms: 0,
                    http_status: None,
                    error_code: Some("invalid_credential".to_string()),
                    message: format!("Invalid Antigravity credential: {}", e),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                })
                .into_response();
            }
        };

        let start = Instant::now();
        // Probe through the provider-effective client (P0-7): OAuth and the
        // data plane must share the egress IP, otherwise Google sees the
        // token minted on one IP and used on another (sharing-theft signal).
        // Reuse in-pool token manager if available to preserve in-flight tokens and rotation hook.
        let pool_mgr = {
            let pools = state.pools.read();
            pools.get(&p_name).and_then(|pool| {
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
                state.http_client_for_provider(&p_name),
            ));
            attach_rotation_hook(&state, &p_name, &m);
            m
        };
        let token_res = mgr.get_valid_token().await;
        let latency_ms = start.elapsed().as_millis() as u64;

        let test_view = match token_res {
            Ok(_) => {
                // Desynchronize on-demand quota probes (B5): a fixed probe
                // rhythm is a machine fingerprint; sub-second jitter here
                // costs nothing on a manual/admin path.
                let jitter_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_micros() % 1500)
                    .unwrap_or(0);
                tokio::time::sleep(std::time::Duration::from_millis(jitter_ms as u64)).await;
                // H2 red-team B2: probe through a no-redirect client sharing
                // the pool manager's credentials (same egress IP — P0-7 is
                // preserved because only the redirect policy differs, not the
                // proxy). A hostile base_url that passed the gate above must
                // not 302 to a metadata/private target afterwards.
                let probe_client = state.probe_http_client_for_provider(&p_name);
                let quota_res = mgr
                    .with_client(&probe_client)
                    .fetch_quota(Some(&base_url))
                    .await;
                let (quota_view, quota_groups_view, quota_msg, probe_error_code) = match quota_res {
                    Ok(snapshot) => {
                        let mut list = Vec::new();
                        let mut models: Vec<_> = snapshot.models.values().collect();
                        models.sort_by_key(|m| &m.model_id);
                        for m in models {
                            let (beijing_time, remaining_desc) = match m.reset_time {
                                Some(utc_dt) => {
                                    let bj_dt = utc_dt + chrono::Duration::hours(8);
                                    let now = chrono::Utc::now();
                                    let diff = if utc_dt > now {
                                        let dur = utc_dt - now;
                                        format!(
                                            "{}小时{}分后",
                                            dur.num_hours(),
                                            dur.num_minutes() % 60
                                        )
                                    } else {
                                        "已就绪".to_string()
                                    };
                                    (
                                        Some(bj_dt.format("%Y-%m-%d %H:%M:%S").to_string()),
                                        Some(diff),
                                    )
                                }
                                None => (None, None),
                            };
                            list.push(AntigravityQuotaItemView {
                                model_id: m.model_id.clone(),
                                remaining_fraction: m.remaining_fraction,
                                reset_time: m.reset_time.map(|t| t.to_rfc3339()),
                                reset_time_beijing: beijing_time,
                                time_until_reset: remaining_desc,
                            });
                        }

                        let groups_view = snapshot.quota_groups.as_ref().map(|groups| {
                            groups
                                .iter()
                                .map(|g| AntigravityQuotaGroupView {
                                    display_name: g.display_name.clone(),
                                    description: g.description.clone(),
                                    buckets: g
                                        .buckets
                                        .iter()
                                        .map(|b| {
                                            let (bj_time, rem_desc) = match b.reset_time {
                                                Some(utc_dt) => {
                                                    let bj_dt = utc_dt + chrono::Duration::hours(8);
                                                    let now = chrono::Utc::now();
                                                    let diff = if utc_dt > now {
                                                        let dur = utc_dt - now;
                                                        format!(
                                                            "{}小时{}分后",
                                                            dur.num_hours(),
                                                            dur.num_minutes() % 60
                                                        )
                                                    } else {
                                                        "已就绪".to_string()
                                                    };
                                                    (
                                                        Some(
                                                            bj_dt
                                                                .format("%Y-%m-%d %H:%M:%S")
                                                                .to_string(),
                                                        ),
                                                        Some(diff),
                                                    )
                                                }
                                                None => (None, None),
                                            };
                                            AntigravityQuotaBucketView {
                                                bucket_id: b.bucket_id.clone(),
                                                window: b.window.clone(),
                                                remaining_fraction: b.remaining_fraction,
                                                reset_time: b.reset_time.map(|t| t.to_rfc3339()),
                                                reset_time_beijing: bj_time,
                                                time_until_reset: rem_desc,
                                                display_name: b.display_name.clone(),
                                                description: b.description.clone(),
                                            }
                                        })
                                        .collect(),
                                })
                                .collect()
                        });

                        let has_positive_quota =
                            snapshot.models.values().any(|m| m.remaining_fraction > 0.0);
                        let pools = state.pools.read();
                        if let Some(pool) = pools.get(&p_name) {
                            // Probe quota-group snapshots are read-only
                            // metadata (ADR
                            // `2026-10-04-antigravity-group-quota-aware-scheduling`):
                            // they feed the admin view/hints, not the
                            // family-exhausted ledger. Real upstream 429
                            // writeback is the only family-ledger producer.
                            if let Some(entry) = pool
                                .snapshot_keys()
                                .into_iter()
                                .find(|k| k.id == key_sec.id)
                            {
                                entry.apply_quota_groups(
                                    snapshot.quota_groups.as_deref(),
                                    chrono::Utc::now(),
                                );
                            }
                            if has_positive_quota {
                                // 拨测成功只清**瞬态**冷却（quota/rate_limit/
                                // server）。资格冻结（Eligibility，3 天）只能
                                // 自然到期或被新上游证据替换——quota 端点查的是
                                // 用量快照，无法证明模型服务端点的资格状态；一次
                                // "全部拨测"若把冻结账号集体复活，下一请求整池
                                // 再次撞 403，重演 10-04 打空池事故。
                                let frozen = pool.key_cooldown_reason(&key_sec.id)
                                    == Some(ponyllm_core::pool::entry::CooldownReason::Eligibility);
                                if !frozen {
                                    pool.clear_key_cooldown(&key_sec.id);
                                }
                                let cleared = pool.clear_key_disabled(&key_sec.id);
                                if cleared && !frozen {
                                    tracing::info!(provider = %p_name, key_id = %key_sec.id, "Antigravity probe succeeded with quota; key restored to active");
                                }
                            }
                        }

                        (
                            Some(list),
                            groups_view,
                            format!(
                                "probe ok (quota fetched for {} models)",
                                snapshot.models.len()
                            ),
                            None,
                        )
                    }
                    Err(e) => {
                        // 探针撞到上游 403 时与请求路径同处理（资格类 → 长冷冻
                        // 等）：记录池动作 + 前端用 error_code 区分
                        // `eligibility_frozen`，而不是笼统报 quota_probe_failed。
                        let mut probe_error_code: Option<String> = None;
                        if let ponyllm_core::error::CoreError::UpstreamStatusError {
                            status,
                            body,
                        } = &e
                        {
                            if let Some(pool_err) = ponyllm_core::executor::classify_probe_failure(
                                status.as_u16(),
                                body,
                            ) {
                                // 把确定性 403 类别映射为稳定 error_code，
                                // 而非只特判 eligibility——policy/validation
                                // 同样不能被笼统报成 quota_probe_failed。
                                probe_error_code = Some(match &pool_err {
                                    ponyllm_core::pool::PoolErrorType::AccountEligibility { .. } => {
                                        "eligibility_frozen".to_string()
                                    }
                                    ponyllm_core::pool::PoolErrorType::AccountValidationRequired => {
                                        "account_validation_required".to_string()
                                    }
                                    ponyllm_core::pool::PoolErrorType::PolicyViolation => {
                                        "policy_violation".to_string()
                                    }
                                    _ => "quota_probe_failed".to_string(),
                                });
                                if let Some(pool) = state.pools.read().get(&p_name) {
                                    let preview: String =
                                        format!("{pool_err:?}").chars().take(300).collect();
                                    tracing::warn!(
                                        provider = %p_name,
                                        key_id = %key_sec.id,
                                        status = %status,
                                        error = %preview,
                                        "dial-test probe hit upstream 403; applying the same pool action as the request path"
                                    );
                                    pool.record_error(&key_sec.id, pool_err);
                                }
                            }
                        }
                        (
                            None,
                            None,
                            format!("quota fetch error: {}", e),
                            probe_error_code,
                        )
                    }
                };

                // quota 探测失败不能再包装成成功：否则前端会继续沿用
                // localStorage 里的旧额度快照，把不可用账号画成绿色。
                let quota_failed = quota_view.is_none() && quota_groups_view.is_none();
                let is_validation =
                    ponyllm_core::executor::is_account_validation_required(&quota_msg);
                KeyTestView {
                    success: !quota_failed,
                    latency_ms,
                    http_status: if quota_failed { None } else { Some(200) },
                    error_code: if let Some(c) = probe_error_code {
                        Some(c)
                    } else if is_validation {
                        Some("account_validation_required".to_string())
                    } else if quota_failed {
                        Some("quota_probe_failed".to_string())
                    } else {
                        None
                    },
                    message: quota_msg,
                    quota: quota_view,
                    quota_groups: quota_groups_view,
                    usage: None,
                }
            }
            Err(ponyllm_core::error::CoreError::RefreshSkipped { .. }) => KeyTestView {
                success: false,
                latency_ms,
                http_status: Some(429),
                error_code: Some("lock_busy".to_string()),
                message:
                    "OAuth token refresh lock is currently held by another replica; retry shortly"
                        .to_string(),
                quota: None,
                quota_groups: None,
                usage: None,
            },
            Err(e) => {
                let is_invalid_grant =
                    matches!(&e, ponyllm_core::error::CoreError::AuthInvalid { .. })
                        || e.to_string().to_ascii_lowercase().contains("invalid_grant");
                KeyTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(401),
                    error_code: Some(if is_invalid_grant {
                        "invalid_grant".to_string()
                    } else {
                        "auth_failed".to_string()
                    }),
                    message: format!("OAuth token refresh failed: {}", e),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            }
        };

        return Json(test_view).into_response();
    }

    // Gemini Developer API: probe `GET {base}/models?pageSize=1` with the static
    // key in `x-goog-api-key`. The generic probe below authenticates with a
    // Bearer token, which Gemini answers 401 — a false-negative dial test.
    if p_sec.default_protocol == Some(UpstreamProtocol::Gemini) {
        let raw_key = key_sec.api_key.clone();
        let probe_url = gemini_models_url(&base_url, 1);
        // H2: resolve-then-check immediately before dialing (see generic path).
        if let Err(reason) = crate::egress::check_probe_url(&probe_url).await {
            return Json(KeyTestView {
                success: false,
                latency_ms: 0,
                http_status: None,
                error_code: Some("egress_blocked".to_string()),
                message: format!("probe target blocked by egress policy: {}", reason),
                quota: None,
                quota_groups: None,
                usage: None,
            })
            .into_response();
        }
        let start = Instant::now();
        // Same provider-effective egress as the data plane (a CN deployment
        // reaches Gemini only through its proxy/egress pool), no redirects.
        let result = state
            .probe_http_client_for_provider(&p_name)
            .get(&probe_url)
            .timeout(std::time::Duration::from_secs(3))
            .header(header::USER_AGENT, "ponyllm-dialtest/0.1")
            .header("x-goog-api-key", raw_key.as_str())
            .send()
            .await;
        let latency_ms = start.elapsed().as_millis() as u64;

        let test_view = match result {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    KeyTestView {
                        success: true,
                        latency_ms,
                        http_status: Some(status.as_u16()),
                        error_code: None,
                        message: "probe ok".to_string(),
                        quota: None,
                        quota_groups: None,
                        usage: None,
                    }
                } else {
                    // Carry the upstream status + body snippet: an API-key
                    // rejection, a quota gate and a region gate are all
                    // non-2xx and must be distinguishable in the console.
                    let snippet = resp
                        .text()
                        .await
                        .map(|b| summarize_upstream_body(&b))
                        .unwrap_or_default();
                    let detail = if snippet.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", snippet)
                    };
                    let (error_code, message) =
                        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                            (
                                "unauthorized",
                                format!("upstream authentication failed{}", detail),
                            )
                        } else if status == StatusCode::TOO_MANY_REQUESTS {
                            ("rate_limited", format!("upstream rate limit exceeded{}", detail))
                        } else {
                            (
                                "upstream_error",
                                format!("upstream returned HTTP {}{}", status.as_u16(), detail),
                            )
                        };
                    KeyTestView {
                        success: false,
                        latency_ms,
                        http_status: Some(status.as_u16()),
                        error_code: Some(error_code.to_string()),
                        message,
                        quota: None,
                        quota_groups: None,
                        usage: None,
                    }
                }
            }
            Err(e) => {
                if e.is_timeout() {
                    KeyTestView {
                        success: false,
                        latency_ms: latency_ms.max(3000),
                        http_status: None,
                        error_code: Some("timeout".to_string()),
                        message: "dial test timed out after 3s".to_string(),
                        quota: None,
                        quota_groups: None,
                        usage: None,
                    }
                } else {
                    KeyTestView {
                        success: false,
                        latency_ms,
                        http_status: None,
                        error_code: Some("connect_error".to_string()),
                        message: "upstream connection error".to_string(),
                        quota: None,
                        quota_groups: None,
                        usage: None,
                    }
                }
            }
        };

        tracing::info!(
            key_id = %id,
            provider = %p_name,
            success = test_view.success,
            latency_ms = test_view.latency_ms,
            "key dial-test executed (gemini)"
        );
        return Json(test_view).into_response();
    }

    let raw_key = key_sec.api_key.clone();
    let is_anthropic = p_sec
        .default_protocol
        .as_ref()
        .map(|p| matches!(p, UpstreamProtocol::Anthropic))
        .unwrap_or(false)
        || base_url.contains("anthropic");

    let probe_url = if let Some(ref chat) = p_sec.chat_url {
        // `chat_url` may be a service root, `/v1` version root, or a complete
        // chat-completions URL; normalize first, then derive the models probe.
        let chat_endpoint = ponyllm_core::normalize_chat_completions_url(chat);
        let models_base = chat_endpoint
            .strip_suffix("/chat/completions")
            .unwrap_or(chat_endpoint.as_str());
        format!("{}/models", models_base)
    } else {
        format!("{}/models", base_url.trim_end_matches('/'))
    };

    // H2: resolve-then-check immediately before dialing (closes the
    // write-time/use-time DNS-rebinding window as far as possible).
    if let Err(reason) = crate::egress::check_probe_url(&probe_url).await {
        return Json(KeyTestView {
            success: false,
            latency_ms: 0,
            http_status: None,
            error_code: Some("egress_blocked".to_string()),
            message: format!("probe target blocked by egress policy: {}", reason),
            quota: None,
            quota_groups: None,
            usage: None,
        })
        .into_response();
    }

    let start = Instant::now();
    // H2: probes use a dedicated no-redirect client: an attacker public URL
    // must not 302 to a metadata/private target after the gate above passed.
    let mut req = crate::egress::probe_http_client()
        .get(&probe_url)
        .timeout(std::time::Duration::from_secs(3))
        .header(header::USER_AGENT, "ponyllm-dialtest/0.1");

    if is_anthropic {
        req = req
            .header("x-api-key", &raw_key)
            .header("anthropic-version", "2023-06-01");
    } else {
        req = req.header(header::AUTHORIZATION, format!("Bearer {}", raw_key));
    }

    let result = req.send().await;
    let elapsed = start.elapsed();
    let latency_ms = elapsed.as_millis() as u64;

    let test_view = match result {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() {
                KeyTestView {
                    success: true,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: None,
                    message: "probe ok".to_string(),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            } else if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                KeyTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("unauthorized".to_string()),
                    message: "upstream authentication failed".to_string(),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            } else if status == StatusCode::TOO_MANY_REQUESTS {
                KeyTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("rate_limited".to_string()),
                    message: "upstream rate limit exceeded".to_string(),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            } else {
                KeyTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("upstream_error".to_string()),
                    message: format!("upstream returned HTTP {}", status.as_u16()),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            }
        }
        Err(e) => {
            if e.is_timeout() {
                KeyTestView {
                    success: false,
                    latency_ms: latency_ms.max(3000),
                    http_status: None,
                    error_code: Some("timeout".to_string()),
                    message: "dial test timed out after 3s".to_string(),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            } else {
                KeyTestView {
                    success: false,
                    latency_ms,
                    http_status: None,
                    error_code: Some("connect_error".to_string()),
                    message: "upstream connection error".to_string(),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            }
        }
    };

    let mut test_view = test_view;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let current_fraction = test_view
        .quota_groups
        .as_ref()
        .and_then(|groups| {
            for g in groups {
                for b in &g.buckets {
                    if b.window.eq_ignore_ascii_case("5h") || b.bucket_id.contains("5h") {
                        return Some(b.remaining_fraction);
                    }
                }
            }
            None
        })
        .or_else(|| {
            test_view
                .quota
                .as_ref()
                .and_then(|items| items.first().map(|m| m.remaining_fraction))
        });

    let weekly_fraction = test_view.quota_groups.as_ref().and_then(|groups| {
        for g in groups {
            for b in &g.buckets {
                let win = b.window.to_lowercase();
                let b_id = b.bucket_id.to_lowercase();
                let b_desc = b.description.as_deref().unwrap_or("").to_lowercase();
                let b_disp = b.display_name.as_deref().unwrap_or("").to_lowercase();
                if win == "weekly"
                    || b_id.contains("week")
                    || b_desc.contains("week")
                    || b_disp.contains("周")
                    || b_id.contains("7d")
                {
                    return Some(b.remaining_fraction);
                }
            }
        }
        None
    });

    if let Some(pool) = state.pools.read().get(&p_name) {
        if let Some(entry) = pool.snapshot_keys().into_iter().find(|k| k.id == id) {
            if let Some(frac) = current_fraction {
                entry.usage_tracker.observe_upstream_probe_dual(
                    now_ms,
                    Some(frac),
                    weekly_fraction,
                );
            }
            test_view.usage = Some(entry.usage_tracker.estimate_capacity_dual(
                now_ms,
                current_fraction,
                weekly_fraction,
            ));
        }
    }

    tracing::info!(
        key_id = %id,
        provider = %p_name,
        success = test_view.success,
        latency_ms = test_view.latency_ms,
        "key dial-test executed"
    );

    Json(test_view).into_response()
}

