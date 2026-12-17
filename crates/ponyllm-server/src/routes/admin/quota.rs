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

/// Read-only quota snapshot for agents (`GET /api/admin/quota`).
///
/// Default is pure in-memory (key state + cooldown from the live pools):
/// zero upstream calls, zero config writes. `refresh=true` additionally
/// probes Antigravity keys via the same egress-gated `fetch_quota` path as
/// the key dial-test; a probe failure degrades to `stale=true` memory state
/// instead of failing the request. Never emits key material.
#[utoipa::path(get, path = "/api/admin/quota", params(QuotaQuery), responses((status = 200, body = [QuotaKeyView])))]
pub async fn handle_admin_quota(
    State(state): State<Arc<AppState>>,
    Query(q): Query<QuotaQuery>,
) -> impl IntoResponse {
    Json(handle_admin_quota_inner(q, state).await).into_response()
}

pub(super) async fn handle_admin_quota_inner(q: QuotaQuery, state: Arc<AppState>) -> Vec<QuotaKeyView> {
    // Snapshot pools + key states first: parking_lot guards are !Send and
    // must never be held across the refresh `.await` below.
    let snapshot: Vec<(
        String,
        Arc<ponyllm_core::pool::KeyPool>,
        Vec<(String, ponyllm_core::pool::KeyState)>,
    )> = {
        let pools = state.pools.read();
        let mut names: Vec<String> = pools.keys().cloned().collect();
        names.sort();
        if let Some(ref want) = q.provider {
            names.retain(|n| n == want);
        }
        let mut out = Vec::new();
        for provider in names {
            let Some(pool) = pools.get(&provider) else {
                continue;
            };
            let keys: Vec<(String, ponyllm_core::pool::KeyState)> = pool
                .list_keys()
                .into_iter()
                .filter(|(id, _, _, _)| q.key_id.as_ref().is_none_or(|want| id == want))
                .map(|(id, _, _, s)| (id, s))
                .collect();
            out.push((provider, pool.clone(), keys));
        }
        out
    };
    let mut views: Vec<QuotaKeyView> = Vec::new();
    for (provider, pool, keys) in snapshot {
        let is_agy =
            provider.eq_ignore_ascii_case("agy") || provider.eq_ignore_ascii_case("antigravity");
        for (id, key_state) in keys {
            let (cooldown_remaining, cooldown_reset_at) = pool.key_cooldown(&id);
            let state_name = key_state_name(key_state).to_string();
            let schedulable = match key_state {
                ponyllm_core::pool::KeyState::Active => Some(true),
                ponyllm_core::pool::KeyState::CoolingDown => Some(false),
                ponyllm_core::pool::KeyState::Disabled => Some(false),
            };
            let disabled_reason = if key_state == ponyllm_core::pool::KeyState::Disabled {
                pool.key_disabled_reason(&id)
            } else {
                None
            };
            let cooldown_reason = pool
                .key_cooldown_reason(&id)
                .map(|r| r.as_str().to_string());
            let error_message = pool.key_error_reason(&id);
            let mut view = QuotaKeyView {
                provider: provider.clone(),
                key_id: id.clone(),
                state: state_name,
                cooldown_remaining_secs: cooldown_remaining.map(|d| d.as_secs()),
                cooldown_reset_at: cooldown_reset_at
                    .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()),
                cooldown_reason,
                error_message,
                disabled_reason,
                source: "probe_only".to_string(),
                schedulable,
                quota: None,
                quota_groups: None,
                usage: None,
                stale: false,
                egress: None,
            };
            // Egress view (contract C7): live per-exit state from the
            // provider's egress pool; absent for pool-less providers.
            if let Some(eg_pool) = state.egress_pools.read().get(&provider) {
                view.egress = Some(
                    eg_pool
                        .status()
                        .into_iter()
                        .map(|s| QuotaEgressView {
                            index: s.index as u32,
                            // Credentials redacted from the VIEW only; the
                            // executor keeps the raw URL for dialing
                            // (VIEW-CREDENTIAL-ECHO review).
                            entry: crate::egress::sanitize_egress_entry_for_view(&s.entry),
                            state: s.state.as_str().to_string(),
                            cooldown_reset_at: s
                                .cooldown_reset_at
                                .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()),
                        })
                        .collect(),
                );
            }
            if q.refresh && is_agy {
                match refresh_agy_quota(&state, &provider, &id).await {
                    Some((items, groups, snapshot)) => {
                        view.source = "buckets".to_string();
                        view.quota = Some(items);
                        view.quota_groups = Some(groups);
                        // Probe bucket data is read-only metadata (ADR
                        // `2026-10-04-antigravity-group-quota-aware-scheduling`):
                        // it feeds the quota view and decays stale ledger
                        // entries, but it must NOT pre-block a family.
                        // Only a real upstream 429 writes the family-exhausted
                        // ledger.
                        if let Some(entry) = pool.snapshot_keys().into_iter().find(|k| k.id == id) {
                            entry.apply_quota_groups(
                                snapshot.quota_groups.as_deref(),
                                chrono::Utc::now(),
                            );
                        }
                    }
                    None => {
                        view.stale = true;
                    }
                }
            }
            // Populate rolling usage and capacity inference
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let current_fraction = view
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
                    view.quota
                        .as_ref()
                        .and_then(|items| items.first().map(|m| m.remaining_fraction))
                });

            let weekly_fraction = view.quota_groups.as_ref().and_then(|groups| {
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

            if let Some(entry) = pool.snapshot_keys().into_iter().find(|k| k.id == id) {
                if let Some(frac) = current_fraction {
                    entry.usage_tracker.observe_upstream_probe_dual(
                        now_ms,
                        Some(frac),
                        weekly_fraction,
                    );
                }
                view.usage = Some(entry.usage_tracker.estimate_capacity_dual(
                    now_ms,
                    current_fraction,
                    weekly_fraction,
                ));
            }
            views.push(view);
        }
    }
    views.sort_by(|a, b| a.provider.cmp(&b.provider).then(a.key_id.cmp(&b.key_id)));
    views
}

/// One window kind of the persisted pool-level cycle benchmark (跨账号跨周期
/// 持久化累计平均：每个观测 = 一个账号在一个已闭合对齐周期内的真实消耗)。
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct QuotaBenchmarkKindView {
    /// Number of (account × closed period) observations merged so far.
    pub observations: u64,
    /// Average tokens per observation (= cumulative total / observations).
    pub avg_tokens: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub total_tokens: u64,
    pub requests: u64,
    /// Completed (hard reset, fraction-jump detected) cycles merged so far.
    pub completed_cycles: u64,
    /// Average full-cycle tokens (= completed total / completed cycles).
    pub avg_completed_tokens: u64,
    pub completed_prompt_tokens: u64,
    pub completed_completion_tokens: u64,
    pub completed_cached_tokens: u64,
    pub completed_total_tokens: u64,
    pub completed_requests: u64,
    pub first_observation_ms: u64,
    pub last_observation_ms: u64,
}

impl From<&ponyllm_core::pool::usage::CycleBenchmarkTotals> for QuotaBenchmarkKindView {
    fn from(t: &ponyllm_core::pool::usage::CycleBenchmarkTotals) -> Self {
        Self {
            observations: t.observations,
            avg_tokens: t.avg_tokens(),
            prompt_tokens: t.prompt_tokens,
            completion_tokens: t.completion_tokens,
            cached_tokens: t.cached_tokens,
            total_tokens: t.total_tokens,
            requests: t.requests,
            completed_cycles: t.completed_cycles,
            avg_completed_tokens: t.avg_completed_tokens(),
            completed_prompt_tokens: t.completed_prompt_tokens,
            completed_completion_tokens: t.completed_completion_tokens,
            completed_cached_tokens: t.completed_cached_tokens,
            completed_total_tokens: t.completed_total_tokens,
            completed_requests: t.completed_requests,
            first_observation_ms: t.first_observation_ms,
            last_observation_ms: t.last_observation_ms,
        }
    }
}

/// Persisted pool-level cycle benchmark (`GET /api/admin/quota/benchmark`).
///
/// Read directly from the telemetry snapshot file (the single writer), so it
/// survives process restarts and account/config churn — the authoritative
/// "长期累计单账号官方用量" estimate backing the dashboard headline numbers.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct QuotaCycleBenchmarkView {
    /// Epoch ms of the last snapshot save that merged this archive.
    pub persisted_at_ms: u64,
    pub kind_5h: QuotaBenchmarkKindView,
    pub kind_weekly: QuotaBenchmarkKindView,
    pub kind_monthly: QuotaBenchmarkKindView,
}

/// Read-only pool-level cycle benchmark (`GET /api/admin/quota/benchmark`).
#[utoipa::path(get, path = "/api/admin/quota/benchmark", responses((status = 200, body = QuotaCycleBenchmarkView)))]
pub async fn handle_admin_quota_benchmark(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let path = match &state.telemetry_snapshot_path {
        Some(p) => p.clone(),
        None => {
            return Json(QuotaCycleBenchmarkView {
                persisted_at_ms: 0,
                kind_5h: Default::default(),
                kind_weekly: Default::default(),
                kind_monthly: Default::default(),
            })
            .into_response();
        }
    };
    let file = crate::telemetry_snapshot::load_snapshot_file(&path);
    let view = match file {
        Some(f) => {
            let b = &f.snapshot.pool_cycle_benchmark;
            QuotaCycleBenchmarkView {
                persisted_at_ms: f.snapshot.saved_at_ms,
                kind_5h: QuotaBenchmarkKindView::from(&b.kind_5h),
                kind_weekly: QuotaBenchmarkKindView::from(&b.kind_weekly),
                kind_monthly: QuotaBenchmarkKindView::from(&b.kind_monthly),
            }
        }
        None => QuotaCycleBenchmarkView {
            persisted_at_ms: 0,
            kind_5h: Default::default(),
            kind_weekly: Default::default(),
            kind_monthly: Default::default(),
        },
    };
    Json(view).into_response()
}

/// Best-effort Antigravity quota snapshot for one key (read-only).
/// Returns `None` on any failure (egress block / token / upstream) so the
/// caller degrades to memory state instead of failing the request.
pub(super) async fn refresh_agy_quota(
    state: &Arc<AppState>,
    provider: &str,
    key_id: &str,
) -> Option<(
    Vec<AntigravityQuotaItemView>,
    Vec<AntigravityQuotaGroupView>,
    ponyllm_core::pool::antigravity::AccountQuotaSnapshot,
)> {
    let base_url = {
        let cfg = state.config.read();
        cfg.providers.get(provider)?.base_url.clone()
    };
    if crate::egress::check_probe_url(&base_url).await.is_err() {
        return None;
    }
    let mgr = {
        let pools = state.pools.read();
        pools.get(provider).and_then(|pool| {
            pool.snapshot_keys()
                .into_iter()
                .find(|entry| entry.id == key_id)
                .and_then(|entry| entry.antigravity_manager())
        })
    }?;
    let probe_client = state.probe_http_client_for_provider(provider);
    let snapshot = match mgr
        .with_client(&probe_client)
        .fetch_quota(Some(&base_url))
        .await
    {
        Ok(s) => s,
        Err(ponyllm_core::error::CoreError::UpstreamStatusError { status, body }) => {
            // 探针撞到上游 403 时与请求路径同处理（资格类 → 长冷冻等）：
            // 不能让探针把"账号资格受限"当瞬时网络故障忽略掉。
            if let Some(pool_err) =
                ponyllm_core::executor::classify_probe_failure(status.as_u16(), &body)
            {
                if let Some(pool) = state.pools.read().get(provider) {
                    let preview: String = format!("{pool_err:?}").chars().take(300).collect();
                    tracing::warn!(
                        provider = %provider,
                        key_id = %key_id,
                        status = %status,
                        error = %preview,
                        "admin quota refresh probe hit upstream 403; applying the same pool action as the request path"
                    );
                    pool.record_error(key_id, pool_err);
                }
            }
            return None;
        }
        Err(_) => return None,
    };
    let mut items: Vec<AntigravityQuotaItemView> = Vec::new();
    let mut models: Vec<_> = snapshot.models.values().collect();
    models.sort_by_key(|m| &m.model_id);
    for m in models {
        items.push(AntigravityQuotaItemView {
            model_id: m.model_id.clone(),
            remaining_fraction: m.remaining_fraction,
            reset_time: m.reset_time.map(|t| t.to_rfc3339()),
            reset_time_beijing: m.reset_time.map(|t| {
                (t + chrono::Duration::hours(8))
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            }),
            time_until_reset: None,
        });
    }
    let mut groups: Vec<AntigravityQuotaGroupView> = Vec::new();
    if let Some(qg) = snapshot.quota_groups.as_ref() {
        for g in qg {
            groups.push(AntigravityQuotaGroupView {
                display_name: g.display_name.clone(),
                description: g.description.clone(),
                buckets: g
                    .buckets
                    .iter()
                    .map(|b| AntigravityQuotaBucketView {
                        bucket_id: b.bucket_id.clone(),
                        window: b.window.clone(),
                        remaining_fraction: b.remaining_fraction,
                        reset_time: b.reset_time.map(|t| t.to_rfc3339()),
                        reset_time_beijing: b.reset_time.map(|t| {
                            (t + chrono::Duration::hours(8))
                                .format("%Y-%m-%d %H:%M:%S")
                                .to_string()
                        }),
                        time_until_reset: None,
                        display_name: b.display_name.clone(),
                        description: b.description.clone(),
                    })
                    .collect(),
            });
        }
    }
    Some((items, groups, snapshot))
}

